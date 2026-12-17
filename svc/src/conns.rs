//! The connection table and held replies: one backpressure policy for every service (R-SPEC.md section 2).
//!
//! A reply the client's queue cannot take is **held**: the connection is not read again until the hold
//! drains (the runtime waits on the client's WRITABLE, which means room for a maximum-size message, OF3; only a reply refused for quota or memory is tried on a timer); the held bytes are charged to the
//! connection's account; and a hold older than the timeout ends the connection.

use crate::cookies::{CookieBegin, CookieTable};
use crate::ids::{Begin, IdTable};
use crate::room::Room;
use crate::{AccountId, Accounts, Refuse};
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec::Vec;

/// A reply waiting for room in the client's queue.
#[derive(Debug)]
pub struct Held {
    pub bytes: Vec<u8>,
    /// A handle travelling with the reply (the runtime closes it if the reply is dropped).
    pub handle: Option<u64>,
    /// When it was first held (the runtime's clock), for the timeout.
    pub since: u64,
}

/// The bytes the heap must be able to take for a node of an ordered map or set that holds one more entry of `entry` bytes: the whole
/// node a lone entry may need (11 entries and 12 edges, and its header).
pub(crate) const fn node_bytes(entry: usize) -> usize {
    16 + 11 * entry + 12 * 8
}

/// What admitting one connection of state `C` costs the server's heap: the table's slot (the whole node a lone entry may need), its
/// place in the connection index, and a `u64` set of the server's own (the runtime keeps the channel ids of its connections in one). A
/// `const` with a host test of its bound (`tests/conns.rs`).
pub const fn conn_bytes<C>() -> usize {
    node_bytes(8 + core::mem::size_of::<Conn<C>>()) + node_bytes(16) + node_bytes(8)
}

/// What one insert into a B-tree of `len` entries may allocate, when one entry costs `one` bytes (the figure of [`conn_bytes`] or
/// [`node_bytes`]): a tree of `n` entries is at least half full below the root (a node has 5 to 11 entries, so 6 to 12 edges), so its
/// height is at most `ceil(log6 n) + 1`, and one insert splits at most one node per level and adds a root, so at most `height + 1` new
/// nodes (QDEF2 review, finding 6; D20). The runtime asks its heap for this much before an insert, because `BTreeMap` cannot report a
/// refused allocation: a server needs no slack beyond it.
pub const fn split_bytes(len: usize, one: usize) -> usize {
    one.saturating_mul(chain_count(len))
}

/// The nodes of one tree one insert into `len` entries may allocate: the height's worth of splits and a root.
pub const fn chain_count(len: usize) -> usize {
    let n = len as u64 + 1;
    let (mut h, mut reach) = (1usize, 6u64);
    while reach < n {
        reach = reach.saturating_mul(6);
        h += 1;
    }
    h + 2
}

/// Ask `room` for what one insert of an entry of `entry` bytes into an ordered map or set of `len` entries allocates: [`chain_count`]
/// nodes of [`node_bytes`] size, held at once (D20: the real layouts, so that a probe that passes is an insert that succeeds).
pub fn tree_ask(room: &mut dyn Room, entry: usize, len: usize) -> bool {
    ask_nodes(room, entry, chain_count(len))
}

/// Ask `room` for `count` nodes of a tree of entries of `entry` bytes: half of them leaves (a leaf has no edges, so it is a smaller block,
/// of another class, and it is the first node an empty tree makes and the bottom of every split) and the rest internal nodes.
pub fn ask_nodes(room: &mut dyn Room, entry: usize, count: usize) -> bool {
    let leaves = count.div_ceil(2).max(1);
    room.room_blocks(16 + 11 * entry, leaves)
        && room.room_blocks(node_bytes(entry), count.saturating_sub(leaves))
}

/// Ask `room` for what admitting one connection of state `C` into a table of `len` connections allocates: for each of the three
/// trees of [`conn_bytes`], [`chain_count`] nodes of its node size, as blocks held at once.
pub fn ask_conn<C>(room: &mut dyn Room, len: usize) -> bool {
    let n = chain_count(len);
    ask_nodes(room, 8 + core::mem::size_of::<Conn<C>>(), n)
        && ask_nodes(room, 16, n)
        && ask_nodes(room, 8, n)
}

struct Conn<C> {
    state: C,
    account: AccountId,
    held: Option<Held>,
    /// The recent outcomes of the connection's requests that need an id (OD189).
    ids: IdTable,
    /// The cookies of the connection's `Connect` and `Accept` requests (OD207).
    cookies: CookieTable,
    /// The server asked to hear when the held reply is delivered (`watch_unheld`).
    watch_unheld: bool,
}

/// The connections of one server, keyed by the number the port binding reports.
pub struct ConnTable<C> {
    map: BTreeMap<u64, Conn<C>>,
    next: u64,
    /// The held replies, by (when first held, connection): the loop asks for the oldest on every wakeup, so the answer is the first entry, not a
    /// scan of every connection (T192). Kept in step with each `Conn::held` by `hold`, `take_held`, `rehold` and `remove`.
    holds: BTreeSet<(u64, u64)>,
    /// The connections by account, `(account, key)`: reaping asks for those of one account's subtree, never all of them. Kept in step with
    /// `map` by `insert` and `remove` (as `holds` is).
    by_acct: BTreeSet<(AccountId, u64)>,
}

impl<C> Default for ConnTable<C> {
    fn default() -> Self {
        Self::new()
    }
}

impl<C> ConnTable<C> {
    pub fn new() -> ConnTable<C> {
        ConnTable {
            map: BTreeMap::new(),
            next: 1,
            holds: BTreeSet::new(),
            by_acct: BTreeSet::new(),
        }
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    /// Add a connection owned by `account` (charged one connection, along the chain), if the heap can grow by [`conn_bytes`] (`NoMemory`
    /// otherwise, and nothing changes). The key is never reused while the server runs, so a stale port event cannot name a newer
    /// connection.
    pub fn insert(
        &mut self,
        accounts: &mut Accounts,
        room: &mut dyn Room,
        account: AccountId,
        state: C,
    ) -> Result<u64, Refuse> {
        accounts.can_charge_conn(account)?;
        if !ask_conn::<C>(room, self.map.len()) {
            return Err(Refuse::NoMemory);
        }
        accounts.charge_conn(account)?;
        let key = self.next;
        self.next += 1;
        self.by_acct.insert((account, key));
        self.map.insert(
            key,
            Conn {
                state,
                account,
                held: None,
                ids: IdTable::new(),
                cookies: CookieTable::new(),
                watch_unheld: false,
            },
        );
        Ok(key)
    }

    /// Remove a connection, releasing its connection charge and anything it was holding.
    pub fn remove(&mut self, accounts: &mut Accounts, key: u64) -> Option<C> {
        let mut c = self.map.remove(&key)?;
        self.by_acct.remove(&(c.account, key));
        c.ids.release_all(accounts, c.account);
        c.cookies.release_all(accounts, c.account);
        if let Some(h) = &c.held {
            accounts.release_held(c.account, h.bytes.len() as u32);
            self.holds.remove(&(h.since, key));
        }
        accounts.release_conn(c.account);
        Some(c.state)
    }

    /// A request that needs an id has arrived on the connection (see [`IdTable::begin`]). `None`: no such connection.
    pub fn begin_request(
        &mut self,
        accounts: &mut Accounts,
        room: &mut dyn Room,
        key: u64,
        id: u32,
        fp: u64,
        retry: bool,
    ) -> Option<Begin> {
        let c = self.map.get_mut(&key)?;
        Some(c.ids.begin(accounts, room, c.account, id, fp, retry))
    }

    /// The reply to request `id` is about to be sent: remember it (see [`IdTable::record`]).
    pub fn record_outcome(
        &mut self,
        accounts: &mut Accounts,
        key: u64,
        id: u32,
        reply: &[u8],
    ) -> Result<(), Refuse> {
        let c = self.map.get_mut(&key).ok_or(Refuse::NoSuchConn)?;
        c.ids.record(accounts, c.account, id, reply)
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

    /// How many request outcomes the connection remembers, and what they are charged.
    pub fn ids_held(&self, key: u64) -> Option<(usize, u32)> {
        self.map.get(&key).map(|c| (c.ids.len(), c.ids.charged()))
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
        room: &mut dyn Room,
        key: u64,
        bytes: Vec<u8>,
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
        if !tree_ask(&mut *room, 16, self.holds.len()) {
            return Err(Refuse::NoMemory);
        }
        accounts.charge_held(c.account, n)?;
        c.held = Some(Held {
            bytes,
            handle,
            since: now,
        });
        self.holds.insert((now, key));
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
    pub fn rehold(
        &mut self,
        accounts: &mut Accounts,
        room: &mut dyn Room,
        key: u64,
        held: Held,
    ) -> Result<(), Refuse> {
        let c = self.map.get_mut(&key).ok_or(Refuse::NoSuchConn)?;
        let n = held.bytes.len() as u32;
        accounts.can_charge_held(c.account, n)?;
        // (the set of holds grows by a node; the bytes are the server's already)
        if !tree_ask(&mut *room, 16, self.holds.len()) {
            return Err(Refuse::NoMemory);
        }
        accounts.charge_held(c.account, n)?;
        self.holds.insert((held.since, key));
        c.held = Some(held);
        Ok(())
    }

    /// Keys with a held reply, oldest first.
    pub fn held_keys(&self) -> Vec<u64> {
        self.holds.iter().map(|&(_, k)| k).collect()
    }

    /// When the oldest hold times out (its `since` plus `timeout`), if any reply is held: the loop's deadline for ending connections whose client never reads.
    pub fn next_expiry(&self, timeout: u64) -> Option<u64> {
        self.holds
            .first()
            .map(|&(since, _)| since.saturating_add(timeout))
    }

    /// Keys whose hold is older than `timeout` at `now`: these connections end. Only the holds are looked at, oldest first (nothing when none is held).
    pub fn expired(&self, now: u64, timeout: u64) -> Vec<u64> {
        self.holds
            .iter()
            .take_while(|&&(since, _)| now.saturating_sub(since) >= timeout)
            .map(|&(_, k)| k)
            .collect()
    }

    /// The keys of the connections of `top` and every account below it: only that subtree is walked (its accounts, and the index
    /// entries of each), never the server's other connections.
    pub fn keys_within(&self, accounts: &Accounts, top: AccountId) -> Vec<u64> {
        let mut out = Vec::new();
        for a in accounts.subtree(top) {
            out.extend(self.by_acct.range((a, 0)..=(a, u64::MAX)).map(|&(_, k)| k));
        }
        out
    }

    /// All keys.
    pub fn keys(&self) -> Vec<u64> {
        self.map.keys().copied().collect()
    }
}
