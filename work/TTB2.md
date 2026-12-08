---
id: TTB2
kind: slice
title: "thread-tables 2: priority donation with a node and a lock per thread in the thread record; edges by two locks in ascending id, chains walked one lock at a time (Linux rt_mutex); the single PI lock deleted"
area: sched
horizon: long
complexity: H
change_risk: H
epic: thread-tables
blocked_by: [TTB3]
refs: [TTB0, TTB1, OD314, OD88, OD284, OD156, DN1, DN2, DN3, PF1, PF2, DC1, LA6, LA7, SCHED-SMP-SPEC, docs/records/notes/2026-12-08-lock-census.md, docs/prompts/sync-scale.md]
---

**What.** OD314; SCHED-SMP-SPEC amendment 2026-12-06 (e): "`PI` becomes one lock per thread. Two at once, ascending thread id, to make or end an
edge. A chain walk holds one at a time."

**Today.** One `PI` lock (`kernel/src/thread.rs`: `PI.lock()` in `pi_op` 1989, `pi_op_changes` 1998, `pi_call_begin` 2032, `pi_reserve_thread` 2075,
`pi_register` 2080, `set_priority_held` 2127, `effective_priority_of` 2142) over the whole `kcore::donate` graph. Census: 2.09 per `channel_call`,
1.0 per `futex_unlock_pi`, 2.0 per spawn and exit, and the fence waits (2 per wait) charged to copying calls.

**`PI` on `thread_yield` (98 takes, census 2.3 "open"), pinned by reading.** A `thread_yield` takes the full path when its return is not quiet
(`lock_free_syscall`, arch `trap.rs:535`: `user_return_is_quiet_uncounted` is false once the process's attention word moved, which a kill does). The
full path's `trap_body` ends with `activate_current` (arch `trap.rs:850`), whose slow way runs `park_while_stopped` (`lifecycle.rs:950`); a killed
process makes it call `exit_process` (line 968), and `leave` -> `leave_record` -> `pi_thread_gone` (`lifecycle.rs:803`, `waits.rs:603`) takes `PI`
twice: `pi_op(|d, _| d.pi_donor(tid))` (606, which finds no donor) and `pi_gone` (609). The census path is still the call's (`THREAD_YIELD`; the
slow way inside `trap_body` is not under `return_tail`'s tag). So the 98 takes are 49 yielding threads that a kill ended at the return of their
yield: a lifecycle event, not a cost of the yield. It goes with the class.

**The design.**
1. **The node.** Each `ThreadRec` (TTB1) holds its donation node, `DonateNode`, behind its own lock: class **`PI`, one instance per thread** (the
   instance is the thread id), at `PI`'s place in the order (13: after `VMO`, `VMOSTORE` and the job ledger, before `Tt` and `RQ`; after
   TTB3's `THREAD`, so `THREAD` -> `PI` is legal and the reverse is not, and no path needs the reverse). `Class::allows_two` gains `Pi`
   (at most two, ascending thread id). Not taken in IRQ context. Under it nothing is taken (the scheduler, `RQ`, is told after the lock is let go: see 4) and
   nothing is allocated.
   - Fields: `base`, `eff` (also mirrored in an `AtomicU8` for lock-free readers such as `effective_priority_of` and `object_get_info`), `out:
     Option<(Tid, Kind)>` (a thread lends to at most one thread: the server of its call, the owner of the PI futex it waits for, or the walker it
     waits on, OD284), `out_prio` (the priority it last contributed to `out`'s node: **owned by the receiver's lock**), and the receiver's donor
     summary: a count per priority, `donors: [u32; 64]`, and a 64-bit mask of the non-empty counts, so `eff = max(base, highest set bit)` is O(1) and
     no donor list is walked. 264 bytes, paid in `kcore::job::THREAD_RECORD_BYTES`.
   - The node is made with the record (TTB1 insert), so `pi_reserve_thread` and `pi_register` allocate nothing and are deleted (the graph's
     `reserve_thread` room goes); `pi_gone` is the record's removal (a node with no edges: DN3 asserts it).
2. **Making or ending an edge** (`pi_donate_for_call` when a server reads a call request, `pi_call_end` at the call's end, `lend_to_reader`, a PI
   futex's enqueue and give-up in `kcore::pifutex`, `fence::enter` and `fence_leave` of OD284). **Publish, then check** (review M9; the order of
   `rt_mutex_adjust_prio_chain`, which detects a cycle during the walk after the waiter is enqueued):
   - **Publish** under the donor's and the receiver's node locks, taken in **ascending thread id** (the order's "two at once"): set `donor.out =
     (receiver, kind)`, bump `donor.out_gen` (a `u64` in the node, mirrored with `out_tid` in one `AtomicU64` pair read by walkers), add
     `donor.eff` to the receiver's counts at `out_prio`. Let both go.
   - **Check** with nothing held: walk from the receiver along `out`, **one node lock at a time**, at most 8 steps (DN2, OD88), whether or not a
     priority changes (the check walk does not stop early). Each step locks the next node `T`, re-reads the previous node's `(out_tid, out_gen)` pair
     and stops if it no longer names `T` with the generation seen (the chain changed; whoever changed it walks its own change), and carries the
     priority change of 3 as it goes. The donor is the stop mark: **reaching it is a cycle (DN1); passing 8 steps is too deep (DN2).**
   - **Take back** on a cycle or a too-deep chain: lock the two endpoints again in ascending id; if `donor.out_gen` is still the one this maker wrote,
     clear `donor.out`, bump `out_gen`, move the donor's count out of the receiver, recompute; let both go; walk the change from the receiver (3). Count
     `pi_cycles` (or `pi_too_deep`); the operation goes on with no edge, as today's refused donation does (`DONATIONS_REFUSED`). If `out_gen` moved, the
     edge was already ended by its owner: nothing to undo.
   - **Why this and not a check before publishing or a chain lock.** A check before publishing lets three makers of A->B, B->C, C->A each pass and
     publish a ring. A lock per chain has no owner (chains merge and split with every edge) and would be a lock of a fixed handful on a per-call path.
     Publish-then-walk holds at most two node locks, ascending, and one during a walk, as amendment (e) allows. **Concurrent makers of a ring:** the
     maker whose publish is last in the order of the node locks walks a chain that already holds the others' edges, so it reaches its own donor and
     takes its edge back; earlier makers may take theirs back too (a refusal may be conservative under a race). So no ring survives to a quiescent
     point, and DN1 holds "at every quiescent point"; a transient ring between a publish and its take-back is never walked forever (every walk is at
     most 8 steps).
   - If the check passes and the receiver's `eff` did not change, that is all (the common `channel_call`: the server is at or above its caller; the
     check walk still runs its steps, each one node lock). `pi_call_begin`'s per-call record (the call a thread waits in) moves into the caller's node,
     under its lock.
3. **Propagation** when a receiver's `eff` changed (Linux `rt_mutex_adjust_prio_chain`): with nothing held, walk from the changed node along `out`,
   **one node lock at a time**, at most 8 steps: lock the next node `T`; check that the previous node `R` still names `T` as its `out` (`R.out` is
   read atomically: a mirror `out_tid: AtomicU64` written under `R`'s lock) and that `R` is counted in `T`'s donors at `R.out_prio`; if not, the edge
   ended or moved meanwhile: stop (whoever moved it walks its own change); else move `R`'s count from `out_prio` to `R`'s current `eff` (atomic read),
   store the new `out_prio`, recompute `T.eff`; let `T` go; if `T.eff` did not change, stop (a propagation walk may stop early; 2's check walk may not).
   A cycle is found and undone by 2's check.
4. **The scheduler** is told each changed thread (`Sched2::set_effective_on`) after that node's lock is released, in walk order. Between the steps
   of a walk, a thread's effective priority may lag its donors by one walk; at every quiescent point DN1 to DN3 and PF1 to PF2 hold.
5. **Per-thread work.** `set_priority` (base change) is a walk from that node. `kcore::pifutex`'s owner records stay under their bucket's `FUTEX`
   lock (before `PI`: legal), and the owner's node lock is taken inside for the edge. `pi_thread_gone` takes the leaving thread's node alone to drop
   its in-edges' counts (its donors' `out` still name it: each donor finds its edge gone at its own next step, `pi_donor`'s loop is replaced by a walk
   of the donors' records under the receiver's lock: each donor's `out` is cleared under the donor's lock taken with the receiver's in ascending
   order).
6. **Delete the single `PI` static.** `kcore::donate::Graph` becomes the per-node functions plus the walk, generic over a node-lock trait the
   host models implement.
7. **Docs in place.** INVARIANTS DN1 to DN3, PF1 to PF2: the per-node form and "a thread's effective priority may lag by one walk between quiescent
   points", with the checks; DC1's sections; LA5 O9 (the order of `PI` against `VMO`): `VMO` before `PI`, so a fence's lend under a family's lock is
   legal, written into DC1.

**Two-step pairs.** LA6 P29 (`futex_lock_pi`: the owner's liveness, then the queueing) keeps its recheck protocol; its liveness read becomes the
thread table's (OLF2). Edge-make against a walk: item 3's revalidation; edge removal against a walk: the same.

**Allow-list.** `PI` leaves the covered classes (it has one instance per thread, like `RQ`): its 39 rows (`to go: TTB2`) and its Sites row are
deleted; `LOCK-ALLOW.md`'s list of covered classes loses `PI`.

**Acceptance, written first.**
- `kcore/tests/donate_model.rs`: random edges, base changes and removals, applied with walks interleaved step by step; today's graph is the
  reference. At every quiescent point effective priorities equal the reference's; cycles and chains over 8 are refused exactly when the reference
  refuses.
- `kcore/tests/donate_concurrency.rs` (loom and shuttle): a chain walk racing an edge removal and a base change on another node ends with the
  reference's priorities. Negative controls: a walk that does not revalidate `R.out`; two node locks taken in descending order (the checker panics).
  **The three-makers ring** (review M9): three threads make A->B, B->C and C->A at once (and a variant with a fourth making a chain of 9): at every
  quiescent point there is no cycle and no chain over 8, and every edge that survives is one the sequential reference would accept in some order of
  the three. Negative control: check-then-publish (the walk before the edge): loom finds a surviving ring.
- `pifutex_model` and `pifutex_concurrency` stay green on the new graph.
- Suite `a_call_takes_no_global_lock`: 1,000 `channel_call` round trips with a server at a lower base priority (so a donation changes something)
  show zero takes of a class with one instance (census cells). Fails today (2.09 `PI` per call).
- Structural: `scripts/lock_census.py sites` finds no entry point of a single `PI` lock (the Sites row is deleted and the check passes with `PI`
  out of the covered classes); the census's `THREAD_YIELD` takes of `PI` are then the killed thread's own node lock.
- `a_call_lends_its_priority_to_the_server`, the fence-donation suites and the PI futex suites stay green.

**Review.** **Fable**, in this PR. **PR.** One PR into `epic/thread-tables`.
