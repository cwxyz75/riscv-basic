---
id: KSC4
kind: slice
title: "kernel-scans 4: indexed scans: pager ends on notify, job exception channels on close, per-table growth, a channel's queued bytes"
area: kernel
horizon: long
complexity: M
change_risk: M
epic: kernel-scans
blocked_by: [KSC3]
refs: [KSC0, OD275, SW1, KW1, MM10, docs/prompts/sync-scale.md]
---

**What.** Each item below is O(something unrelated) under `OBJ` today. Recheck each against the code before changing it.

1. **Pager ends on every notify.** `ksys/src/pager.rs` (about line 499) scans all pager ends on every `notify`. Index the
   pagers by the objects whose touch concerns them, or keep a "pagers with work" list.
2. **Job exception channels on every close.** `ksys/src/exception.rs` (about line 947) scans every job's exception channel when
   a handle closes. Keep a reverse index from object to the exception records that name it.
3. **The global handle-table growth counter.** `settle_handle_table` (`kernel/src/user/lifecycle.rs`, about line 823) compares a
   global counter, so any table's growth anywhere costs concurrent calls an extra `OBJ` section. Make the generation per table.
4. *(Moved to KSC6, OD297: the sweep is taken off callers' paths altogether, not given hysteresis.)*
5. **A channel's WRITABLE recomputation.** `queued_bytes()` (`kcore/src/ipc.rs` about line 51) sums the queue on every signal
   evaluation. Keep the sum with the queue.

**Acceptance, written first.**
- Unit tests per index: the index equals the scan after random operations. These are the oracles; keep the scan as a test
  function.
- New rows in the T192 cost-growth harness: `notify_with_pagers` (a `channel_write` costs the same with 1 and 64 pagers
  attached), `close_with_exception_channels` (a close costs the same with 1 and 256 jobs holding exception channels). Each fails today.

**Review.** Default. **PR.** One PR into `epic/kernel-scans`.
