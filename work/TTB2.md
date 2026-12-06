---
id: TTB2
kind: slice
title: "thread-tables 2: priority donation with per-thread locks and a hand-over-hand chain walk (Linux rt_mutex); PI deleted"
area: sched
horizon: long
complexity: H
change_risk: H
epic: thread-tables
blocked_by: [TTB1]
refs: [TTB0, OD314, OD88, OD284, OD156, DN1, DN2, DN3, PF1, PF2, DC1, SCHED-SMP-SPEC, docs/prompts/sync-scale.md]
---

**What.** OD314.
- **Per-thread locks.** Each thread's donation node (`kcore::donate`) has its own lock.
- **Making or ending an edge** (`pi_donate` when a server reads a call request, `pi_revoke` at a call's end, `lend_to_reader`, a
  PI futex's enqueue and give-up, the walks' fence of OD284) takes the donor's and the receiver's locks, ascending thread id.
- **When no priority changes,** that is all. This is the common `channel_call` case: the server is at or above the caller.
- **When a priority changes,** the change is propagated along the receiver's out-edges hand over hand, one node's lock at a time,
  at most 8 (OD88).
  - Each step revalidates that the edge still exists, and restarts from the last valid node when it does not, as Linux's
    `rt_mutex_adjust_prio_chain` does.
  - A cycle (the walk reaching the donor) is refused and counted as today.
  - The scheduler is told each changed thread after that node's lock is released.
- **Per-thread work.** PI futex owner records (`kcore::pifutex`), `set_priority`, and the thread's reserve, register and gone work
  per thread. `pi_reserve_thread` and `pi_register` stop taking a global lock.
- **Delete `PI`.**
- **Invariants.** DN1 to DN3 and PF1 to PF2 hold at every quiescent point; between the steps of a walk, a thread's effective
  priority may lag by one walk. Write that into INVARIANTS with its check, and update DC1's sections.

**Acceptance, written first.**
- `kcore/tests/donate_model.rs`: random edges, base changes and removals, applied with walks interleaved step by step. Today's
  graph is the reference. At every quiescent point effective priorities equal the reference's; cycles and chains over 8 are
  refused exactly when the reference refuses.
- `kcore/tests/donate_concurrency.rs` (loom and shuttle): a chain walk racing an edge removal and a base change on another node
  ends with the reference's priorities. Negative controls: a walk that does not revalidate; locks taken in descending order.
- `pifutex_model` and `pifutex_concurrency` stay green on the new graph.
- Suite `a_call_takes_no_global_lock`: KSC1's counters around 1,000 `channel_call` round trips, with a server at a lower base
  priority (so a donation changes something), show zero takes of a donation class with one instance.
- `a_call_lends_its_priority_to_the_server` and the PI futex suites stay green.

**Review.** **Fable**, in this PR. **PR.** One PR into `epic/thread-tables`.
