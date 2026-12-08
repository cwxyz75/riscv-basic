---
id: IPF4
kind: slice
title: "ipc-fast 4: the system-wide structural test of the no-global-lock rule (OD312); the lock order in force; scaling recorded"
area: testing
horizon: long
complexity: M
change_risk: L
epic: ipc-fast
blocked_by: [IPF3]
refs: [IPF0, OD326, LA2, OD312, OD275, KSC1, SCHED-SMP-SPEC, docs/prompts/sync-scale.md]
---

**What.** The closing check of the program: OD312's rule, tested over the whole system at once.
- **Suite `no_hot_path_takes_a_global_lock`.** A matrix over the hot operations runs each N times on two harts and reads KSC1's
  per-class counters.
  - The operations: `channel_write` and `channel_read` small and large, `channel_call`, the reply-and-wait call, `port_wait_many`
    woken, `object_wait`, `event_signal`, private and shared futex wait and wake, `futex_lock_pi` and `futex_unlock_pi`,
    `vmo_read`, `vmo_write`, `vmo_create` and close, `process_map` and `process_unmap`, anonymous, copy-on-write and
    pager-present faults, `thread_spawn` and exit, `handle_duplicate` and close, object creation of each kind, `timer_set` and
    expiry, a device interrupt, a switch and a wake.
  - For each operation it asserts:
    - zero takes of every class with one instance, except those that OD312's rules (1) to (4) allow;
    - for the refill classes, at most N divided by the stated batch, plus one per hart.

  The table of allowed classes and batches is in the test, with a comment naming the OD for each entry. The harness prints the
  table, so a regression names its operation and class.
- **INVARIANTS.** The lock-order section is rewritten as the order in force: the old "planned" table folds in, and retired classes
  go.
- **Scaling recorded, not gated.** `pair_scaling_*` printed and recorded in `bench/scaling.tsv` from the epic gate's log.

**2026-12-07 (OD326 (7)).** LA2's census and allow-list check every path of every smoke boot, which covers this matrix's purpose.
The fix plan folds this item into the last epic of the `OBJ0` program (the allow-list emptied of `OBJ0` and fatal) and rewrites
or closes it then; the INVARIANTS rewrite and the scaling record stay with whichever item it lands in.

**Acceptance.** The test is the acceptance, written as soon as `ipc-fast` starts, and watched to fail on what is left until IPF3
lands. Mutation check: putting `PALLOC` back on a fault, or a global lock in `channel_call`, fails it.

**Review.** Default. **PR.** One PR into `epic/ipc-fast`.
