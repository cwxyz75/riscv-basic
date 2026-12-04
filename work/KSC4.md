---
id: KSC4
kind: slice
title: "kernel-scans 4: indexed scans: pager ends on notify, job exception channels on close, per-table growth, sweep hysteresis, a channel's queued bytes"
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
4. **Sweep hysteresis.** Near the object cap, `sweep_before_create` (`kernel/src/user/trap.rs`, about lines 1898-1935) finishes a
   full sweep on every creating call (threshold `max(live*2, SWEEP_MIN)` capped at `cap-4`, `kcore/src/object.rs` about line
   1257).
   - Start a sweep when live objects pass a fraction of the room left since the last sweep's survivors, so a sweep frees a
     constant fraction (amortised O(1) per create).
   - Run it only in slices (the existing `sweep_begin` and `sweep_step`). A creating call advances it by one bounded slice, and
     answers QUOTA or NO_MEMORY only when the sweep has finished and found nothing.
   - Record the rule in an OD entry.
5. **A channel's WRITABLE recomputation.** `queued_bytes()` (`kcore/src/ipc.rs` about line 51) sums the queue on every signal
   evaluation. Keep the sum with the queue.

**Acceptance, written first.**
- Unit tests per index: the index equals the scan after random operations. These are the oracles; keep the scan as a test
  function.
- `kcore/tests/sweep_slices.rs`: the hysteresis rule creates N objects with a bounded number of slices per create, and never frees
  a reachable object (SW1's controls stay).
- New rows in the T192 cost-growth harness: `notify_with_pagers` (a `channel_write` costs the same with 1 and 64 pagers
  attached), `close_with_exception_channels` (a close costs the same with 1 and 256 jobs holding exception channels), and
  `create_near_the_cap` (the instructions per create stay flat over 1000 creates near the cap). Each fails today.

**Review.** Default. **PR.** One PR into `epic/kernel-scans`.
