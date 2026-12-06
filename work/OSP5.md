---
id: OSP5
kind: slice
title: "obj-split 5: no OBJ0 for objects: slots from per-hart caches, atomic koids, the process table by epoch, pagers, interrupt objects and exception channels under their own locks"
area: sched
horizon: long
complexity: H
change_risk: H
epic: obj-split
blocked_by: [OSP4]
refs: [OSP0, OD276, OD312, OD316, CNT1, SW1, KSC4, SCHED-SMP-SPEC, docs/prompts/sync-scale.md]
---

**What.** OD316 and SCHED-SMP-SPEC amendment of 2026-12-06 (e): everything OD276 had left under a residual `OBJ0` gets an owner.

1. **Object slots.**
   - The registry's slot table is chunked; its chunks never move.
   - Each hart keeps a cache of free slots; a create takes a slot from it, and a destroy returns the slot through the epoch (OSP2)
     to the freeing hart's cache.
   - A cache refills or drains in batches from a shared free list. Growing the table by a chunk takes the growth lock once per
     chunk. State each batch size.
   - Slot generations are per slot, retired at the last generation (CNT1).
2. **Koids.** An atomic counter, keeping CNT1's admission (refuse when the koids left would not cover what the call promises).
3. **The process table.** Read under an epoch and written under per-shard locks. The engineer chooses the sharding (at least four
   shards per hart) and records it in an OD entry. Lookups by process id (owners in walks, `pid_of`) take no lock.
4. **Pagers, interrupt objects, job exception channels.** Their state is under their own object's lock. KSC4's indices (pager
   ends by object, exception records by object) live in the object they are about, under its lock.
5. **Object creation and destruction** (`channel_create`, `port_create`, `event_create`, `timer_create`, `vmo_create`'s object
   part, the last close) take no `OBJ0`. Ledger charges still take `JOBS` until `ledger-scale`; that is expected here.

**Acceptance, written first.**
- A model of the slot caches against a reference allocator under loom and shuttle: no slot handed out twice, none lost, a
  retired slot never reused while a pinned reader can reach it. Negative controls: reuse without the epoch; a drain that races a
  refill without the shared list's lock.
- The process-table model under loom: a lookup concurrent with exit never returns a reclaimed record.
- Suite `object_create_and_close_take_no_global_lock`: KSC1's counters around 1,000 creates and closes of each kind on two harts
  show no `OBJ0` take and at most one slot-table growth take per chunk. It fails today.
- The existing creation, quota and collector tests stay green.

**Review.** **Fable**, in this PR. **PR.** One PR into `epic/obj-split`.
