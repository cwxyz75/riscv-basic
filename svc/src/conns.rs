//! The connection table and held replies: one backpressure policy for every service (R-SPEC.md section 2).
//!
//! A reply the client's queue cannot take is **held**: the connection is not read again until the hold
//! drains (the runtime waits on the client's WRITABLE, which means room for a maximum-size message, OF3; a reply refused for quota or memory is not held: the runtime answers the request with that status); the held bytes are charged to the
//! connection's account; and a hold older than the timeout ends the connection.

use crate::cookies::{CookieBegin, CookieTable};
use crate::{AccountId, Accounts, Refuse};
use falloc::{FMap, FSet, FVec, NoMemory, Reserved};

/// A reply waiting for room in the client's queue.
#[derive(Debug)]
pub struct Held {
    pub bytes: FVec<u8>,
    /// A handle travelling with the reply (the runtime closes it if the reply is dropped).
    pub handle: Option<u64>,
    /// When it was first held (the runtime's clock), for the timeout.
    pub since: u64,
}

/// What one entry of an `FMap` or `FSet` whose entries (key and value together) are `entry` bytes holds of the heap at most: its share of the chunks
/// (`falloc::fmap`: a map of `n` entries keeps at most `4n / CHUNK + 1` chunks, each of `CHUNK` entries, and a slot of the outer list that at most doubles).
/// What a map holds whatever its size (its first chunk, the spare it keeps) is not an entry's: it is part of the record that owns the map.
pub const fn fmap_entry_bytes(entry: usize) -> usize {
    let per_chunk = falloc::fmap::chunk_block_bytes(entry) + falloc::fmap::OUTER_SLOT_BYTES;
    per_chunk.div_ceil(falloc::fmap::CHUNK_SHARE)
}

/// What admitting one connection of state `C` costs the server's heap: its entry in the table, in the index by account, and in a `u64` set of the
/// server's own (the runtime keeps the channel ids of its connections in one). A `const` with a host test of its bound (`tests/conns.rs`).
pub const fn conn_bytes<C>() -> usize {
    fmap_entry_bytes(8 + core::mem::size_of::<Conn<C>>())
        + fmap_entry_bytes(16)
        + fmap_entry_bytes(8)
}

struct Conn<C> {
    state: C,
    account: AccountId,
    held: Option<Held>,
    /// The cookies of the connection's `Connect` and `Accept` requests (OD207).
    cookies: CookieTable,
    /// The server asked to hear when the held reply is delivered (`watch_unheld`).
    watch_unheld: bool,
}

/// The connections of one server, keyed by the number the port binding reports.
pub struct ConnTable<C> {
    map: FMap<u64, Conn<C>>,
    next: u64,
    /// The held replies, by (when first held, connection): the loop asks for the oldest on every wakeup, so the answer is the first entry, not a
    /// scan of every connection (T192). Kept in step with each `Conn::held` by `hold`, `take_held`, `rehold` and `remove`.
    holds: FSet<(u64, u64)>,
    /// The connections by account, `(account, key)`: reaping asks for those of one account's subtree, never all of them. Kept in step with
    /// `map` by `insert` and `remove` (as `holds` is).
    by_acct: FSet<(AccountId, u64)>,
}

impl<C> Default for ConnTable<C> {
    fn default() -> Self {
        Self::new()
    }
}

impl<C> ConnTable<C> {
    pub fn new() -> ConnTable<C> {
        ConnTable {
            map: FMap::new(),
            next: 1,
            holds: FSet::new(),
            by_acct: FSet::new(),
        }
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    /// Make the room for one more connection (the table's and the index's), or `NoMemory`: nothing else changes. `insert` makes it too (a second
    /// call finds it made); a server that must answer before it accepts a handle makes it first.
    pub fn reserve_one(&mut self) -> Result<(), NoMemory> {
        self.map.reserve(1)?;
        self.by_acct.reserve(1)
    }

    /// Add a connection owned by `account` (charged one connection, along the chain), if the tables can take it (`NoMemory` otherwise, and
    /// nothing changes). The key is never reused while the server runs, so a stale port event cannot name a
    /// newer connection.
    pub fn insert(
        &mut self,
        accounts: &mut Accounts,
        account: AccountId,
        state: C,
    ) -> Result<u64, Refuse> {
        accounts.can_charge_conn(account)?;
        self.reserve_one()?;
        accounts.charge_conn(account)?;
        let key = self.next;
        self.next += 1;
        self.by_acct.insert_reserved((account, key)).reserved();
        self.map
            .insert_reserved(
                key,
                Conn {
                    state,
                    account,
                    held: None,
                    cookies: CookieTable::new(),
                    watch_unheld: false,
                },
            )
            .reserved();
        Ok(key)
    }

    /// Remove a connection, releasing its connection charge and anything it was holding.
    pub fn remove(&mut self, accounts: &mut Accounts, key: u64) -> Option<C> {
        let mut c = self.map.remove(&key)?;
        self.by_acct.remove(&(c.account, key));
        c.cookies.release_all(accounts, c.account);
        if let Some(h) = &c.held {
            accounts.release_held(c.account, h.bytes.len() as u32);
            self.holds.remove(&(h.since, key));
        }
        accounts.release_conn(c.account);
        Some(c.state)
    }

    /// A `Connect` or `Accept` with `cookie` has arrived (see [`CookieTable::begin`]). `None`: no such connection.
    pub fn begin_cookie(
        &mut self,
        accounts: &mut Accounts,
        key: u64,
        cookie: u32,
    ) -> Option<CookieBegin> {
        let c = self.map.get_mut(&key)?;
        Some(c.cookies.begin(accounts, c.account, cookie))
    }

    /// The notice that answers `cookie` is being sent (see [`CookieTable::record`]).
    pub fn record_cookie(&mut self, accounts: &mut Accounts, key: u64, cookie: u32, notice: &[u8]) {
        if let Some(c) = self.map.get_mut(&key) {
            c.cookies.record(accounts, c.account, cookie, notice);
        }
    }

    /// Forget `cookie` (see [`CookieTable::forget`]).
    pub fn forget_cookie(&mut self, accounts: &mut Accounts, key: u64, cookie: u32) {
        if let Some(c) = self.map.get_mut(&key) {
            c.cookies.forget(accounts, c.account, cookie);
        }
    }

    /// How many cookies the connection remembers, and what they are charged.
    pub fn cookies_held(&self, key: u64) -> Option<(usize, u32)> {
        self.map
            .get(&key)
            .map(|c| (c.cookies.len(), c.cookies.charged()))
    }

    pub fn get(&self, key: u64) -> Option<&C> {
        self.map.get(&key).map(|c| &c.state)
    }

    pub fn get_mut(&mut self, key: u64) -> Option<&mut C> {
        self.map.get_mut(&key).map(|c| &mut c.state)
    }

    pub fn account(&self, key: u64) -> Option<AccountId> {
        self.map.get(&key).map(|c| c.account)
    }

    /// Ask to be told when the reply held for `key` is delivered: `true` if one is held and no ask was made (a flag in the connection, no
    /// allocation); the delivery then takes the ask back with `take_watch`.
    pub fn watch_unheld(&mut self, key: u64) -> bool {
        match self.map.get_mut(&key) {
            Some(c) if c.held.is_some() && !c.watch_unheld => {
                c.watch_unheld = true;
                true
            }
            _ => false,
        }
    }

    /// Has the ask been made and not answered (`watch_unheld`)?
    pub fn watching(&self, key: u64) -> bool {
        self.map.get(&key).is_some_and(|c| c.watch_unheld)
    }

    /// Take back the ask made with `watch_unheld`: `true` if there was one.
    pub fn take_watch(&mut self, key: u64) -> bool {
        self.map
            .get_mut(&key)
            .is_some_and(|c| core::mem::take(&mut c.watch_unheld))
    }

    /// Is a reply being held for this connection (so it must not be read again)?
    pub fn is_held(&self, key: u64) -> bool {
        self.map.get(&key).is_some_and(|c| c.held.is_some())
    }

    /// Hold `bytes` for the connection, charged to its account. `Quota` if the account cannot take them
    /// (the runtime then closes the connection: a client that will not read and cannot be held for);
    /// `Invalid` if something is already held (a connection is not read while held, so this is a bug).
    pub fn hold(
        &mut self,
        accounts: &mut Accounts,
        key: u64,
        bytes: FVec<u8>,
        handle: Option<u64>,
        now: u64,
    ) -> Result<(), Refuse> {
        let c = self.map.get_mut(&key).ok_or(Refuse::NoSuchConn)?;
        if c.held.is_some() {
            return Err(Refuse::Invalid);
        }
        let n = u32::try_from(bytes.len()).map_err(|_| Refuse::Quota)?;
        accounts.can_charge_held(c.account, n)?;
        // (the bytes are already the server's: holding them grows only the set of holds)
        self.holds.reserve(1)?;
        accounts.charge_held(c.account, n)?;
        c.held = Some(Held {
            bytes,
            handle,
            since: now,
        });
        self.holds.insert_reserved((now, key)).reserved();
        Ok(())
    }

    /// Take the held reply back (to retry sending it), releasing its charge. The runtime holds it again,
    /// with the original `since`, if the queue is still full (`rehold`).
    pub fn take_held(&mut self, accounts: &mut Accounts, key: u64) -> Option<Held> {
        let c = self.map.get_mut(&key)?;
        let h = c.held.take()?;
        accounts.release_held(c.account, h.bytes.len() as u32);
        self.holds.remove(&(h.since, key));
        Some(h)
    }

    /// Put a reply back that `take_held` returned and could not be sent, keeping its first `since`.
    pub fn rehold(&mut self, accounts: &mut Accounts, key: u64, held: Held) -> Result<(), Refuse> {
        let c = self.map.get_mut(&key).ok_or(Refuse::NoSuchConn)?;
        let n = held.bytes.len() as u32;
        accounts.can_charge_held(c.account, n)?;
        // (the set of holds grows by an entry; the bytes are the server's already)
        self.holds.reserve(1)?;
        accounts.charge_held(c.account, n)?;
        self.holds.insert_reserved((held.since, key)).reserved();
        c.held = Some(held);
        Ok(())
    }

    /// Keys with a held reply, oldest first.
    pub fn held_keys(&self) -> impl Iterator<Item = u64> + '_ {
        self.holds.iter().map(|&(_, k)| k)
    }

    /// When the oldest hold times out (its `since` plus `timeout`), if any reply is held: the loop's deadline for ending connections whose client never reads.
    pub fn next_expiry(&self, timeout: u64) -> Option<u64> {
        self.holds
            .iter()
            .next()
            .map(|&(since, _)| since.saturating_add(timeout))
    }

    /// The key whose hold is the oldest and is older than `timeout` at `now`, if there is one: the connection to end next. Only the first hold is looked at
    /// (nothing when none is held). A caller ends connections with `while let Some(k) = first_expired(..) { .. remove(k) }`: no list is made, so ending them
    /// allocates nothing.
    pub fn first_expired(&self, now: u64, timeout: u64) -> Option<u64> {
        self.holds
            .iter()
            .next()
            .filter(|&&(since, _)| now.saturating_sub(since) >= timeout)
            .map(|&(_, k)| k)
    }

    /// The key of one connection of `top` or an account below it, if any: only that subtree is walked (its accounts, and the index entries of each),
    /// never the server's other connections. A caller that ends them all removes the one it is given and asks again.
    pub fn any_within(&self, accounts: &Accounts, top: AccountId) -> Option<u64> {
        for a in accounts.subtree(top) {
            if let Some(&(_, k)) = self.by_acct.range((a, 0)..=(a, u64::MAX)).next() {
                return Some(k);
            }
        }
        None
    }

    /// The keys of the connections of `top` and every account below it, in the order of the subtree walk: only that subtree is walked.
    pub fn keys_within<'a>(
        &'a self,
        accounts: &'a Accounts,
        top: AccountId,
    ) -> impl Iterator<Item = u64> + 'a {
        accounts
            .subtree(top)
            .flat_map(move |a| self.by_acct.range((a, 0)..=(a, u64::MAX)).map(|&(_, k)| k))
    }

    /// All keys.
    pub fn keys(&self) -> impl Iterator<Item = u64> + '_ {
        self.map.keys().copied()
    }
}
