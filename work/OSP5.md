---
id: OSP5
kind: slice
title: "obj-split 5: OBJ0 only for what has no owner; the &'static mut accessors gone; the structural acceptance; scaling recorded; docs"
area: sched
horizon: long
complexity: H
change_risk: H
epic: obj-split
blocked_by: [OSP4]
refs: [OSP0, OD275, OD276, T70, T267, KERNEL-V1-SPEC, SCHED-SMP-SPEC, K1, K5, K6, G1, docs/prompts/sync-scale.md]
---

**What.**
- **What stays under `OBJ0`.** Object create and destroy, the slot map, the sweep, process-table writes, the pagers' table,
  interrupt objects and job exception channels: what SCHED-SMP-SPEC (b) leaves under `OBJ0`.
  - Processes are looked up by id under an epoch.
  - Pager and interrupt calls take `OBJ0` only for their own tables; their objects' state is under the object's lock.
- **The accessors go.** `user::state()`, `with_state` and `any_state` hand out `&'static mut UserState` today. They go: shared
  state is reachable only through a lock guard or an epoch pin (KERNEL-V1-SPEC 6's condition).
- **K6's quiet-path probes** (`n_suspended`, `n_interrupts`, attention since KSC2) are re-checked against the new locks; T70
  hazard 7.
- **The structural acceptance (OD275)** is written as suite tests that read KSC1's counters:
  - `hot_calls_take_no_global_lock`: `channel_call` with its reply, `channel_write` and `channel_read`, `port_wait_many` that
    blocks and is woken, `object_wait` on an event, `event_signal`, `timer_set`, a private and a shared futex wait and wake. Each
    takes no `OBJ0` and holds at most two `OBJ` instances.
  - New T192 cost-growth rows: `call_with_objects_elsewhere` (a `channel_call` round trip costs the same with 16 and 4096 live
    objects and 64 other processes) and `wait_with_harts_busy` (unchanged at 1 and 4 harts within the harness's rule).
- **Scaling recorded, not gated.** `pair_scaling_*` keeps printing. Record the epic gate's numbers in `bench/scaling.tsv` from
  the CI log of the epic's pull request, as a closing commit. Floors stay as they are; no new gate.
- **Docs in place.**
  - INVARIANTS: the lock-order section rewritten as the order in force (the "planned" table folds in for these classes); K1 to
    K6 and G1 retired or rewritten; C3b; X3. Every row this epic changed is checked.
  - SYSCALLS.md: execution model.
  - TEST-TOOLS.md: the counters.

**Acceptance, written first.** The two suite tests above fail today (`OBJ0` is taken by every call). Every earlier test stays green.

**Review.** **Fable**, in this PR. **PR.** One PR into `epic/obj-split`.
