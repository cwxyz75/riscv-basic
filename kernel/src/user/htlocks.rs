//! The `HT` locks a call takes (OSP3, OD276, OD319): the handle tables it changes, locked in ascending process order **before** the address spaces
//! (`aslocks`) and the memory locks, because `HT` comes first in the order (after the object lock, which is still the one big lock until OSP5, and
//! before `AS`, `JOB` and the rest). The call's pure code reaches a table it holds through `ksys::Handles` and `HtCell::held_mut`, which panic if this
//! hart does not hold it, so a call that is classified wrong fails at its first run.
//!
//! A lookup takes none of them (`kcore::hview::Lookup`: the cells of the table, inside an epoch read section): `ksys::call_tables` says which calls
//! only look handles up. A section that is entered with these held does not take them again (`HtCell::with_table_mut`).

use super::*;

/// Handle tables held until this is dropped (released last taken first, the order the checker and the saved interrupt state expect): none, one or two,
/// inline (no allocation; the checker's limit for `HT` is two, whatever the number of processes).
pub(super) struct TableLocks {
    first: Option<klock::htcell::HtHold>,
    second: Option<klock::htcell::HtHold>,
}

impl Drop for TableLocks {
    fn drop(&mut self) {
        drop(self.second.take());
        drop(self.first.take());
    }
}

/// The hold of process `pid`'s table (nothing when it is absent).
#[track_caller]
fn hold(procs: &ksys::ProcTable, pid: u64) -> Option<klock::htcell::HtHold> {
    procs.get(&pid).map(|p| {
        // SAFETY: the process's record is where it is, with its cell, for as long as the hold lives. A call with the object lock keeps it in the table (a
        // record leaves it only in the teardown and in `undo_publish`, both under that lock). A call with no object lock (OLF1: the process and thread calls)
        // is inside an epoch pin with interrupts off, and a teardown waits a grace period before it takes a removed record by value, so the record and its
        // cell outlive the call even when the process is torn down meanwhile.
        unsafe { p.handles.hold() }
    })
}

impl TableLocks {
    /// No table.
    pub(super) fn none() -> TableLocks {
        TableLocks {
            first: None,
            second: None,
        }
    }

    /// Process `pid`'s table (nothing when it is absent). No `AS` or the ledger's gate is held. Allocates nothing.
    #[track_caller]
    pub(super) fn one(s: &ksys::Shared, pid: u64) -> TableLocks {
        TableLocks {
            first: hold(&s.procs, pid),
            second: None,
        }
    }

    /// The table of a process whose record the caller has in hand (`cell` is its `handles`), or the caller's own (a call's context, `call::CallCx`): `one` without a
    /// look in the process table. No `AS` or the ledger's gate is held. Allocates nothing.
    #[track_caller]
    pub(super) fn of_cell(cell: &klock::htcell::HtCell) -> TableLocks {
        TableLocks {
            // SAFETY: the cell is a process's, inside its record: on the legacy path the record stays in the process table while the object lock is held by
            // this call, which holds it for as long as it holds this; on a path with no object lock (ORG4's `CallCx`, the memory calls since OMM3) the cell is
            // the caller's own, found through its process's header, and a process is torn down only after its last thread has ended, so it outlives the call.
            first: Some(unsafe { cell.hold() }),
            second: None,
        }
    }

    /// The tables `need` names (`ksys::call_tables`), the lower process id first; equal ids take one. Allocates nothing.
    #[track_caller]
    pub(super) fn need(s: &ksys::Shared, need: ksys::TableNeed) -> TableLocks {
        match need {
            ksys::TableNeed::None => TableLocks::none(),
            ksys::TableNeed::One(p) => TableLocks::one(s, p),
            ksys::TableNeed::Pair(a, b) if a == b => TableLocks::one(s, a),
            ksys::TableNeed::Pair(a, b) => {
                let (lo, hi) = if a < b { (a, b) } else { (b, a) };
                TableLocks {
                    first: hold(&s.procs, lo),
                    second: hold(&s.procs, hi),
                }
            }
        }
    }

    /// The tables of call `n` (arguments `a`, caller `me`): `ksys::call_tables`, resolved now (under the object lock or an epoch pin).
    #[track_caller]
    pub(super) fn of_call(s: &ksys::Shared, me: u64, n: usize, a: &[u64; 6]) -> TableLocks {
        TableLocks::need(s, ksys::call_tables(&s.reg, &s.procs, me, n, a))
    }

    /// `of_call` for the dispatcher, which looks the caller's record up next: when the call needs the caller's table alone (nearly every call that
    /// changes one), nothing is taken here and the answer is `Mine`, for the dispatcher to take through that record ([`TableLocks::of_cell`]) without
    /// a second look in the process table. A frame of its own (KT13: the dispatcher's is near its limit).
    #[track_caller]
    #[inline(never)]
    pub(super) fn of_call_or_mine(s: &ksys::Shared, me: u64, n: usize, a: &[u64; 6]) -> CallTables {
        match ksys::call_tables(&s.reg, &s.procs, me, n, a) {
            ksys::TableNeed::One(q) if q == me => CallTables::Mine,
            ksys::TableNeed::Pair(x, y) if x == me && y == me => CallTables::Mine,
            need => CallTables::Held(TableLocks::need(s, need)),
        }
    }
}

/// What [`TableLocks::of_call_or_mine`] decided: the tables it took, or the caller's alone, still to take (`Mine` holds nothing).
pub(super) enum CallTables {
    /// Held to the end of the call (only its drop is used).
    Held(#[allow(dead_code)] TableLocks),
    Mine,
}

/// The kernel's own handle table, held beside the tables of a [`TableLocks`] (taken after them: its instance is the last) by a call that makes an exception room
/// inside an address-space section, where `HT` cannot be taken: its inserts and its capacity are made under this hold (`HtCell::with_table_mut` finds it held).
/// Declared after the `TableLocks`, so it is released first.
pub(super) struct KernelHold {
    _hold: Option<klock::htcell::HtHold>,
}

impl KernelHold {
    /// The kernel's table, when a thread of process `pid` is covered by an exception channel (`ksys::exception::covered`): only then does the call make an exception
    /// room, so a spawn in an uncovered process holds no lock of the kernel's. A channel can begin to cover the process after this look: `thread_spawn` looks again
    /// under the target's `PROC`, and a room is made only with this hold (`ksys`'s `spawn_room`), the delivery making it otherwise.
    #[track_caller]
    pub(super) fn if_covered(s: &ksys::Shared, pid: u64) -> KernelHold {
        KernelHold {
            // SAFETY: the kernel's table is kept for good (`user::ktable`: a leaked share), so the cell outlives the hold.
            _hold: ksys::exception::covered(s, pid).then(|| unsafe { ktable().hold() }),
        }
    }
}
