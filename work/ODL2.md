---
id: ODL2
kind: slice
title: "obj0-delete 2: OBJ0 deleted: bkl.rs, Class::Obj0 and the old accessors; the INVARIANTS lock order and SYSCALLS.md's execution model rewritten"
area: kernel
horizon: long
complexity: M
change_risk: M
epic: obj0-delete
blocked_by: [ODL1]
refs: [ODL0, OSP7, OD316, OD326, OD327, KERNEL-V1-SPEC, SCHED-SMP-SPEC, T70, K1, K5, K6, G1, X3, X7]
---

**What.** OSP7's deletion part, now that nothing takes the lock (ODL1).
- **Delete** `kernel/src/bkl.rs` (`bkl::section`, `lock`, `try_lock`, `ensure`, `release_all`, `reacquire`, the BKL probe and its tests that only
  test that lock), `Class::Obj0` from `klock::Class` and `Class::ALL`, and **renumber** the later classes (the discriminant is the index plus one;
  `klock::stats`, the suite's `LockTakes::CLASSES`, `PAIR_MAY_CONTEND` and `lock_census.py`'s class table follow, as OD327 (2) did for `PROCS`).
- **Delete** `user::state()`, `with_state`, `any_state`, `locked_state` and its `*_section` and `in_process*` wrappers: shared state is reachable
  only through a lock guard or an epoch pin (KERNEL-V1-SPEC 6). `UserState` is gone or holds only per-domain handles with no lock of its own.
- **The quiet-path probes (K6, T70 hazard 7).** The global counts `n_suspended` and `n_interrupts` (and `n_pending_regs`) are gone since TTB3; what
  the quiet path reads now is the thread's own `stop_owed`, `regs_owed` and interrupt flag (TTB3) and the process's attention word and `killed`
  (ORG4, OLF1). This ticket re-checks each against the lock that decides it: each is an atomic written under that lock (the own `THREAD`, or before
  the attention bump) and read with no lock on the quiet path; the probe may see the old value, and the full path re-checks under the lock. INVARIANTS
  K6 says so.
- **Docs in place (reference, not specs).** INVARIANTS: the lock-order section is the order in force (`klock::Class` after the deletion), the
  old "planned" table folds in, retired classes go; K1 to K6, G1, C3b, X3 and X7 retired or rewritten; every row the program changed is
  checked. SYSCALLS.md: the execution model (no global lock; which calls are administrative, OD330 (2)). TEST-TOOLS.md: the census and
  allow-list without `OBJ0`.

**The design.** Nothing is added. The order loses its first class; no lock changes place relative to another.

**Allow-list.** `OBJ0` leaves the covered classes and the Sites table; `lock_census.py` refuses the name (a row or a site that names it fails
`check` and `sites`).

**Acceptance, written first.** `lock_census.py --self-test` gains a case: a census line with class `OBJ0` fails `check`. `grep -rn "bkl::\|with_state\|any_state\|locked_state" kernel/ ksys/ kcore/`
finds nothing (a check in `make docs-check`'s sites step). Every earlier test stays green.

**Review.** **Fable**, in this PR. **PR.** One PR into `epic/obj0-delete`.

(blocks: ODL3)
