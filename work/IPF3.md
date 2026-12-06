---
id: IPF3
kind: slice
title: "ipc-fast 3: shared futex wait and wake with no global lock"
area: sched
horizon: long
complexity: H
change_risk: H
epic: ipc-fast
blocked_by: [IPF2]
refs: [IPF0, OD278, OD270, F1, F2, F3, K6, docs/prompts/sync-scale.md]
---

**What.**
- **Today.** A `futex_wait` or `futex_wake` with the SHARED flag always takes the full path (K6: "a call with the SHARED flag
  always takes the full path"). It resolves the (VMO, offset) key under `OBJ` and the address-space lock, and requires a writable
  mapping for a wake (OD151, F3).
- **Change.** Resolve the key under the caller's `AS` lock and the family's lock alone. The mapping's VMO, `futex_stable` and the
  writable check are all address-space and family state. Then wait or wake under the bucket.
- **What still takes the global lock.** The quiet path takes no `OBJ` and no lock of one instance (after `obj-split` there is no `OBJ0`). The full path is kept only where the
  private path keeps it: a pending switch, an interrupt flag, a suspended thread.
- **Why it matters.** `rt::ring` doorbells (SIO1) and process-shared pthread objects (OF5) then cost what a private futex costs.

**Acceptance, written first.**
- Suite `shared_futex_takes_no_global_lock`: KSC1's counters around a shared `futex_wake` with a waiter and a shared `futex_wait`
  that blocks show no `OBJ` and no lock of one instance. Today the full path takes the old global `OBJ`.
- The existing shared futex tests (`shared_futex_wakes_across_processes`, `a_private_or_cow_mapping_refuses_the_shared_flag`,
  `a_cloned_shared_region_shares_its_futex`, `requeue_moves_waiters`) and the Open POSIX pshared group stay green (CI).
- INVARIANTS K6 (the quiet gate), F3.

**Review.** **Fable**, in this PR. **PR.** One PR into `epic/ipc-fast`.
