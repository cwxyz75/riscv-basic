//! The cookies of a stream endpoint channel's `Connect` and `Accept` requests (OD207, S9-SPEC amendment of 2026-11-30).
//!
//! `Connect` and `Accept` have no reply; a client waits for their **notices** (`Connected`, `ConnectFailed`, `Accepted`), and one
//! that gave up and posted again must not get a second connection. The cookie is the request id: a [`CookieTable`] (one per endpoint
//! channel) remembers the cookies of its requests, and a request whose cookie it holds is not acted on again: its handles are closed,
//! the first notice is sent again if it has been sent, and if it is still to come its one notice answers both.
//!
//! The bound is [`MAX_ANSWERED`] answered cookies (the most recent) and **every pending one** (the caller bounds those: a stream
//! channel acts on one `Connect`, a listener's posted accepts have no count of their own: each is one entry, charged to the account). The charge is T296's: an entry costs
//! [`ENTRY_BYTES`] and a reserve of [`RESERVE`] bytes for its notice, held bytes of the connection's account, taken when the cookie
//! arrives (before anything is done) and given back when the entry goes. Pure: no I/O.

use crate::{AccountId, Accounts};
use falloc::{FMap, Reserved};

/// The answered cookies a table keeps.
pub const MAX_ANSWERED: usize = 16;
/// What an entry costs the account besides the notice it holds (the cookie, the hash and the bookkeeping).
pub const ENTRY_BYTES: u32 = 32;
/// What a cookie reserves when it begins, for its notice: most notices fit in it, so the charge that can fail comes **before** the server
/// acts, and a request is refused (`Quota`) rather than answered and then forgotten.
pub const RESERVE: u32 = 64;

/// A notice kept for a replay: at most [`RESERVE`] bytes, held inline (a replay allocates nothing).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Notice {
    len: u8,
    buf: [u8; RESERVE as usize],
}

impl Notice {
    /// The notice, or `None` if it is longer than [`RESERVE`].
    pub fn new(bytes: &[u8]) -> Option<Notice> {
        let mut buf = [0u8; RESERVE as usize];
        buf.get_mut(..bytes.len())?.copy_from_slice(bytes);
        Some(Notice {
            len: bytes.len() as u8,
            buf,
        })
    }
}

impl core::ops::Deref for Notice {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        self.buf.get(..self.len as usize).unwrap_or(&[])
    }
}

#[derive(Debug)]
enum State {
    /// The first request was acted on; its notice has not been sent.
    Pending,
    /// The notice that answered it.
    Done(Notice),
}

#[derive(Debug)]
struct Entry {
    /// When the cookie began: the order in which the answered ones are dropped (the oldest first).
    seq: u64,
    state: State,
}

/// What [`CookieTable::begin`] decided.
#[derive(Debug, PartialEq, Eq)]
pub enum CookieBegin {
    /// A new cookie: act on the request (it is pending now).
    New,
    /// Already answered: send these bytes (the first notice) again; close the request's handles and do nothing else.
    Replay(Notice),
    /// The table could not make the room for the entry: refuse the request without acting on it (nothing changed).
    NoMemory,
    /// Still pending: close the request's handles and do nothing; the first request's notice answers both.
    InFlight,
    /// The account has no room for the entry: refuse the request without acting on it.
    Quota,
}

/// One channel's remembered cookies.
#[derive(Debug, Default)]
pub struct CookieTable {
    /// Each cookie's entry: a lookup, however many are pending.
    entries: FMap<u32, Entry>,
    /// The answered cookies by the order they began: the oldest is the first row.
    answered: FMap<u64, u32>,
    next_seq: u64,
}

impl CookieTable {
    pub fn new() -> CookieTable {
        CookieTable::default()
    }

    /// Cookies held (pending and answered).
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Bytes charged to the account for the entries held.
    pub fn charged(&self) -> u32 {
        self.entries.len() as u32 * (ENTRY_BYTES + RESERVE)
    }

    fn drop_oldest_answered(&mut self, accounts: &mut Accounts, account: AccountId) -> bool {
        let oldest = self.answered.first_key_value().map(|(s, c)| (*s, *c));
        match oldest {
            Some((seq, cookie)) => {
                self.answered.remove(&seq);
                self.entries.remove(&cookie);
                accounts.release_held(account, ENTRY_BYTES + RESERVE);
                true
            }
            None => false,
        }
    }

    /// A `Connect` or `Accept` with cookie `cookie` has arrived.
    pub fn begin(
        &mut self,
        accounts: &mut Accounts,
        account: AccountId,
        cookie: u32,
    ) -> CookieBegin {
        if let Some(e) = self.entries.get(&cookie) {
            return match &e.state {
                State::Done(bytes) => CookieBegin::Replay(*bytes),
                State::Pending => CookieBegin::InFlight,
            };
        }
        // (the entry's room is made before anything is dropped or charged: a refusal changes nothing)
        if self.entries.reserve(1).is_err() {
            return CookieBegin::NoMemory;
        }
        while self.answered.len() >= MAX_ANSWERED {
            self.drop_oldest_answered(accounts, account);
        }
        while accounts
            .charge_held(account, ENTRY_BYTES + RESERVE)
            .is_err()
        {
            if !self.drop_oldest_answered(accounts, account) {
                return CookieBegin::Quota;
            }
        }
        let seq = self.next_seq;
        self.next_seq += 1;
        self.entries
            .insert_reserved(
                cookie,
                Entry {
                    seq,
                    state: State::Pending,
                },
            )
            .reserved();
        CookieBegin::New
    }

    /// The notice that answers `cookie` is being sent: remember it. A cookie that is not pending (it was forgotten, or never began)
    /// is ignored; a notice larger than the reserve is not remembered (the entry goes; none of the stack's notices is that large).
    pub fn record(
        &mut self,
        accounts: &mut Accounts,
        account: AccountId,
        cookie: u32,
        notice: &[u8],
    ) {
        let Some(e) = self.entries.get_mut(&cookie) else {
            return;
        };
        if !matches!(e.state, State::Pending) {
            return;
        }
        // (a notice larger than the reserve, or a table that cannot make the room for the answered row, is not remembered: the entry goes)
        let seq = e.seq;
        let kept = Notice::new(notice).filter(|_| self.answered.try_insert(seq, cookie).is_ok());
        let Some(kept) = kept else {
            self.entries.remove(&cookie);
            accounts.release_held(account, ENTRY_BYTES + RESERVE);
            return;
        };
        if let Some(e) = self.entries.get_mut(&cookie) {
            e.state = State::Done(kept);
        }
    }

    /// Forget a **pending** `cookie` (its request ended without a notice: a posted accept whose channel the client closed). An
    /// answered cookie stays: its notice may be asked for again.
    pub fn forget(&mut self, accounts: &mut Accounts, account: AccountId, cookie: u32) {
        if self
            .entries
            .get(&cookie)
            .is_some_and(|e| matches!(e.state, State::Pending))
        {
            self.entries.remove(&cookie);
            accounts.release_held(account, ENTRY_BYTES + RESERVE);
        }
    }

    /// Release everything charged (the channel ended).
    pub fn release_all(&mut self, accounts: &mut Accounts, account: AccountId) {
        let charged = self.charged();
        if charged != 0 {
            accounts.release_held(account, charged);
        }
        self.entries.clear();
        self.answered.clear();
    }
}
