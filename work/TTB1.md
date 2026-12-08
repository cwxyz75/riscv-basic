---
id: TTB1
kind: slice
title: "thread-tables 1: thread records found under an epoch; the home hart an atomic in the record; switch, reap, wake and user binding without Tt"
area: sched
horizon: long
complexity: H
change_risk: H
epic: thread-tables
blocked_by: [MLK0]
refs: [TTB0, OD326, LA6, OD315, OD276, CNT1, TR1, PK1, PK2, GP1, X3, SCHED-SMP-SPEC, docs/prompts/sync-scale.md]
---

**What.** OD315 (8).
- **The tables.** The kernel's thread table (`Tt` 0: `KThread`, a `BTreeMap` in `kernel/src/thread.rs` about line 133) and the
  scheduler's table (`Tt` 1: id to home, about line 316) become one table read under an epoch (OSP2).
  - The engineer chooses: a slot encoded in the thread id (CNT1 allows it, because ids are never reused and a slot's generation
    retires at its last value), or a sharded map with epoch reads. Record the choice in an OD entry, with what it means for the
    ABI's thread ids (they stay unique and never reused).
- **The home hart** is an atomic in the record. A migration updates it under the run-queue locks it already holds.
- **No `Tt` on these paths:**
  - `pick_next`, `reap_if_dead` and `reap_prev`;
  - `home_of` and `wake_inner`;
  - `read_record` and `state` on the switch path;
  - `user_binding` and `bind_user` on returns;
  - the staged copy's space lookup.
- **Insert at spawn, remove at reap** take a per-shard or per-hart lock in `Tt`'s place in the order. A reaped record is retired
  through the epoch.
- **TR1** (a thread switched away from is not run elsewhere until its context is saved) and **PK1 and PK2** hold.

**The user thread records too (OD326 (3), D3 of 2026-12-07).** `UserState::threads` (suspend counts, pending register writes,
interrupt flags, `parked`, the exception state) leaves `OBJ0` in this epic, into the per-thread record this item builds. The fix plan
rewrites this item with that design from LA6's inventory and LA7's census (OD326 (5)) before `thread-tables` starts; do not start it
from this text alone.

**Acceptance, written first.**
- `kcore/tests/sched2_kernel_walk.rs` and `sched2_smp_model.rs` run with the lock-free lookup; the audits are unchanged.
- A loom model: a lookup racing a reap never yields a reclaimed record. Negative control: reclaim without the epoch.
- Suite `switches_and_wakes_take_no_global_lock`: KSC1's counters around 2,000 futex ping-pong round trips between two threads on
  two harts show zero `Tt` takes. It fails today, with at least three takes per round trip.
- The thread, kill, suspend, migration and hart-offline suites stay green.

**Review.** **Fable**, in this PR. **Smoke checkpoint** after it merges (`gh workflow run ci.yml --ref epic/thread-tables`).
**PR.** One PR into `epic/thread-tables`.
