---
id: Q-TAILDRAIN
kind: decision
title: "Where the deferred device-domain, teardown and notice work runs, since the tail of an unrelated call may not (SCHED-SMP-SPEC amendment 2026-12-06 (e))"
area: sched
horizon: near
refs: [LA7, LA4, LA5, OD312, OD326, OD329, SCHED-SMP-SPEC, docs/records/notes/2026-12-08-lock-census.md]
---

**Question.** `iommu::drain` (the destructions a close began, a hart's evacuated moves, the charges of freed vectors), `calls::cow_sync`'s
`drain_dying` and `send_notices`, and the `settle_*` tails of the device-domain calls run on the tail of **whichever call or fault is current**
whenever work is pending. The census of the epic gate (run 47982348379) shows what that costs: 8,480 entries of the path `call_tail_drain` in
16.8 million call entries, and per entry `OBJ0` 0.95, `AIA` 0.93, `JOBS` 4.45, `VMOSTORE` 16.5, `FRAME` 1,714, `PALLOC` 227, `HEAP` 3.7 and
`IOMMU` 1,487 (12.6 million takes: the fence polls take the lock once per poll). No exception of amendment (e) covers it (exception 3 covers the
`IOMMU` lock for the unit's own work only; exception 2 names "the drain" among background threads but lets a creating call help only when short of
room; exception 4 is for administrative calls, and the caller here is any call), and no item removes it. Where should the work run?

**Options.**
- (a) **A background kernel thread** (exception 2) that the call which makes the work pending wakes; the closing call returns without waiting, and
  "a domain is destroyed" means "begun" until the thread finishes (the object's state shows it).
- (b) **Only the calls that make the work** (the device-domain calls and teardown, exception 4): the closer finishes its own destruction before it
  returns, as `iodomain_destroy` does for its own domain today, and no other call helps. A destruction no call finishes waits for the next device-domain call
  or a thread (a).
- (c) **Keep the tail but bound it**: only a call whose process holds a device domain runs it, and with `OBJ0`, `JOBS` and the stores gone it takes only `IOMMU` and `AIA`. Needs an
  amendment to (e), which an agent may not write.
- (d) Something else the owner prefers.

**Why it matters.** The fix plan's device and memory epics (OD326 (7)) cannot empty the allow-list's `call_tail_drain` rows until the work has a home: every
class it takes (`OBJ0`, `AIA`, `JOBS`, `VMOSTORE`, `FRAME`, `PALLOC`, `HEAP`, `TT`) has a row on that path. The same answer settles `cleanup_dead`'s tail
(`user/wake.rs`, charged to the current call: `bury`'s arms for domains, vectors and interrupts) and gives the `settle_*` tails of `iodomain_destroy` and
`iodomain_grant_vector` a path of their own in the census.

Found while writing the lock census record (LA7, engineer, 2026-12-08).
