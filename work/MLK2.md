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
  - contiguous and higher-order requests still go to the leaf.

**Acceptance, written first.**
- `kcore/tests/fcache_model.rs` extended with user frames mixed in, tight mode included.
- Suite `faults_take_palloc_only_per_batch`: 4,096 anonymous zero-fill faults on two harts take `PALLOC` at most 4,096 divided
  by the cache's refill batch, plus one per hart. It fails today, with one take per fault.
- The memory, swap, reclaim and pressure tests stay green.

**Review.** **Fable**, in this PR. **PR.** One PR into `epic/mem-locks`.
