---
id: Q-SLOTLIST
kind: decision
title: "SCHED-SMP-SPEC 3.3's lock order does not list SLOTLIST, the object slot pool's shared-list lock (OSP5)"
area: sched
horizon: long
refs: [OSP5, OD323, SL1, SCHED-SMP-SPEC]
---

**Finding.** OSP5 added the lock class `SlotList` (24, `klock::Class::SlotList`): the shared free list of the object slot pool,
taken once per batch by a per-hart cache's refill or drain, a leaf (nothing taken and nothing allocated under it; INVARIANTS SL1,
OD323 (1)). SCHED-SMP-SPEC section 3.3's order, as amended on 2026-12-06 (e), does not name it. It is what the amendment's
exception 1 allows (a refill or drain of a per-hart cache from a shared pool, one take per batch), so the code and the reference
docs are consistent, but the spec's table is incomplete.

**Question for the owner.** Approve a dated amendment to SCHED-SMP-SPEC 3.3 adding `SLOTLIST` as a leaf after `UART` (agents may not
edit specs without permission), or say how else it should be recorded.

Found while building OSP5 (engineer, 2026-12-07).
