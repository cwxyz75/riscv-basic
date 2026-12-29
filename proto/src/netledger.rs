//! What the stack's listeners' connections cost, and who pays (NLIM3, NET7, NET13): the decisions `netd` makes when the core asks its
//! owner to admit a connection's record at a SYN and its buffers at the handshake's last ACK, and when the core says the bytes were
//! admitted, the connection was accepted by a stream, or it was released. Pure functions and a table over `svc::Accounts` and the pool's
//! [`Pressure`], so that every charge and every refund is tested on the host; `netd` only supplies the heap's answer. The tables are on `falloc`
//! (FA10): a refused allocation changes nothing.

use crate::net::Pressure;
use falloc::{FMap, NoMemory, Reserved};
use svc::{AccountId, Accounts};

/// Charge `bytes` to `account` for a listener's connection: a record (`buffers` false) whatever the pool's pressure, buffers only when the
/// pool is not under pressure and the heap has room (`room`). A refusal changes nothing.
fn admit(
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
///
/// **No allocation can fail between a charge and its row** (FA10): the core admits bytes first and says which connection they are for later
/// (its `Admitted` event), so [`Ledger::admit`] keeps room for every admission still to be recorded before it charges anything.
#[derive(Default)]
pub struct Ledger {
    charged: FMap<u32, Charge>,
    /// Admissions charged and not yet recorded ([`Ledger::admitted`]) or given back ([`Ledger::refund`]).
    owed: usize,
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

    /// The rows, by connection id.
    pub fn iter(&self) -> impl Iterator<Item = (u32, &Charge)> {
        self.charged.iter().map(|(&i, c)| (i, c))
    }

    /// The rows there are and are promised, and one more: what a table with at most one entry a connection (`netd`'s parked wants) makes room
    /// for before the next connection is charged.
    pub fn rows_after_next(&self) -> usize {
        self.charged.len() + self.owed + 1
    }

    /// Keep room for one row more than the admissions still owed theirs: a following [`Ledger::insert`] cannot fail. `NoMemory` changes nothing.
    pub fn reserve(&mut self) -> Result<(), NoMemory> {
        self.charged.reserve(self.owed + 1)
    }

    /// The row of a connection the owner made itself (an active open). `NoMemory` changes nothing.
    pub fn insert(&mut self, conn: u32, c: Charge) -> Result<(), NoMemory> {
        self.reserve()?;
        self.charged.insert_reserved(conn, c).map(drop)
    }

    pub fn len(&self) -> usize {
        self.charged.len()
    }

    pub fn is_empty(&self) -> bool {
        self.charged.is_empty()
    }

    /// The core asks to admit `bytes` for a connection of the listener whose account is `account`: room for its row first, then [`admit`]. A
    /// refusal (no memory for the row, or what [`admit`] refuses) changes nothing. A `true` is followed by one [`Ledger::admitted`] or one
    /// [`Ledger::refund`].
    pub fn admit(
        &mut self,
        accounts: &mut Accounts,
        pressure: &mut Pressure,
        account: AccountId,
        bytes: u64,
        buffers: bool,
        room: bool,
    ) -> bool {
        if self.reserve().is_err() || !admit(accounts, pressure, account, bytes, buffers, room) {
            return false;
        }
        self.owed += 1;
        true
    }

    /// The core gives back `bytes` it was just admitted (it could not make the connection): [`release`].
    pub fn refund(
        &mut self,
        accounts: &mut Accounts,
        pressure: &mut Pressure,
        account: AccountId,
        bytes: u64,
    ) {
        release(accounts, pressure, account, bytes);
        self.owed = self.owed.saturating_sub(1);
    }

    /// The core admitted `bytes` for a connection of the listener whose account is `account`: its record first (held over), then its buffers.
    /// Never allocates: [`Ledger::admit`] kept the room.
    pub fn admitted(&mut self, conn: u32, account: AccountId, bytes: u64) {
        self.owed = self.owed.saturating_sub(1);
        match self.charged.get_mut(&conn) {
            Some(c) => c.buffers += bytes,
            None => self
                .charged
                .insert_reserved(
                    conn,
                    Charge {
                        account,
                        buffers: 0,
                        held_over: bytes,
                    },
                )
                .map(drop)
                .reserved(),
        }
    }

    /// The caller of an `Accept` (`caller`) is matched with the queued connection `conn` (OD442 (1)): what the listener's account held for it, its record and
    /// its buffers, is given back, and the caller's account is charged `stream_bytes` (the stream's own record, which `netd` keeps) and the buffers, which are
    /// the stream's now. One charge to the caller, so that a pool full of queued records still has room for the one that takes its place. A refusal changes
    /// nothing (`Err`, saying whether the pool or the caller's account refused): the connection stays queued, charged to the listener, and the caller's
    /// `Accept` fails. What was moved is returned for [`Ledger::unaccepted`].
    pub fn accepted(
        &mut self,
        accounts: &mut Accounts,
        pressure: &mut Pressure,
        conn: u32,
        caller: AccountId,
        stream_bytes: u64,
    ) -> Result<Moved, Refused> {
        let Some(c) = self.charged.get(&conn) else {
            // (a connection the ledger does not know holds nothing: the caller is charged its record alone)
            return match accounts.charge_stream(caller, stream_bytes) {
                Ok(()) => {
                    pressure.update(accounts.stream_usage(svc::ROOT).unwrap_or(0));
                    Ok(Moved {
                        from: caller,
                        buffers: 0,
                        record: 0,
                    })
                }
                Err(_) => Err(if stream_bytes > accounts.stream_left(svc::ROOT) {
                    Refused::Pool
                } else {
                    Refused::Quota
                }),
            };
        };
        let moved = Moved {
            from: c.account,
            buffers: c.buffers,
            record: c.held_over,
        };
        release(accounts, pressure, moved.from, moved.buffers + moved.record);
        let want = stream_bytes + moved.buffers;
        if accounts.charge_stream(caller, want).is_err() {
            // (what was released is room the pool has: the charge goes back exactly)
            let again = accounts.charge_stream(moved.from, moved.buffers + moved.record);
            debug_assert!(again.is_ok(), "the listener's own charge came back");
            pressure.update(accounts.stream_usage(svc::ROOT).unwrap_or(0));
            return Err(if want > accounts.stream_left(svc::ROOT) {
                Refused::Pool
            } else {
                Refused::Quota
            });
        }
        pressure.update(accounts.stream_usage(svc::ROOT).unwrap_or(0));
        if let Some(c) = self.charged.get_mut(&conn) {
            c.account = caller;
            c.held_over = 0;
        }
        Ok(moved)
    }

    /// The caller of an `Accept` that was matched has gone (OD442 (5)): the connection is put back as it was. The caller's account gives back the buffers (its
    /// stream's own record is the caller's to refund, which closing the stream does), and the listener's account is charged what it held. Call it after the stream's
    /// record has been given back, so that the pool has the room.
    pub fn unaccepted(
        &mut self,
        accounts: &mut Accounts,
        pressure: &mut Pressure,
        conn: u32,
        moved: Moved,
    ) {
        if let Some(c) = self.charged.get_mut(&conn) {
            release(accounts, pressure, c.account, moved.buffers);
            let again = accounts.charge_stream(moved.from, moved.buffers + moved.record);
            debug_assert!(again.is_ok(), "the listener's own charge came back");
            pressure.update(accounts.stream_usage(svc::ROOT).unwrap_or(0));
            c.account = moved.from;
            c.held_over = moved.record;
        }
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

/// What `Ledger::accepted` moved off the listener's account: what to give back if the caller is gone.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Moved {
    /// The account that was charged while the connection queued (the listener's).
    pub from: AccountId,
    pub buffers: u64,
    /// The connection's record, held over for it.
    pub record: u64,
}

/// Why the caller of an `Accept` could not be charged for the connection it was matched with.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Refused {
    /// The pool has not that much left (`NO_BUFFERS`, Linux's `ENOBUFS`).
    Pool,
    /// The caller's own account is at its limit: nothing the pool does cures it.
    Quota,
}
