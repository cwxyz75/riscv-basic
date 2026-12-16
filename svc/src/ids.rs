//! The table of recent request outcomes of one connection (OD189, OD193; `docs/reference/REQUEST-IDS.md`).
//!
//! A client that stops waiting for a reply does not know whether the server acted, so it asks again with the same request id and the
//! retry mark. A server that gives every state-changing request an entry here ([`IdTable::begin`]) and records the reply it sends
//! ([`IdTable::record`]) answers a retry from the table, without acting twice. The table is **bounded**: it keeps the connection's
//! [`MAX_IDS`] most recent requests, and the oldest is forgotten when a newer one needs the room (a retry of a request that is no
//! longer here is acted on as a new request, which is the bound the protocols state). Every outcome kept is **charged to the
//! connection's account** as held bytes ([`ENTRY_BYTES`] and the reply's length), all or nothing along the chain of accounts, and
//! released when the entry goes. Pure: no I/O; the runtime and the servers outside it call it.

use crate::room::Room;
use crate::{AccountId, Accounts, Refuse};
use alloc::collections::VecDeque;
use alloc::vec::Vec;

/// The most requests of one connection the table remembers (pending and answered together).
pub const MAX_IDS: usize = 16;
/// What an entry costs the account besides the reply it holds (the id, the hash and the bookkeeping).
pub const ENTRY_BYTES: u32 = 32;
/// The largest reply a table keeps. No request that needs an id has a larger one; a reply above it is not remembered.
pub const MAX_OUTCOME: usize = 2048;
/// What a request reserves when it begins, for its reply: most replies fit in it, so the charge that can fail comes **before** the
/// server acts, and a request is refused (`Quota`) rather than answered and then forgotten.
pub const RESERVE: u32 = 64;

#[derive(Debug)]
enum State {
    /// The request is being served: no reply yet (a retry waits for the one reply, which carries the same id).
    Pending,
    Done(Vec<u8>),
    /// The reply was larger than the reserve and the account had no room for the rest: it was sent and is not kept.
    Lost,
}

#[derive(Debug)]
struct Entry {
    id: u32,
    fp: u64,
    state: State,
    /// What this entry is charged to the account (0 while pending).
    charged: u32,
}

/// What [`IdTable::begin`] decided.
#[derive(Debug, PartialEq, Eq)]
pub enum Begin {
    /// Act on the request (it is new, or a retry of one this table has forgotten): the entry is pending now.
    New,
    /// A retry of a request already answered: send these bytes again and do not act.
    Replay(Vec<u8>),
    /// A retry of a request still being served: do nothing, its one reply carries the same id.
    InFlight,
    /// The account has no room for the entry: refuse the request (`QUOTA`) **without acting**.
    Quota,
    /// The server's heap cannot grow by the entry (`Room`): refuse the request (`NO_MEMORY`) **without acting**.
    NoMemory,
    /// A retry of a request whose large reply could not be kept: the first outcome is unknown to the table (the runtime ends the
    /// connection rather than act twice or answer wrongly).
    Lost,
}

/// One connection's recent request outcomes.
#[derive(Debug, Default)]
pub struct IdTable {
    entries: VecDeque<Entry>,
}

impl IdTable {
    pub fn new() -> IdTable {
        IdTable::default()
    }

    /// Entries held (pending and answered).
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Bytes charged to the account for the entries held.
    pub fn charged(&self) -> u32 {
        self.entries.iter().map(|e| e.charged).sum()
    }

    fn position(&self, id: u32) -> Option<usize> {
        self.entries.iter().position(|e| e.id == id)
    }

    fn drop_entry(&mut self, accounts: &mut Accounts, account: AccountId, at: usize) {
        if let Some(e) = self.entries.remove(at) {
            if e.charged != 0 {
                accounts.release_held(account, e.charged);
            }
        }
    }

    /// A request with id `id` and hash `fp` has arrived (`retry`: it carries the retry mark). A retry of a request this table
    /// holds, with the same hash, is answered from it; anything else is new, replaces an entry that reuses its id, and makes the
    /// oldest entry go if the table is full.
    pub fn begin(
        &mut self,
        accounts: &mut Accounts,
        room: &mut dyn Room,
        account: AccountId,
        id: u32,
        fp: u64,
        retry: bool,
    ) -> Begin {
        if let Some(i) = self.position(id) {
            let e = &self.entries[i];
            if retry && e.fp == fp {
                return match &e.state {
                    State::Done(bytes) => {
                        // (a copy that cannot fail the server: no memory is `NoMemory`, and the retry is refused unacted)
                        let mut copy = Vec::new();
                        if copy.try_reserve_exact(bytes.len()).is_err() {
                            return Begin::NoMemory;
                        }
                        copy.extend_from_slice(bytes);
                        Begin::Replay(copy)
                    }
                    State::Pending => Begin::InFlight,
                    State::Lost => Begin::Lost,
                };
            }
        }
        // the table's own storage, asked of the heap before anything changes: a refusal changes nothing (a full table grows no more)
        if self.entries.len() < MAX_IDS
            && self.entries.len() == self.entries.capacity()
            && self.position(id).is_none()
            && (!room.room(MAX_IDS * core::mem::size_of::<Entry>())
                || self.entries.try_reserve(1).is_err())
        {
            return Begin::NoMemory;
        }
        if let Some(i) = self.position(id) {
            // a different request that reuses the id: the old outcome is no longer the one this id names
            self.drop_entry(accounts, account, i);
        }
        while self.entries.len() >= MAX_IDS {
            self.drop_entry(accounts, account, 0);
        }
        // the entry's own cost and the reserve for its reply, charged now: from here on the reply can be kept
        let need = ENTRY_BYTES + RESERVE;
        while accounts.charge_held(account, need).is_err() {
            match self
                .entries
                .iter()
                .position(|v| !matches!(v.state, State::Pending))
            {
                Some(v) => self.drop_entry(accounts, account, v),
                None => return Begin::Quota,
            }
        }
        self.entries.push_back(Entry {
            id,
            fp,
            state: State::Pending,
            charged: need,
        });
        Begin::New
    }

    /// The reply to request `id` has been sent: remember it (a reply for an id with no pending entry, which is a request that needed
    /// none or was forgotten meanwhile, is ignored). A reply that fits the reserve is kept with nothing more to charge; a larger one
    /// is charged the rest, the connection's older answered entries going first if the account has no room, and if it still has
    /// none the entry becomes `Lost` (the reply was sent; a retry of it ends the connection). Never fails: the server has acted.
    pub fn record(
        &mut self,
        accounts: &mut Accounts,
        account: AccountId,
        id: u32,
        reply: &[u8],
    ) -> Result<(), Refuse> {
        let Some(i) = self.position(id) else {
            return Ok(());
        };
        if !matches!(self.entries[i].state, State::Pending) {
            return Ok(());
        }
        if reply.len() > MAX_OUTCOME {
            self.entries[i].state = State::Lost;
            return Ok(());
        }
        let extra = (reply.len() as u32).saturating_sub(RESERVE);
        if extra != 0 {
            loop {
                match accounts.charge_held(account, extra) {
                    Ok(()) => break,
                    Err(_) => {
                        let victim = self
                            .entries
                            .iter()
                            .position(|v| v.id != id && matches!(v.state, State::Done(_)));
                        match victim {
                            Some(v) => self.drop_entry(accounts, account, v),
                            None => {
                                if let Some(i) = self.position(id) {
                                    self.entries[i].state = State::Lost;
                                }
                                return Ok(());
                            }
                        }
                    }
                }
            }
        }
        let mut bytes = Vec::new();
        if bytes.try_reserve_exact(reply.len()).is_err() {
            if extra != 0 {
                accounts.release_held(account, extra);
            }
            if let Some(i) = self.position(id) {
                self.entries[i].state = State::Lost;
            }
            return Ok(());
        }
        bytes.extend_from_slice(reply);
        // the victim search above may have moved the entry
        if let Some(i) = self.position(id) {
            let e = &mut self.entries[i];
            e.state = State::Done(bytes);
            e.charged += extra;
        } else if extra != 0 {
            accounts.release_held(account, extra);
        }
        Ok(())
    }

    /// Release everything charged (the connection ended).
    pub fn release_all(&mut self, accounts: &mut Accounts, account: AccountId) {
        let charged = self.charged();
        if charged != 0 {
            accounts.release_held(account, charged);
        }
        self.entries.clear();
    }
}

/// The same table for a server that does not run on the service runtime (the shell's spawn channels, the console server's control
/// channel): one connection, with an account pool of its own to charge. It is [`IdTable`] and an [`Accounts`] with `held_bytes`
/// to give, so the bound and the charge are the runtime's.
pub struct Standalone {
    accounts: Accounts,
    table: IdTable,
}

impl Standalone {
    /// A table whose outcomes may hold `held_bytes` in all.
    pub fn new(held_bytes: u32) -> Standalone {
        let pool = crate::Limits {
            conns: 1,
            held_bytes,
            inflight: 1,
            stream_bytes: 0,
            file_bytes: u32::MAX,
        };
        Standalone {
            accounts: Accounts::new(pool),
            table: IdTable::new(),
        }
    }

    /// See [`IdTable::begin`].
    pub fn begin(&mut self, id: u32, fp: u64, retry: bool) -> Begin {
        self.table.begin(
            &mut self.accounts,
            &mut crate::Always,
            crate::ROOT,
            id,
            fp,
            retry,
        )
    }

    /// See [`IdTable::record`].
    pub fn record(&mut self, id: u32, reply: &[u8]) -> Result<(), Refuse> {
        self.table
            .record(&mut self.accounts, crate::ROOT, id, reply)
    }

    /// Entries held and the bytes charged for them.
    pub fn held(&self) -> (usize, u32) {
        (self.table.len(), self.table.charged())
    }
}
