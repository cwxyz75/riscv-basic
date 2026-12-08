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
- A port carries a concurrency limit N, 0 by default meaning none. It is set by `port_create`'s argument (a flag and a field; no
  `port_set_limit` call) and is fixed for the port's life, so the hooks read it with no lock. The flag's name and value are the engineer's,
  recorded in an OD entry.
- The running count is the number of threads associated with the port that are not blocked.
- A thread becomes associated by taking packets from the port; it stays associated until its next wait on that port, or until it
  takes from another port with a limit.

**3. The scheduler hook.**
- The block path (park, sleep) of an associated thread decrements its port's count: an atomic in the port record, which is kept
  alive by **a counted reference the association holds** (not an epoch pin: an association lasts across switches, and an epoch section may never span
  a switch point, OD276).
- If the port has ready work, a waiter and room, the hook marks the port for a wake on this hart, drained after the switch with no lock held, which
  takes `PORTQ`.
- The wake of an associated thread from that block increments the count.
- Exit and kill give the unit back.
- No port lock is ever taken under `RQ` or `TT` (X3).

**The locking design (OD326 (5); review M8).** No new lock and no new class.
- **State.**
  - Under the port's `PORTQ` (one per port, as today): the ready items (FIFO, PQ1) and the waiters, kept as 64 priority buckets, each a LIFO list of
    intrusive nodes on the waiters' own stacks, with a 64-bit mask of non-empty buckets (the best waiter is the top of the highest bucket: O(1)). A
    waiter is filed under its effective priority (TTB2's `eff` mirror) when it starts to wait. **A change of a waiting thread's effective priority
    refiles it** (W-SPEC: "best effective priority" at the wake): the waiting thread's record holds `port_wait: AtomicU64` (the port's `ObjId`, 0 when
    not waiting); whoever changed the priority (TTB2's walk, a base change), after the walk and with no lock held, reads it, resolves the port under an
    epoch pin with its generation, takes its `PORTQ`, and moves the node to its new bucket if it is still linked (at the top: a refiled waiter counts as
    the most recent of its new priority). A waiter that left meanwhile unlinked itself under the same `PORTQ`, so the refile finds nothing.
  - Atomics in the port record, mirrored under `PORTQ` with every change of what they count: `limit: u32` (fixed at `port_create`), `running:
    AtomicU32`, `ready_hint: AtomicU32` (ready items), `waiters_hint: AtomicU32`, `wake_pending: AtomicBool`.
  - In the thread's record (TTB1): `assoc: AtomicU64` (the associated port's `ObjId`, 0 none), `assoc_port` (the record's address, valid while the
    association's reference is held) and `counted: AtomicBool` (whether this thread is in `running`). Only the thread itself changes its association.
- **Paths:**

| Path | `PORTQ` | Other locks | Atomics |
|---|---|---|---|
| `port_wait_many` taking packets from a port with a limit | 1 (dequeue, or file the waiter) | the bound objects' `OBJ` as today | if the association changes: the old port's `running -= 1` if counted and its reference released after the locks; the new port retained (its `OBJ`, before `PORTQ`) and `running += 1` |
| a waiting thread's priority change (after TTB2's walk, nothing held) | 1 | none | the record's `port_wait` read, the port resolved under a pin |
| a packet's arrival (`port_queue`, a bound signal) | 1: queue; if `running < limit` (or no limit) and a waiter, pop the best waiter | the source's `OBJ` as today | wake by id after the locks |
| the block hook (in the scheduler's block, `RQ` held, interrupts off) | **0** | `RQ` (already held) | `running -= 1`, `counted = false`; then if `running < limit && ready_hint > 0 && waiters_hint > 0 && !wake_pending.swap(true)`: write the port's `ObjId` into `PerHart::port_to_wake` (one slot per hart: one thread blocks per switch, so it never overflows) |
| the drain in `thread::switch_done` (after the switch, no lock held) | at most 1 | none | take the slot; resolve the `ObjId` under an epoch pin with its generation (a port destroyed meanwhile is skipped); under `PORTQ`: clear `wake_pending`, re-check room, work and a waiter, pop the best; wake by id after `PORTQ` |
| the wake hook (the scheduler's wake of an associated, uncounted thread, `RQ` held) | 0 | `RQ` (held) | `running += 1`, `counted = true` |
| exit and kill (`leave`) | 0 | the port's `OBJ` to release the reference, after every other lock | `running -= 1` if counted; `assoc = 0` |

- **Readers.** The hook and the drain read the hints with no lock; a stale hint is re-checked under `PORTQ` by the drain (a hint that says "no work"
  when there is some is covered by the arrival's own wake, which reads `running` after it queued).
- **Two-step pairs.** (i) A block racing an arrival: the arrival queues under `PORTQ` and then reads `running` (`Acquire`); the hook decrements
  `running` (`Release`) and then reads `ready_hint`: one of the two sees the other and wakes (the model below). (ii) A port destroyed while marked:
  the drain's generation check skips it. (iii) A thread that dissociates while counted: only the thread changes its association, so the hook and
  `leave` never race on one thread's `counted`.
- **Rows.** None: no class with one instance is taken by these paths.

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
  A refile racing the waiter's own leave (loom): the node is never touched after its owner unlinked it. Negative control: a refile that does not
  re-check the node is linked under `PORTQ`.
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
