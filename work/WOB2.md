---
id: WOB2
kind: slice
title: "wake-observers 2: the kernel waits through observers; the dirty log, the commit and the port rescan deleted; wakes after the lock is released"
area: ipc
horizon: long
complexity: H
change_risk: H
epic: wake-observers
blocked_by: [WOB1]
refs: [WOB0, OD277, W-SPEC, C3, C3b, PK1, X7, KW1, docs/prompts/sync-scale.md]
---

**What.** W-SPEC's amendment of 2026-12-04, items 2 and 5, built into the kernel.
- **Switch every wait.** `object_wait`, `port_wait_many`, `channel_call` and the kernel's own read waits register an observer
  (WOB1) under the lock, prepared before they register (PK1).
- **Switch every binding.** Port bindings are observers.
- **Delete** `Registry::dirty`, `bound_dirty`, `take_dirty`, `WaitTable::commit` and `commit_items`, `sync_ports` and
  `mark_all_rescan`, `release_all`, and `commit_if_dirty` and `commit_wake_held` in `kernel/src/user/wake.rs`.
- **Wake after the lock (K4).** The ids a section collects are woken after `OBJ` is released, then one `reschedule()`.
  - `channel_call`'s hand-off is kept: the server's wake is placed on this hart (L24), still made after the release.
  - Per-hart scans in `wake_inner` (`is_in_transit`, `push_marks`, `select_spread` in `kcore/src/sched_smp.rs`) do not run under
    `OBJ` any more. If a scan is O(harts) per woken thread, that is recorded in the PR as measured, not changed here.
- **Docs in place:** INVARIANTS C3b (rewritten), W1' (retired as W-SPEC item 5 says), PW, P1; SYSCALLS.md's execution model
  (commit) and `object_wait`, `port_wait_many` and `channel_call`.
- **The debug `wait-audit` feature** evaluates every observer's predicate after each section and panics if one is true and not
  woken.

**Acceptance, written first.** The suite tests each fail today.
- `closing_many_handles_wakes_no_bystander`: a process with 600 handles exits while 8 bystander threads wait on unrelated events.
  No bystander wakes; `debug_stat` spurious-wake count 0. Today the overflow wakes all.
- `a_reply_wakes_only_its_caller`: 16 threads call through one shared client end. Each reply wakes only its caller, and the work
  per reply does not grow with the queue.
- `closing_another_handle_wakes_nobody`: closing a duplicate of an object leaves a waiter through the other handle asleep.
- Rows in the T192 cost-growth harness: `wait_with_waiters_elsewhere` (an `object_wait` plus `event_signal` pair costs the same with
  16 and 1024 threads waiting on other objects), `close_with_waiters_elsewhere`, and `commit_with_bindings_elsewhere`.
- KSC1's counters: an `event_signal` that wakes one waiter takes `OBJ` once, and no thread is woken while `OBJ` is held (a
  debug-build assert in `thread::wake`).
- The existing wait, call, port, kill and futex suites stay green (CI).

**Review.** **Fable**, in this PR. **Smoke checkpoint** after it merges (`gh workflow run ci.yml --ref epic/wake-observers`).
**PR.** One PR into `epic/wake-observers`.
