---
id: IPF2
kind: slice
title: "ipc-fast 2: a port's waiters by best priority then most recent; the NT-style concurrency limit and its scheduler hook"
area: ipc
horizon: long
complexity: H
change_risk: H
epic: ipc-fast
blocked_by: [IPF1]
refs: [IPF0, OD278, W-SPEC, SCHED-SMP-SPEC, T268, PQ1, PK1, X3, X7, docs/prompts/sync-scale.md]
---

**What.** W-SPEC amendment of 2026-12-04 item 4, and SCHED-SMP-SPEC amendment (c).

**1. Order.** A port's waiters are woken by best effective priority, then most recent first. The ready items stay first-come
(PQ1). Without a limit, a port that becomes ready wakes min(ready items, waiters) waiters at once; the baton goes.

**2. The limit.**
- A port carries a concurrency limit N, 0 by default meaning none. It is set at `port_create` (a flag and a field: the engineer
  chooses `port_create`'s argument or a `port_set_limit` call, and records it in an OD entry).
- The running count is the number of threads associated with the port that are not blocked.
- A thread becomes associated by taking packets from the port; it stays associated until its next wait on that port, or until it
  takes from another port with a limit.

**3. The scheduler hook.**
- The block path (park, sleep) of an associated thread decrements its port's count: an atomic in the port record, which is kept
  alive by an epoch pin or a reference the association holds.
- If the port has ready work, a waiter and room, the hook marks the port in a per-hart "ports to wake" list, drained after the
  switch with no lock held, which takes `PORTQ`.
- The wake of an associated thread from that block increments the count.
- Exit and kill give the unit back.
- No port lock is ever taken under `RQ` or `TT` (X3).

**4. T268's note.** The text "any future scheduler keeps the port hook (SCHED-SMP-SPEC amendment of 2026-12-04 (c), OD278)" is
already in `work/T268.md` from the planning PR. If the hook's interface differs from the spec's description, update that note in
this PR.

**5. ABI.** ABI bump; SYSCALLS.md for `port_create` and `port_wait_many` (the order, the limit); `abi_conformance.rs`;
`syscall-tests.tsv`; `rt::sys`.

**Acceptance, written first.**
- `kcore/tests/port_waiters_model.rs`: waiter selection against a reference (priority, then LIFO); running counts under random
  block, wake, exit and kill; the count never negative, and equal to the reference's after each step.
- `kcore/tests/port_hook_concurrency.rs` (loom and shuttle): a block racing a packet arrival never leaves ready work with room, a
  waiter and nobody woken. Negative controls: the decrement after the room check; the wake made under `RQ`.
- Suite `a_port_wakes_the_most_recent_waiter`: four waiters of one priority queue one after another; one packet wakes the last to
  arrive. A higher-priority waiter that arrived first beats them.
- Suite `a_port_limit_keeps_n_running`, at 2 and 4 harts, with limit 2, 6 workers and 20 packets queued:
  - at most 2 workers run at a time;
  - one worker blocking on an event lets a third run;
  - when it wakes the count is 3 until one goes back to wait.
- Suite `a_port_with_no_limit_wakes_one_per_item`.
- INVARIANTS PQ1, PW (rewritten), X3.

**Review.** **Fable** (scheduler hook, wake path), in this PR. **Smoke checkpoint** after it merges
(`gh workflow run ci.yml --ref epic/ipc-fast`). **PR.** One PR into `epic/ipc-fast`.
