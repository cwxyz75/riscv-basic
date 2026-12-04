//! The connection table and held replies: one backpressure policy for every service (R-SPEC.md section 2).
//!
//! A reply the client's queue cannot take is **held**: the connection is not read again until the hold
//! drains (the runtime waits on the client's WRITABLE, which means room for a maximum-size message, OF3; only a reply refused for quota or memory is tried on a timer); the held bytes are charged to the
//! connection's account; and a hold older than the timeout ends the connection.

use crate::cookies::{CookieBegin, CookieTable};
use crate::ids::{Begin, IdTable};
use crate::{AccountId, Accounts, Refuse};
use alloc::collections::BTreeMap;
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

struct Conn<C> {
    state: C,
    account: AccountId,
    held: Option<Held>,
    /// The recent outcomes of the connection's requests that need an id (OD189).
    ids: IdTable,
    /// The cookies of the connection's `Connect` and `Accept` requests (OD207).
    cookies: CookieTable,
}

/// The connections of one server, keyed by the number the port binding reports.
pub struct ConnTable<C> {
    map: BTreeMap<u64, Conn<C>>,
    next: u64,
    /// The held replies, by (when first held, connection): the loop asks for the oldest on every wakeup, so the answer is the first entry, not a
    /// scan of every connection (T192). Kept in step with each `Conn::held` by `hold`, `take_held`, `rehold` and `remove`.
    holds: alloc::collections::BTreeSet<(u64, u64)>,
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
            holds: alloc::collections::BTreeSet::new(),
        }
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    /// Add a connection owned by `account` (charged one connection, along the chain). The key is never
    /// reused while the server runs, so a stale port event cannot name a newer connection.
    pub fn insert(
        &mut self,
        accounts: &mut Accounts,
        account: AccountId,
        state: C,
    ) -> Result<u64, Refuse> {
        accounts.charge_conn(account)?;
        let key = self.next;
        self.next += 1;
        self.map.insert(
            key,
            Conn {
                state,
                account,
                held: None,
                ids: IdTable::new(),
                cookies: CookieTable::new(),
            },
        );
        Ok(key)
    }

    /// Remove a connection, releasing its connection charge and anything it was holding.
    pub fn remove(&mut self, accounts: &mut Accounts, key: u64) -> Option<C> {
        let mut c = self.map.remove(&key)?;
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
        key: u64,
        id: u32,
        fp: u64,
        retry: bool,
    ) -> Option<Begin> {
        let c = self.map.get_mut(&key)?;
        Some(c.ids.begin(accounts, c.account, id, fp, retry))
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
        bytes: Vec<u8>,
        handle: Option<u64>,
        now: u64,
    ) -> Result<(), Refuse> {
        let c = self.map.get_mut(&key).ok_or(Refuse::NoSuchConn)?;
        if c.held.is_some() {
            return Err(Refuse::Invalid);
        }
        let n = u32::try_from(bytes.len()).map_err(|_| Refuse::Quota)?;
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
    pub fn rehold(&mut self, accounts: &mut Accounts, key: u64, held: Held) -> Result<(), Refuse> {
        let c = self.map.get_mut(&key).ok_or(Refuse::NoSuchConn)?;
        let n = held.bytes.len() as u32;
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

    /// All keys.
    pub fn keys(&self) -> Vec<u64> {
        self.map.keys().copied().collect()
    }
}
