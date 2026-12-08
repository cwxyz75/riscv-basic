---
id: OSP7
kind: slice
title: "obj-split 7: the entry, return, switch and interrupt paths take no object lock; the old global OBJ and the &'static mut accessors deleted; the epic's structural acceptance; docs"
area: sched
horizon: long
complexity: H
change_risk: H
epic: obj-split
blocked_by: [Q-TAILDRAIN]
refs: [OSP0, OD326, OD276, OD312, OD316, T70, T267, K1, K5, K6, G1, X3, X7, KERNEL-V1-SPEC, SCHED-SMP-SPEC, docs/prompts/sync-scale.md]
---

**2026-12-07 (OD326).** What OSP7 built is on `main` (OD325). Its unfinished part, deleting `OBJ0`, `user::state()`, `with_state`
and `any_state`, is answered by OD326 (Q-OBJ0 question 1: the end state stands). It moves to the last epic of the fix plan written
from the `lock-audit` program (LA0, closed 2026-12-08: its record is `docs/records/notes/2026-12-08-lock-census.md`), which takes this item over and closes it. Until the owner and the planner write that plan this item stays open; `Q-TAILDRAIN`, the census record's first open question, stands in for the plan as its blocker, and the plan replaces it.

**What.** OD316's last part. The audit of 2026-12-06 (OD312) found the old global `OBJ` taken outside system calls. Remove each
use:
- the syscall entry's FP save (`kernel/src/arch/riscv64/trap.rs` about line 637), which becomes per-thread state with no lock;
- `activate_current` on every full return (`trap.rs` about line 115) and the full-path tail, which read per-thread and per-hart
  state;
- device interrupts (`aia::deliver`, `trap.rs` about lines 792 and 802), which take their interrupt object's lock;
- user-timer expiry in the interrupt (`kernel/src/user/timers.rs` about lines 51 and 71), which takes `TIMERQ` and then the
  timer's lock (OSP4);
- the switch from trap tails (`switch_if_designated`) and window traps;
- a new thread's first run (`thread.rs` about line 779);
- `notify` and `cleanup_dead` after calls (`kernel/src/user/wake.rs`);
- the `bkl::lock` in `lock_free_syscall`.

Then:
- **Delete** the global `OBJ` instance (`kernel/src/bkl.rs`, the BKL probe and its tests where they only test that lock). Delete
  `user::state()`, `with_state` and `any_state`: shared state is reachable only through a lock guard or an epoch pin
  (KERNEL-V1-SPEC 6).
- **The quiet-path probes.** K6's quiet-path probes (`n_suspended`, `n_interrupts`, the attention words) are re-checked against
  the new locks (T70 hazard 7).
- **Docs in place.**
  - INVARIANTS: the lock-order section as the order in force for the object classes; K1 to K6, G1, C3b and X3 retired or
    rewritten. Every row this epic changed is checked.
  - SYSCALLS.md: the execution model.
  - TEST-TOOLS.md.
- **Scaling recorded, not gated.** Record the epic gate's `pair_scaling_*` numbers in `bench/scaling.tsv` from the CI log of the
  epic's pull request, in the closing commit.

**Acceptance, written first.**
- Suite `object_calls_take_no_global_lock`, using KSC1's counters, around:
  - `channel_call` with its reply, `channel_write` and `channel_read`;
  - `port_wait_many` that blocks and is woken, and `object_wait` on an event;
  - `event_signal` and `timer_set`;
  - a timer expiry and a device interrupt (the suite's interrupt test object);
  - a full-path return.

  None takes an object-domain class with one instance, and each holds at most two `OBJ` instances. Takes of the classes later
  epics remove (OD312) are not counted here.
- New rows in the T192 cost-growth harness: `call_with_objects_elsewhere` (a `channel_call` round trip costs the same with 16 and
  4096 live objects and 64 other processes).
- Every earlier test stays green.

**Review.** **Fable**, in this PR. **PR.** One PR into `epic/obj-split`. When the epic closes, the manager closes T70 and strikes
T252 in `work/T267.md`, as OSP0 says.
