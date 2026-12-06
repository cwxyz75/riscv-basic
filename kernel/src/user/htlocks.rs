//! The `HT` locks a call takes (OSP3, OD276, OD319): the handle tables it changes, locked in ascending process order **before** the address spaces
//! (`aslocks`) and the memory locks, because `HT` comes first in the order (after the object lock, which is still the one big lock until OSP5, and
//! before `AS`, `JOBS` and the rest). The call's pure code reaches a table it holds through `ksys::Handles` and `HtCell::held_mut`, which panic if this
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
        // SAFETY: the process's record is where it is, with its cell, for as long as the hold lives: a record leaves the process table only in the
        // teardown (`lifecycle`) and in `undo_publish`, both under the object lock, which the call that takes these holds keeps (or, for a section that
        // drops it, is the one thread of the process that is alive, and the teardown waits for the process's threads to end first).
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

    /// Process `pid`'s table (nothing when it is absent). The object lock is held, and no `AS` or `JOBS`. Allocates nothing.
    #[track_caller]
    pub(super) fn one(s: &UserState, pid: u64) -> TableLocks {
        TableLocks {
            first: hold(&s.procs, pid),
            second: None,
        }
    }

    /// The tables `need` names (`ksys::call_tables`), the lower process id first; equal ids take one. Allocates nothing.
    #[track_caller]
    pub(super) fn need(s: &UserState, need: ksys::TableNeed) -> TableLocks {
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

    /// The tables of call `n` (arguments `a`, caller `me`): `ksys::call_tables`, resolved now with the object lock held.
    #[track_caller]
    pub(super) fn of_call(s: &UserState, me: u64, n: usize, a: &[u64; 6]) -> TableLocks {
        TableLocks::need(s, ksys::call_tables(&s.objs, &s.procs, me, n, a))
    }
}
