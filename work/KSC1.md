---
id: KSC1
kind: slice
title: "kernel-scans 1: per-class lock-take counters, and the per-syscall total time beside OBJ's wait (T252's M1)"
area: testing
horizon: long
complexity: M
change_risk: L
epic: kernel-scans
blocked_by: [T335, Q-SWEEP]
refs: [KSC0, OD275, T267, T70, klock, docs/prompts/sync-scale.md]
---

**What.** The instrument every later acceptance check in this program reads (OD275: acceptance is structural).
- `klock`'s acquire hook counts, per hart and per lock class: takes, contended takes, and cycles waited. The counts are plain
  per-hart words, with no atomics beyond what `klock` already uses.
- They are read through `debug_stat`, as new numbered topics recorded in SYSCALLS.md's `debug_stat` table.
- A suite helper `LockTakes::snapshot()`/`delta()` brackets a call.
- The latency trace (`kernel/src/latency.rs`) gains the per-syscall total time beside `WAIT_TOTAL` and `HOLD_TOTAL`, so "share
  of syscall time in a lock" can be computed. That is T252's M1. Strike T252's "Proper fix" M1 in `work/T267.md` with a dated
  note in this PR.
- Counting is in every build: it is a few adds per take, and the counters are what the suite reads.

**Acceptance, written first.**
- `klock` host test: a sequence of takes, including contended ones under the test machine, gives exact counts per class.
- Mutation check: a hook that does not count fails it.
- Suite `lock_takes_are_counted_per_class`: on one hart, `handle_duplicate` then `handle_close` takes `OBJ` exactly the number of
  sections the code has (read the code and write the number in the test with a comment), and no `AS`.

**Review.** Default. **PR.** One PR into `epic/kernel-scans`.
