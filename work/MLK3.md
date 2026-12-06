---
id: MLK3
kind: slice
title: "mem-locks 3: the VMO store off the hot paths: lookup by id under an epoch, atomic pins, lock-free queues to the background consumers, family tags from per-hart caches"
area: kernel
horizon: long
complexity: H
change_risk: H
epic: mem-locks
blocked_by: [MLK2]
refs: [MLK0, OD315, OD276, OD213, T305, T317, KERNEL-V1-SPEC, docs/prompts/sync-scale.md]
---

**What.** OD315 (4).
- **Today.** `mem.fam(id)` takes `VMOSTORE` in `lookup` and again in `unpin` (`kernel/src/vmofam.rs` about lines 322 and 336),
  for every `vmo_read`, `vmo_write`, `vmo_create` and map. `new_family` takes it twice (about lines 262 and 285). A section's end
  takes it to queue a family that is dying, owes a notice, a reclaim, a swap or a drain, or has a pager need (about line 776).
- **Change.**
  - The id-to-family map is read under an epoch (OSP2's module). A family is pinned by an atomic count; unpinning is atomic.
  - The queues are lock-free intrusive pushes (an atomic flag per family per queue, so a family is queued once), consumed by the
    threads that serve them.
  - Family tags come from a per-hart cache, refilled in batches.
  - `VMOSTORE` remains only for those consumers and for tag refills.
- **The pager-need slots** (one per thread, `kcore::pager::NeedSlots`) are per-thread state and need no store lock.

**Acceptance, written first.**
- A host model of the store under loom and shuttle: lookup racing the last unpin and the family's death never yields a freed
  family; a family queued from two harts is queued once and served. Negative controls: an unpin without the epoch; a queue push
  without the flag.
- Suite `vmo_calls_take_no_global_lock`: KSC1's counters around 1,000 each of `vmo_read`, `vmo_write`, `vmo_create` then close,
  and `process_map` then `process_unmap` on two harts show zero `VMOSTORE` takes, apart from tag refills (at most one per batch).
- The pager, swap, reclaim and copy-on-write suites stay green.

**Review.** **Fable**, in this PR. **Smoke checkpoint** after it merges (`gh workflow run ci.yml --ref epic/mem-locks`).
**PR.** One PR into `epic/mem-locks`.
