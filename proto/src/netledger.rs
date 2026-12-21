//! What the stack's listeners' connections cost, and who pays (NLIM3, NET7, NET13): the decisions `netd` makes when the core asks its
//! owner to admit a connection's record at a SYN and its buffers at the handshake's last ACK, and when the core says the bytes were
//! admitted, the connection was accepted by a stream, or it was released. Pure functions and a table over `svc::Accounts` and the pool's
//! [`Pressure`], so that every charge and every refund is tested on the host; `netd` only supplies the heap's answer.

// (`alloc` is named in this module only: FA10 and FA8 convert it, and the crate root no longer declares it)
extern crate alloc;

use crate::net::Pressure;
use alloc::collections::BTreeMap;
use svc::{AccountId, Accounts};

/// Charge `bytes` to `account` for a listener's connection: a record (`buffers` false) whatever the pool's pressure, buffers only when the
/// pool is not under pressure and the heap has room (`room`). A refusal changes nothing.
pub fn admit(
    accounts: &mut Accounts,
    pressure: &mut Pressure,
    account: AccountId,
    bytes: u64,
    buffers: bool,
    room: bool,
) -> bool {
    if buffers && (pressure.is_on() || !room) {
        return false;
    }
    if accounts.charge_stream(account, bytes).is_err() {
        return false;
    }
    pressure.update(accounts.stream_usage(svc::ROOT).unwrap_or(0));
    true
}

/// Give back exactly `bytes` to `account`'s pool.
pub fn release(accounts: &mut Accounts, pressure: &mut Pressure, account: AccountId, bytes: u64) {
    accounts.release_stream(account, bytes);
    pressure.update(accounts.stream_usage(svc::ROOT).unwrap_or(0));
}

/// What one connection holds against its account: the buffers at their current size, and, from the connection's admission at the SYN or
/// after its stream's channel closed, what is held over for its record (the connection and its socket live on until it is released).
#[derive(Debug, PartialEq, Eq)]
pub struct Charge {
    pub account: AccountId,
    pub buffers: u64,
    pub held_over: u64,
}

/// The charges of the connections the core has admitted, by connection id.
#[derive(Default)]
pub struct Ledger {
    charged: BTreeMap<u32, Charge>,
}

impl Ledger {
    pub fn new() -> Ledger {
        Ledger::default()
    }

    pub fn get(&self, conn: u32) -> Option<&Charge> {
        self.charged.get(&conn)
    }

    pub fn get_mut(&mut self, conn: u32) -> Option<&mut Charge> {
        self.charged.get_mut(&conn)
    }

    pub fn insert(&mut self, conn: u32, c: Charge) {
        self.charged.insert(conn, c);
    }

    pub fn len(&self) -> usize {
        self.charged.len()
    }

    pub fn is_empty(&self) -> bool {
        self.charged.is_empty()
    }

    /// The core admitted `bytes` for a connection of the listener whose account is `account`: its record first (held over), then its buffers.
    pub fn admitted(&mut self, conn: u32, account: AccountId, bytes: u64) {
        match self.charged.get_mut(&conn) {
            Some(c) => c.buffers += bytes,
            None => {
                self.charged.insert(
                    conn,
                    Charge {
                        account,
                        buffers: 0,
                        held_over: bytes,
                    },
                );
            }
        }
    }

    /// A stream of `stream_account` took the connection: its record is refunded (the stream paid its own when its accept was posted) and
    /// its buffers become the stream's. With `prepaid` the stream paid nothing when its accept was posted (the pool had no room, and the
    /// connection it was to take was already waiting): the connection's record stays, as the stream's own. `false`, with nothing changed, when the stream's account cannot take the buffers: the caller aborts
    /// the connection, and `released` gives everything back (`Err`, saying whether the pool or the account refused).
    pub fn accepted(
        &mut self,
        accounts: &mut Accounts,
        pressure: &mut Pressure,
        conn: u32,
        stream_account: AccountId,
        prepaid: bool,
    ) -> Result<(), Refused> {
        let Some(c) = self.charged.get(&conn) else {
            return Ok(());
        };
        let (old, buffers, record) = (c.account, c.buffers, c.held_over);
        if old != stream_account {
            if accounts.charge_stream(stream_account, buffers).is_err() {
                // (the pool's own room says which: a refusal the pool's room would cure, or the account's own limit)
                return Err(if buffers > accounts.stream_left(svc::ROOT) {
                    Refused::Pool
                } else {
                    Refused::Quota
                });
            }
            release(accounts, pressure, old, buffers);
        }
        if let Some(c) = self.charged.get_mut(&conn) {
            c.account = stream_account;
            c.held_over = 0;
        }
        if prepaid {
            if let Some(c) = self.charged.get_mut(&conn) {
                c.held_over = record;
            }
        } else {
            release(accounts, pressure, old, record);
        }
        if old != stream_account {
            // (the listener's account may have been waiting only for this)
            let _ = accounts.close(old);
        }
        Ok(())
    }

    /// The connection left the core's table: everything it held goes back. Returns the account it was charged to, for the caller to close
    /// if nothing holds it any more.
    pub fn released(
        &mut self,
        accounts: &mut Accounts,
        pressure: &mut Pressure,
        conn: u32,
    ) -> Option<AccountId> {
        let c = self.charged.remove(&conn)?;
        release(accounts, pressure, c.account, c.buffers + c.held_over);
        Some(c.account)
    }
}

/// Why a stream could not take the buffers of the connection it accepted.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Refused {
    /// The pool has not that much left: `ROOM` will say when it has.
    Pool,
    /// The stream's own account is at its limit: nothing the pool does cures it.
    Quota,
}

/// Does a connection waiting in the queue pay for the accept that takes it? A post refused by the pool (`NO_BUFFERS`) or by its account's own
/// limit (`QUOTA`: the account is full of the queue's own records) takes the oldest queued connection's record as the stream's own, so a
/// full queue never keeps its own accepts out. Any other refusal (a bad handle, no heap) is not cured by it.
pub fn queue_prepays(no_buffers: bool, quota: bool, queued: usize) -> bool {
    (no_buffers || quota) && queued > 0
}

/// The listeners whose posted accept was refused for want of memory (the pool had no room for its record, or the heap none for its rows),
/// each told once, by the `ROOM` notice, when memory has come back so that its client posts again (NLIM3): a client with nothing else to
/// wait for would otherwise have no event to wait on.
///
/// It allocates only when a listener is made (`reserve`, which can be refused like any other row of the listener): `push` and `pop` use the
/// room kept for each listener, so a refusal for want of memory is recorded when the heap has none. A listener is in the queue at most once
/// (the caller keeps that flag in the listener's own row). An entry whose listener closed stays until it is popped, and its room with it.
#[derive(Default)]
pub struct Starved {
    q: alloc::collections::VecDeque<u64>,
    /// Rooms kept: one for each listener and each entry of a listener that has closed.
    reserved: usize,
}

impl Starved {
    pub fn new() -> Starved {
        Starved::default()
    }

    /// Keep room for one more listener. `false`: the heap has none (the listener is refused NO_MEMORY).
    pub fn reserve(&mut self) -> bool {
        let want = self.reserved + 1;
        if self.q.capacity() < want && self.q.try_reserve(want - self.q.len()).is_err() {
            return false;
        }
        self.reserved = want;
        true
    }

    /// A listener that is not in the queue is gone, or an entry was popped for one that was: its room goes.
    pub fn release(&mut self) {
        self.reserved = self.reserved.saturating_sub(1);
        if self.q.is_empty() && self.q.capacity() > 2 * self.reserved.max(1) {
            self.q.shrink_to(self.reserved);
        }
    }

    /// The listener `key`'s post was refused for want of memory (once for each: the caller's flag). Allocates nothing.
    pub fn push(&mut self, key: u64) {
        debug_assert!(self.q.len() < self.q.capacity());
        self.q.push_back(key);
    }

    pub fn len(&self) -> usize {
        self.q.len()
    }

    /// Entries the queue can hold without growing.
    pub fn capacity(&self) -> usize {
        self.q.capacity()
    }

    pub fn is_empty(&self) -> bool {
        self.q.is_empty()
    }

    /// Is memory back for a post of `need` bytes: the pool has that left and the heap, asked now (`heap_room`), has room? The heap is asked,
    /// not remembered, so whatever freed it ends the wait.
    pub fn ready(&self, pool_left: u64, need: u64, heap_room: bool) -> bool {
        !self.q.is_empty() && heap_room && pool_left >= need
    }

    /// The listener to tell, the oldest first; it leaves the queue (a refusal after it puts it back).
    pub fn pop(&mut self) -> Option<u64> {
        self.q.pop_front()
    }
}
