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
  - The queues are lock-free intrusive pushes (an atomic flag per family per queue, so a family is queued once). **Their consumers, named**
    (review M8): until OMM4 the dying queue and the notice queue are consumed by `calls::cow_sync`'s `drain_dying` and `send_notices` on the call
    tails (path `call_tail_drain`), and from OMM4 by ODV1's memory worker (path `memory_worker`; the drain is also popped by its helpers, ODV1 1.4); the
    reclaim and swap queues by the passes: the idle loop's (path `idle`) and those a refused call runs (`retry_after_reclaim`, `swap_make_room`).
    And one more consumer of the dying queue: **a teardown's own `drain_dying()`** (`kernel/src/user/lifecycle.rs:493`), which this PR wraps in
    `census::enter_off(CALL_TAIL_DRAIN)` as `cow_sync` wraps its own, so its takes are on `call_tail_drain` (not on the teardown's path); OMM4 replaces
    the call with a queue of `DRAIN_WORK`.
  - Family tags come from a per-hart cache, refilled in batches.
  - `VMOSTORE` remains only for those consumers and for tag refills.
- **The pager-need slots** (one per thread, `kcore::pager::NeedSlots`) are per-thread state and need no store lock.

**The passes a refused call runs get a census path of their own, `reclaim_pass`** (new `census::path`; amendment (j): shared work, a reclaim of
other callers' memory, moved off the call's path): `retry_after_reclaim`'s pass and `swap_make_room` run inside `census::enter_off(RECLAIM_PASS)`,
the old tag put back after. The rows of every class those passes take move with them (from `VMO_COMMIT`, `VMO_CREATE`, `VMO_CREATE_CHILD`,
`VMO_SET_SIZE`, `VMO_READ`, `VMO_WRITE` and any call the gate shows): `OBJ0 reclaim_pass` (to go: OMM4), `VMOSTORE reclaim_pass` (exception 2: a
call short of room helping the background reclaim).

**Allow-list (review M7).** Every `VMOSTORE` row labelled `to go: MLK3` (64) leaves in this PR, **except** the consumers' paths:
`VMOSTORE call_tail_drain` relabelled `to go: OMM4` (the drain and notices move to the memory worker there, and the row becomes `memory_worker`,
exception 2), `VMOSTORE idle` relabelled `exception 2` (the idle loop's background passes), `VMOSTORE collector` (`exception 2`) and `VMOSTORE DEBUG_STAT`
(`exception 4`), and `VMOSTORE reclaim_pass` added (exception 2, above). **The background and administrative rows kept** (re-review major 3; the same rule in MLK1 to MLK4): the class's rows on `idle` and `collector` are
relabelled `exception 2` (background kernel threads: the idle loop's passes, trims and debug audit, the collector's sweep) and its `DEBUG_STAT` row
`exception 4` (`debug_stat` is administrative, OD330 (2); its statistics readers are not made atomic). Any of them the gate never shows is pruned by
ODL3, not here.
`VMOSTORE boot` and `other_kernel_thread` keep `OD328`; tag refills are in the refill column. A `VMOSTORE` take the gate shows on any other path is a
consumer on the wrong path: the PR moves it to one of these paths (with `census::enter_off`), it does not keep a row on a call.

**Acceptance, written first.**
- A host model of the store under loom and shuttle: lookup racing the last unpin and the family's death never yields a freed
  family; a family queued from two harts is queued once and served. Negative controls: an unpin without the epoch; a queue push
  without the flag.
- Suite `vmo_calls_take_no_global_lock`: KSC1's counters around 1,000 each of `vmo_read`, `vmo_write`, `vmo_create` then close,
  and `process_map` then `process_unmap` on two harts show zero `VMOSTORE` takes, apart from tag refills (at most one per batch).
- The pager, swap, reclaim and copy-on-write suites stay green.
- **The census is the check** for the class: the epic gate's census shows `VMOSTORE` outside the refill column only on `call_tail_drain`, `idle`,
  `collector`, `DEBUG_STAT`, `reclaim_pass`, `boot` and `other_kernel_thread`.
- Kernel test `census_reclaim_pass_has_its_own_path` (beside `census_reap_has_its_own_path`): a refused commit's pass on `path_200` lands its takes on
  `reclaim_pass`, none on `path_200`.

**Review.** **Fable**, in this PR. **Smoke checkpoint** after it merges (`gh workflow run ci.yml --ref epic/mem-locks`).
**PR.** One PR into `epic/mem-locks`.
