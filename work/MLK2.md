---
id: MLK2
kind: slice
title: "mem-locks 2: user pages and user page-table frames from the per-hart frame caches"
area: kernel
horizon: long
complexity: M
change_risk: H
epic: mem-locks
blocked_by: [MLK1]
refs: [MLK0, OD315, FC1, T255, T271, OD224, OD226, KERNEL-V1-SPEC, docs/prompts/sync-scale.md]
---

**What.** OD315 (2).
- **Today.** User frames and user page-table frames go through `SectionLeaf` (`kernel/src/kmem.rs` about lines 289-292), then
  `KernelLeaf`, then `with_leaf`, which takes `PALLOC` once per frame.
- **Change.** Route them through the per-hart frame caches (`kcore::fcache`), as kernel frames are.
- **Rules kept:**
  - frames are zeroed as they leave the allocator (OD226);
  - the tight-frames mode (T255: below the low mark, caches flush and allocation goes to the leaf directly) applies to user frames
    too;
  - commit accounting is unchanged (LGS2's counter);
  - **Contiguous requests (census G5).** What the matrix showed, by reading the code:
    - `vmo_create_dma_in`'s 59 `PALLOC` takes per entry are **not** contiguous: `DmaBuild::step` takes one frame at a time
      (`kcore/src/aspace.rs:322`, `db.alloc()` in a memory session's `SectionLeaf` view). They come from the caches with the user pages
      by this ticket's change; no exception is needed.
    - `iodomain_create`'s 4.3 per entry: its second-stage root is one `alloc_contiguous(ROOT_FRAMES = 4)` (`ksys/src/iodomain.rs:164`,
      `DbFrames::alloc_root`). It stays on the leaf: a driver's DMA setup is administrative (owner answer 8); the row `PALLOC
      IODOMAIN_CREATE` is relabelled `exception 4`. Its order-0 frames come from the caches.
    - `iodomain_map`'s 0.63 per entry: the I/O page-table frames, order 0, `DbFrames::alloc` (`ksys/src/iodomain.rs:145`) through
      `Kenv::frame` and `kmem::frames()` (`kernel/src/arch/riscv64/iommu.rs:560`), whose database is over `KernelLeaf`
      (`kernel/src/kmem.rs:1073`): one `PALLOC` per frame. `iodomain_map` is steady state (owner answer 3), so this ticket routes the
      order-0 `FrameDb::alloc` of the `KernelLeaf` view through the per-hart cache too, not only `SectionLeaf`'s.
    - What stays on the leaf, each caller named: the IOMMU's queues and root at boot (`iommu.rs:246`, `:851`; OD328), a domain's root
      (`iodomain_create`, exception 4), a LARGE VMO's 2 MiB blocks (`kcore/src/aspace.rs:2719`; a batch under exception 1, SCHED-SMP-SPEC
      amendment 2026-12-08 (k): the block's allocation runs inside `census::refill_begin`/`refill_end`, so its take is in the refill column and
      `VMO_CREATE` keeps no `PALLOC` row), and a heap run above order 4 (none after MLK4).

**Allow-list (review M7).** Every `PALLOC` row labelled `to go: MLK2` (65) leaves in this PR, **except** `PALLOC IODOMAIN_CREATE`, relabelled
`exception 4` (a domain's contiguous root, owner answer 8), and `PALLOC idle`, `collector` (`exception 2`) and `DEBUG_STAT` (`exception 4`). **The background and administrative rows kept** (re-review major 3; the same rule in MLK1 to MLK4): the class's rows on `idle` and `collector` are
relabelled `exception 2` (background kernel threads: the idle loop's passes, trims and debug audit, the collector's sweep) and its `DEBUG_STAT` row
`exception 4` (`debug_stat` is administrative, OD330 (2); its statistics readers are not made atomic). Any of them the gate never shows is pruned by
ODL3, not here. `PALLOC boot` and `other_kernel_thread` keep `OD328`. The frames of a drain or a free go
to the hart's cache (the refill column). A `PALLOC` take the gate shows on any other path means this PR is not done.

**Acceptance, written first.**
- `kcore/tests/fcache_model.rs` extended with user frames mixed in, tight mode included.
- Suite `faults_take_palloc_only_per_batch`: 4,096 anonymous zero-fill faults on two harts take `PALLOC` at most 4,096 divided
  by the cache's refill batch, plus one per hart. It fails today, with one take per fault.
- Suite `io_maps_take_palloc_only_per_batch`: 1,000 `iodomain_map` and `iodomain_unmap` pairs of one page on two harts take `PALLOC`
  at most once per refill batch (skipped on a machine with no IOMMU). And 64 `vmo_create_dma_in` of 64 pages take `PALLOC` at most
  once per refill batch.
- The memory, swap, reclaim and pressure tests stay green.
- **The census is the check** for the class: the epic gate's census shows `PALLOC` outside the refill column only on `IODOMAIN_CREATE`, `boot` and
  `other_kernel_thread`, `idle`, `collector` and `DEBUG_STAT`.

**Review.** **Fable**, in this PR. **PR.** One PR into `epic/mem-locks`.
