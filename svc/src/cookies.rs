//! The cookies of a stream endpoint channel's `Connect` and `Accept` requests (OD207, S9-SPEC amendment of 2026-11-30).
//!
//! `Connect` and `Accept` have no reply; a client waits for their **notices** (`Connected`, `ConnectFailed`, `Accepted`), and one
//! that gave up and posted again must not get a second connection. The cookie is the request id: a [`CookieTable`] (one per endpoint
//! channel) remembers the cookies of its requests, and a request whose cookie it holds is not acted on again: its handles are closed,
//! the first notice is sent again if it has been sent, and if it is still to come its one notice answers both.
//!
//! The bound is [`MAX_ANSWERED`] answered cookies (the most recent) and **every pending one** (the caller bounds those: a stream
//! channel acts on one `Connect`, a listener has at most `POSTED_ACCEPTS_MAX` accepts posted). The charge is T296's: an entry costs
//! [`ENTRY_BYTES`] and a reserve of [`RESERVE`] bytes for its notice, held bytes of the connection's account, taken when the cookie
//! arrives (before anything is done) and given back when the entry goes. Pure: no I/O.

use crate::ids::{ENTRY_BYTES, MAX_IDS, RESERVE};
use crate::{AccountId, Accounts};
use alloc::collections::VecDeque;
use alloc::vec::Vec;

/// The answered cookies a table keeps (the same bound as the request-id table).
pub const MAX_ANSWERED: usize = MAX_IDS;

#[derive(Debug)]
enum State {
    /// The first request was acted on; its notice has not been sent.
    Pending,
    /// The notice that answered it.
    Done(Vec<u8>),
}

#[derive(Debug)]
struct Entry {
    cookie: u32,
    state: State,
}

/// What [`CookieTable::begin`] decided.
#[derive(Debug, PartialEq, Eq)]
pub enum CookieBegin {
    /// A new cookie: act on the request (it is pending now).
    New,
    /// Already answered: send these bytes (the first notice) again; close the request's handles and do nothing else.
    Replay(Vec<u8>),
    /// Still pending: close the request's handles and do nothing; the first request's notice answers both.
    InFlight,
    /// The account has no room for the entry: refuse the request without acting on it.
    Quota,
}

/// One channel's remembered cookies.
#[derive(Debug, Default)]
pub struct CookieTable {
    entries: VecDeque<Entry>,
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

    fn position(&self, cookie: u32) -> Option<usize> {
        self.entries.iter().position(|e| e.cookie == cookie)
    }

    fn answered(&self) -> usize {
        self.entries
            .iter()
            .filter(|e| matches!(e.state, State::Done(_)))
            .count()
    }

    fn drop_oldest_answered(&mut self, accounts: &mut Accounts, account: AccountId) -> bool {
        match self
            .entries
            .iter()
            .position(|e| matches!(e.state, State::Done(_)))
        {
            Some(i) => {
                self.entries.remove(i);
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
        if let Some(i) = self.position(cookie) {
            return match &self.entries[i].state {
                State::Done(bytes) => CookieBegin::Replay(bytes.clone()),
                State::Pending => CookieBegin::InFlight,
            };
        }
        while self.answered() >= MAX_ANSWERED {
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
        self.entries.push_back(Entry {
            cookie,
            state: State::Pending,
        });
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
        let Some(i) = self.position(cookie) else {
            return;
        };
        if !matches!(self.entries[i].state, State::Pending) {
            return;
        }
        let mut bytes = Vec::new();
        if notice.len() > RESERVE as usize || bytes.try_reserve_exact(notice.len()).is_err() {
            self.entries.remove(i);
            accounts.release_held(account, ENTRY_BYTES + RESERVE);
            return;
        }
        bytes.extend_from_slice(notice);
        self.entries[i].state = State::Done(bytes);
    }

    /// Forget a **pending** `cookie` (its request ended without a notice: a posted accept whose channel the client closed). An
    /// answered cookie stays: its notice may be asked for again.
    pub fn forget(&mut self, accounts: &mut Accounts, account: AccountId, cookie: u32) {
        if let Some(i) = self
            .position(cookie)
            .filter(|&i| matches!(self.entries[i].state, State::Pending))
        {
            self.entries.remove(i);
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
    }
}
