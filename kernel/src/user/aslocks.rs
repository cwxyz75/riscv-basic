//! The `AS` locks a syscall takes (L17, SCHED-SMP-SPEC 3.3 and its amendment of 2026-12-04 (a), KERNEL-V1-SPEC 4.5): the address spaces it
//! touches, locked in ascending process order **before** the memory locks (`vmofam::Session`), because `AS` comes first in the order. A call that
//! names a process resolves its handle(s) first (`ksys::call_spaces`, under the object lock and before any `AS`) and locks only the spaces that
//! names: one, or a pair (T335 slice B). The pure code under them reaches a space through the holds (`ksys::Spaces`, handed to it in `PCtx`). The
//! owners' cells are found in the process table's index with no lock (OSP5 item 3, INVARIANTS PT2).
//!
//! While the big lock is held nothing else needs a process's address space except a page fault on another hart (L17 part c), which takes the
//! one lock and nothing else of the big lock's. A syscall never sleeps with these held: they are dropped (the value goes out of scope) before
//! any wait, as the memory locks are.

use super::*;

/// Address spaces held until this is dropped (released last taken first, the order the checker and the saved interrupt state expect): a
/// `ksys::Spaces`: none, one or two spaces, held inline (no allocation; the checker's limit for `AS` is two, whatever the number of processes).
pub(super) struct AsLocks(ksys::Spaces);

impl core::ops::Deref for AsLocks {
    type Target = ksys::Spaces;
    fn deref(&self) -> &ksys::Spaces {
        &self.0
    }
}

impl core::ops::DerefMut for AsLocks {
    fn deref_mut(&mut self) -> &mut ksys::Spaces {
        &mut self.0
    }
}

impl AsLocks {
    /// The address space of process `pid` (nothing when it is absent): found with **no lock** (OSP5 item 3, PT2: `super::proc_space`, a walker's share of
    /// the cell, which the process's teardown waits for). The state is not read: a caller that holds the big lock finds what the table holds (the index
    /// and the records change together under it). Allocates nothing.
    pub(super) fn one(_s: &UserState, pid: u64) -> AsLocks {
        AsLocks::of(pid)
    }

    /// `one` for a section that holds no object lock (a walk's visit).
    pub(super) fn of(pid: u64) -> AsLocks {
        AsLocks(ksys::Spaces::of_cells([
            super::proc_space(pid).map(|c| (pid, c)),
            None,
        ]))
    }

    /// The address spaces of processes `a` and `b`, the lower id first (equal ids take one; an absent process is left out): a call's source and
    /// target (SCHED-SMP-SPEC amendment of 2026-12-04 (a)). Found with no lock, as `one`. Allocates nothing.
    pub(super) fn pair(_s: &UserState, a: u64, b: u64) -> AsLocks {
        if a == b {
            return AsLocks::of(a);
        }
        AsLocks(ksys::Spaces::of_cells([
            super::proc_space(a).map(|c| (a, c)),
            super::proc_space(b).map(|c| (b, c)),
        ]))
    }

    /// No address space (a call that touches none).
    pub(super) fn none() -> AsLocks {
        AsLocks(ksys::Spaces::none())
    }

    /// The spaces `need` names (`ksys::call_spaces`: the call's handles resolved first).
    pub(super) fn need(s: &UserState, need: ksys::SpaceNeed) -> AsLocks {
        match need {
            ksys::SpaceNeed::None => AsLocks::none(),
            ksys::SpaceNeed::One(p) => AsLocks::one(s, p),
            ksys::SpaceNeed::Pair(a, b) => AsLocks::pair(s, a, b),
        }
    }

    /// The spaces the section of call `n` that resolves its handles holds (`ksys::call_spaces`, resolved now: the big lock is held and no `AS`).
    pub(super) fn of_call(s: &UserState, me: u64, n: usize, a: &[u64; 6]) -> AsLocks {
        // (the negative control of T335 check 6: `process_map` takes every space, as before the lift; the checker allows two)
        #[cfg(feature = "fault-as-take-all")]
        if n == nr::PROCESS_MAP {
            if let Ok(all) = ksys::Spaces::every(&s.procs) {
                return AsLocks(all);
            }
        }
        AsLocks::need(s, ksys::call_spaces(&s.reg, &s.procs, me, n, a))
    }
}

impl AsLocks {
    /// The spaces the section of memory call `n` that resolves its handles holds, with **no `OBJ0`** (OMM3): the handles resolved over the registry's slot
    /// cells in the caller's table `handles` (each lookup an epoch read, OD276), then the spaces they name found in the process table's index with no lock (a
    /// walker's share each, PT2). Allocates nothing (but for the negative control below).
    pub(super) fn of_cx(
        reg: &kcore::object::Registry<kcore::ipc::KObj>,
        handles: &klock::htcell::HtCell,
        me: u64,
        n: usize,
        a: &[u64; 6],
    ) -> AsLocks {
        // (the negative control of T335 check 6: `process_map` takes every space it finds, as before the lift; the checker allows two)
        #[cfg(feature = "fault-as-take-all")]
        if n == nr::PROCESS_MAP {
            let mut all = alloc::vec::Vec::new();
            for pid in 1..64u64 {
                if let Some(c) = super::proc_space(pid) {
                    all.push((pid, c));
                }
            }
            return AsLocks(ksys::Spaces::of_many(all));
        }
        AsLocks::need_free(ksys::call_spaces_with(reg, handles, me, n, a))
    }

    /// The spaces `need` names, found with no lock (as `need`, with no state).
    pub(super) fn need_free(need: ksys::SpaceNeed) -> AsLocks {
        match need {
            ksys::SpaceNeed::None => AsLocks::none(),
            ksys::SpaceNeed::One(p) => AsLocks::of(p),
            ksys::SpaceNeed::Pair(a, b) if a == b => AsLocks::of(a),
            ksys::SpaceNeed::Pair(a, b) => AsLocks(ksys::Spaces::of_cells([
                super::proc_space(a).map(|c| (a, c)),
                super::proc_space(b).map(|c| (b, c)),
            ])),
        }
    }
}

/// The hooks the `AS` lock runs on: this machine's interrupt state, hart number, spin watchdog and order checker.
pub fn install_hooks() {
    use klock::Machine as _;
    fn acquired(c: klock::Class, i: u32) {
        crate::bkl::Machine::acquired(c, i)
    }
    static HOOKS: klock::aslock::Hooks = klock::aslock::Hooks {
        irq_save: crate::bkl::Machine::irq_save,
        irq_restore: crate::bkl::Machine::irq_restore,
        hart: crate::bkl::Machine::hart,
        relax: crate::bkl::Machine::relax,
        acquired,
        released: crate::bkl::Machine::released,
        cycles: crate::bkl::Machine::cycles,
        counted: crate::bkl::Machine::counted,
        preemption_disabled: crate::bkl::Machine::preemption_disabled,
        pinned: crate::bkl::Machine::pinned,
        unpinned: crate::bkl::Machine::unpinned,
        preemption_disabled_masks_irqs: true,
    };
    klock::aslock::install(&HOOKS);
}
