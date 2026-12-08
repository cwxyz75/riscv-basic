---
id: MLK1
kind: slice
title: "mem-locks 1: frame records by compare-and-swap; FRAME on no hot path; audits by pausing harts; the memory session takes only what it uses"
area: kernel
horizon: long
complexity: H
change_risk: H
epic: mem-locks
blocked_by: [LGS0]
refs: [MLK0, OD315, FC1, M1, M3, T271, KERNEL-V1-SPEC, docs/prompts/sync-scale.md]
---

**What.** OD315 (1) and (3).

**1. Frame records.**
- `FrameDb::alloc` and the last `dec` (`kcore/src/frame.rs` about lines 568 and 599, opened by `kmem.rs`'s frame operation about
  lines 311-318) update a frame's record by compare-and-swap, as FC1's cache refill already does: free to 1, and 1 to free.
- Pin and unpin are atomic too.
- The debug IOMMU mark: a bit of the frame record's atomic word, set and cleared by compare-and-swap like the rest of the record (it is written by
  the IOMMU's map and unmap paths, which do not hold `FRAME`, so "under the IOMMU's own lock" would not cover every reader).
- `FRAME` stays only for the frame ledger's audit and the leak oracle. Both get a consistent view **by pausing the other harts**
  (`kernel/src/pause.rs`, a debug and test path), then taking `FRAME` once; FC1's brackets are not used (they cover a cache's refill, not a
  whole-ledger read).

**2. The memory session.**
- `Session::mm` and `jobs_mm` (`kernel/src/vmofam.rs` about lines 891-903) and `take_tail` (about line 519) stop taking `FRAME`:
  a translation, a user copy and a fault take the address space's lock and, for a fault, the family's, and nothing global.
- `publish`'s section-end take of `FRAME` (about line 719) goes; totals are per-hart counters summed on read.
- `kcore/src/usercopy.rs`'s `resolve` then holds nothing global (it calls `mem.mm()` at about line 26).

**Allow-list (review M7).** Every `FRAME` row labelled `to go: MLK1` (71) leaves in this PR, **except** `FRAME DEBUG_STAT`, relabelled `exception 4`
(the audit and the leak oracle are `debug_stat` selectors; `debug_stat` is administrative, OD330 (2)). `FRAME boot` and `FRAME other_kernel_thread`
keep `OD328`. A `FRAME` take the gate shows on any other path means this PR is not done. The Sites row's count falls by the sites removed (the PR
states it).

**Acceptance, written first.**
- `kcore/tests/frame_model.rs` extended under loom and shuttle: concurrent allocate, last-dec, pin and unpin on one frame from two
  harts. M1 and M3 hold, and no frame is freed twice or leaked. Negative control: a plain store in place of the CAS.
- Suite `user_copies_take_no_global_lock`: KSC1's counters around 1,000 `channel_write` and `channel_read` pairs, 1,000 quiet
  `futex_wait` timeouts and 1,000 `vmo_read` calls of present pages show zero `FRAME` takes. Today there is one take per copy.
- The leak oracle and the ledger audit (`kernel/src/ledger.rs`) still pass in the suite's end-of-run checks.
- **The census is the check** for the class (the suite test is the fast signal): the epic gate's census shows `FRAME` only on `DEBUG_STAT`, `boot`
  and `other_kernel_thread`.

**Review.** **Fable**, in this PR. **PR.** One PR into `epic/mem-locks`.
