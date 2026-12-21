---
id: STR14
kind: slice
title: "Kernel: a hold is a node of the donation graph, so a queued waiter whose priority changes (a donation to it, thread_set_sched) moves its holder at once, as Fuchsia's owned wait queues and Linux's rt_mutex do (D23 rule B)"
area: kernel
horizon: long
complexity: H
change_risk: H
epic: streams
blocked_by: []
refs: [STR0, STR1, STR2, D23, OD444, OD394, OD352, OD380, CONCURRENCY, INVARIANTS, SYSCALLS, KERNEL-V1-SPEC, SCHED-SMP-SPEC]
---

**The owner's ruling** (D23, 2026-12-21, OD444): **rule B.** When a queued waiter's effective priority changes, for any reason (a donation to
it, `thread_set_sched`, a job's clamp, a donation to it that ends), the hold's best waiting priority changes with it, and so does what the
holder is lent. This is how Linux's `rt_mutex_adjust_prio_chain` and Fuchsia's `OwnedWaitQueue` behave. It is also what the KERNEL-V1-SPEC
amendment of 2026-12-20 already says: "the one being served runs at the best priority among them". STR1 built less than that.

File and line references are to commit 5f0b4c45 (`epic/streams`, 2026-12-21). If a line has moved, find the named function.

## Today

- **A hold's best priority is sampled when each waiter queues.** `kernel/src/user/stream.rs:71` reads the caller's effective priority once and
  stores it in the `HoldWaiter` node (`kcore/src/hold.rs:31`). `HoldState` counts waiters by that number (`count`, `mask`, `hold.rs:143`).
- **One edge per hold.** `HoldState::settle` (`hold.rs:352`) lifts the **first** waiter to the best count with `donate::set_lift`
  (`DonateNode::lift`, `kcore/src/donate.rs:101-104`, used in `recompute`, `donate.rs:235`). The first waiter then lends to the holder
  through one `Kind::Hold` edge (`hold.rs:369`). No other waiter has an edge.
- **So a rise of a waiter that is not first is lost.** The waiter has no out-edge. The donation walk (`Walk::step`) stops at it, and so does
  `set_base_begin` (`donate.rs:1018`, reached from `thread::set_priority_held`, `kernel/src/thread.rs:2885`). Nothing reaches the hold's
  counts, which live under the family's `VMO` lock (`Vmos::file_hold`, `stream_hold`, `kcore/src/aspace/file.rs:288`, :1050). A walk
  could not take that lock: `VMO` (14) comes before `PI` (17), and hold operations already run their walks inside a family section, so the
  walk would take `VMO` under `VMO`.
- **The failing case** (D23). W (low) holds stream `s`'s seek hold and is queued second on the file's append hold, held by H (low), behind
  F (low). X (high) calls on `s`, queues on its seek hold and lends to W. W's effective priority rises, but the append hold's best is still
  W's old value, so H runs low and X waits behind it. The same happens when `thread_set_sched` raises a queued waiter. Since STR2, H can sleep
  in a grant wait while it holds the append hold. A file server at a low priority then delays X **without bound**, because nothing lends to the server.
- INVARIANTS ST2 (`docs/reference/INVARIANTS.md:183`) and the stream paragraph of SYSCALLS.md (`docs/reference/SYSCALLS.md:991`) both say
  "sampled at queue time" (D23).

## The change

**In one line:** every hold gets **its own node in the donation graph**. Every waiter lends to the hold's node, and the hold's node lends to the
holder. The node's priority is the best of its waiters' current priorities, kept by the graph's existing summary of donors (counts and a mask),
so a waiter's change of priority reaches the holder by the walk that already carries every other change. Nothing reports to the hold's
`VMO`-locked state, so the walk never needs the family's lock. Fuchsia's owned wait queues work this way: the queue is a node of the
inheritance graph, between the blocked threads and the owner.

### 1. The hold node (`kcore::donate`)

- A **hold node** is a `DonateNode` and its `Side` (the existing types). It has base priority 0, no `call`, and no lift. It has **at most one
  out-edge** (to the holder) and any number of in-edges (one from each waiter it counts). Its effective priority is the existing
  `recompute`: the top of its donors' mask, so the **best current priority of the waiters**, in O(1).
- **Ids.** A hold node has a `Tid`-typed id with a tag bit (bit 63) that no thread id has. `Graph::slot` resolves both kinds. The node's lock
  is class `PI`, with **one reserved instance for every hold node** (`u32::MAX`; `NodeMutex::set_instance` takes the low 32 bits today, and
  thread ids stay far below it). Two hold nodes are never locked together: an edge always has a thread at one end (a waiter to a hold, a hold
  to its holder). So "two `PI` at once, ascending" (lock-order row 17) orders a pair with a hold node as thread first, then hold node, and no
  new class is needed.
- **Edge kinds.** `Kind::Hold` now means *a waiter lends to a hold's node*. A new `Kind::HoldOwner` means *a hold's node lends to the thread
  that has the hold*. `DonateNode::lift`, `set_lift` and `set_lift_begin` are deleted, and so are `HoldWaiter::prio` and `HoldState`'s
  `count`, `mask`, `lifted` and `lent`. `HoldState` keeps `holder`, `n` (`stream_remove` reads it), the node's id, and the holder its
  `HoldOwner` edge was made to (so `settle` stays idempotent).
- **What records that a thread is queued on a hold, and on which:** the thread's own out-edge, `Out { to: hold node, kind: Kind::Hold }`.
  This field exists already. A thread blocks on one thing, so it has one out-edge (SCHED-SMP-SPEC 4.8). Nothing is added per thread.
- **The kernel's graph** (`KGraph::slot`, `kernel/src/thread.rs:2669`): a tagged id is a hold node. Its memory is a **separate allocation**,
  made with the record that owns the hold: the file's append hold with the `FileRec` (`new_file`), a stream's seek hold with the `StreamRec`
  (`new_stream`). It is charged to the same job as that record. That record is an `FBox`, freed at once on drop, but the node must stay whole
  for any walk that has read its id, so **the node is freed through the epoch** (`klock::kdomain::retire_raw`, which the walks' `KGraph`
  pin already covers), after `donate::leaving(node)` marks it gone. A walk that reaches a gone node stops at the generation and `gone` check it
  already makes (`Walk::step`). The engineer picks the representation from the id to the slot (an epoch-retired box whose address is the
  tagged id, or a small sharded table read under the epoch, as `klock::ttab` is). **If it is a table with locks of its own**, that is a new
  lock class. It goes into the lock-order table with its reason, it is never taken under `PI`, and its insert and remove run outside the
  family section if they can. The retire must not allocate or wait under the family's lock: reserve its room with the node if
  `kdomain` can be full.
- `pi_apply` (`thread.rs:2677`) returns at once for a tagged id, because a hold node is not a thread: no run queue, port refile or futex mark.

### 2. The hold's operations (`kcore::hold`), all under the family's `VMO` lock as today

| Event | Under the family lock | Edges (each a pair of `PI` locks, ascending; then its walk) |
|---|---|---|
| Acquire, hold free | `holder = me` | none: **the uncontended path takes no `PI` lock**, as today |
| Acquire, hold taken | link the node at the back; `n += 1` | `me -> hold` (`Kind::Hold`). If `n` went 0 to 1: first `hold -> holder` (`Kind::HoldOwner`) |
| Leave (kill, interrupt) | unlink in O(1); `n -= 1` | revoke `me -> hold`; if `n` is now 0, revoke `hold -> holder` |
| Release, a waiter first | unlink the first waiter F; `holder = F`; mark granted last | revoke `F -> hold`; revoke `hold -> old holder`; if `n > 0`, `hold -> F` |
| Release, nobody waiting | `holder = 0` | none |
| Abolish (stream destroyed) | as today, in batches of 16 | revoke each waiter's `-> hold`; then `hold -> holder`; `leaving(hold)` before the record goes |

The holder's priority comes from the summary of the hold node, so **the order of the queue is not touched**. It stays first come, first
served, and only the first waiter is woken.

### 3. A change of a queued waiter's priority

Nothing new is needed here. A donation to W, the end of one, `set_base` (`thread_set_sched`, a job's clamp) or any change of W's effective
priority starts the walk the graph already makes: from W along its out-edge to the hold node, where the existing `Walk::step` moves W's
contribution, recomputes in O(1) and goes on to the holder, and from there along the holder's own out-edge, **one `PI` lock at a time**, at
most `MAX_DONATION_DEPTH` steps. It stops early once a node's priority and height have not changed. **No queue is walked, the family's lock
is not taken, and no other hold is visited.**

### 4. Lock order and what protects what

- **The family's `VMO` lock** protects the list of `HoldWaiter` nodes, `holder`, `n`, the record of the hold's `HoldOwner` edge, and the
  record's ownership of the node (made, marked gone, retired). The hold operations of section 2 take `PI` inside it (`VMO` 14, then `PI` 17).
  This order exists already: STR1's `settle` and the fence's join (`LOCK-ALLOW.md`, "PI after VMO") both use it.
- **The node's `PI` lock** protects the node's summary of donors, its effective priority and height, and its out-edge, exactly as for a
  thread (DN1 to DN3).
- **A walk** holds one `PI` lock at a time and takes no other lock, so it can start under `VMO`, under `FUTEX` (13, the PI futex) or under
  nothing (`set_priority_held`), and it never takes `VMO`. Nothing takes `VMO` while holding `PI`.
  **The graph of lock classes stays acyclic:** VMO to PI, PI to PI (ascending, a pair at most), and the sink's `RQ` (19) only after the node's
  lock is let go (`pi_apply`, as today).
- Lock census: the hold code's `PI` takes are new call paths and a new instance of a covered class, so `TESTING.md` rule 4 applies (below).

### 5. Chains, cycles and the limit

- **Transitive case.** X waits on stream `s`'s seek hold S, held by W, and W waits on the file's append hold A, held by H. The edges are
  X -> S -> W -> A -> H, four of them. A rise of X walks four steps and H runs at X's priority. A later `thread_set_sched` of W walks
  W -> A -> H.
- **Depth.** A hold node is a node, so every hold counts **two edges** against `MAX_DONATION_DEPTH` (8; SCHED-SMP-SPEC 4.8). STR1's lift
  carried no height, so that bound was never checked through a hold. A channel call in front of X makes five edges. At the limit, the
  existing publish-then-check refuses the edge: the waiter stays queued, is served in its turn, lends nothing,
  and `DONATIONS_REFUSED` counts it. This is a **plain, documented clamp**, already the rule for every kind of edge (SCHED-SMP-SPEC 4.8:
  "refused (no edge), so no propagation is ever cut short"). It is never a retry or a wait.
- **Cycles** are found by the check that already exists, with no scan. An edge is published, then a check walk of at most
  `2 * MAX_DONATION_DEPTH` steps runs from its receiver. If the walk reaches the donor, the maker takes its own edge back. A ring through a
  hold, for example H (transitively) waiting on something W holds while W waits on H's hold, has its last-made edge refused, and that waiter
  stays queued. Holds themselves cannot form a ring: a call takes the stream's hold, then the file's, and never the reverse (ST2). So a ring
  needs another kind of edge, and that is a deadlock of the program's own making, ended by a kill or an interrupt as every hold wait is.
- **The races.** A walk passing W -> hold while W leaves, or hold -> H while a hand-over moves the hold's edge to F, meets a changed
  generation and stops. Whoever ended or moved the edge walks its own change (`take_back`, `unlink`'s carry). DN1 holds at every quiescent
  point. These are the graph's existing rules (TTB2, `donate_concurrency.rs`), now applied to hold nodes.

### 6. Death, leaving and the holder

- **A waiter that is killed or interrupted** leaves in O(1): it is unlinked, its edge to the hold is revoked, and if it was the last waiter
  the hold's edge to the holder goes too.
- **A waiter that is granted** loses its edge to the hold in the same hand-over that makes it the holder.
- **The holder** lets go of every hold before its call returns, killed or not (`stream.rs`: the call's end releases). So a thread never
  reaches `donate::gone` holding a hold. If it did, `gone` would revoke `hold -> holder` like any in-edge, the hold's `settle` already
  tolerates an edge that is no longer there, and a `debug_assert` in `gone` names the bug.
- **A stream's destruction** (`abolish`) revokes each waiter's edge, batch by batch, then the hold's own edge, marks the node gone and
  retires it after the section that removes the record. A file record's node is retired when the record goes; no call is in it then (a
  call holds a reference on the VMO).

### 7. Cost, memory, payer

- **Per event**, each O(1) work plus walks of at most 8 steps, each step O(1):
  - a priority change of a queued waiter: one walk;
  - a contended acquire: one or two edges;
  - a leave: one or two;
  - a contended release: three (STR1 does two edge operations and two lift walks here).
- **The uncontended acquire and release take no `PI` lock.** None of these costs depends on how many threads wait.
- **Memory per hold:** one `DonateNode` and `Side`, about 0.4 KiB. `HoldState` loses its counts and mask, about 0.26 KiB, so the net is
  about +0.15 KiB a file with a content size and a stream. The engineer measures it and updates `record_bytes`.
- **Memory per thread:** `DonateNode::lift` goes (−1 byte). Per wait: `HoldWaiter::prio` goes.
- **The payer:**
  - a stream's node is charged to the job its `stream_create` names, with the `StreamRec`;
  - a file's append-hold node is charged to the VMO's job, with the `FileRec`;
  - a refusal is the creating call's QUOTA or NO_MEMORY, as for the record (CONCURRENCY rule 4).

### 8. The antipatterns (the owner's list of 2026-12-15, NR0), checked

| Rule (quoted) | How this design meets it |
|---|---|
| "no scan of a whole class of objects (every thread, every process, every VMO, every region of a space, every op in flight), and no scan of an unbounded list on a per-call path" | A priority change walks the chain (at most 8 nodes), never the queue. The hold's best is the hold node's donor mask (O(1)). Leave, hand-over and the edges are O(1). `abolish` is a destruction path in batches of 16, as today. |
| "no global atomic written on a per-call or per-event path" | None added. The node's state is per hold, and `DONATIONS_REFUSED` is written only on a refusal, as today. |
| "no single-instance lock on a per-call path" | Only per-hold and per-thread `PI` locks and the per-family `VMO`. The hold nodes' shared `PI` instance number is a label for the order check, not a shared lock: every node has its own lock. A table of nodes, if the engineer chooses one, is sharded and taken only at a record's creation and destruction. |
| "no sleep, poll, timeout or backoff as the end of a wait" | The hold's wait is unchanged: release, kill, interrupt or the hold's going. No step retries: a refused edge is a clamp, and a stale generation ends a walk, whose mover walks its own change. |
| "no wake-all: a holder wakes only the threads it held off" | Unchanged: the first waiter only. A priority change wakes nobody: it is a walk, not a re-file (contrast NR10's futex re-file). |
| "no work under a lock that grows with a caller-chosen size" | Each operation is a fixed number of edges and walks of at most 8 steps, whatever the queue's length. |
| STR0's "no recursion over a structure a user shapes" | The walk is iterative (`Walk::step`), with a fixed bound. |
| STR0's "every wait names the event that ends it" | Unchanged waits. No new wait. |

### 9. Alternatives compared, and rejected

- **D23's option B as worded** reports a change to the hold's counts under the family's lock. The walk would have to take `VMO` under
  `PI`, against the order, or `VMO` under another family's `VMO`, because hold walks start inside a family section. Deferring the report
  until the walker holds no lock needs a queue of reports and leaves a window where H runs at the old priority. The hold node gives B's
  effect (`sub(old)`, `add(new)`, the new best lent) with the counts kept under a per-hold `PI` lock that the walk already knows how to take.
- **D23's option C** (each waiter lends to the one ahead of it) makes a chain as long as the queue. A caller chooses the queue's length,
  so the ninth waiter would hit the depth limit and lend nothing.
- **Every waiter lends straight to the holder** (Linux's set of waiters without the "top waiter" step) costs O(queue) at every hand-over,
  because every edge moves. Linux avoids this with a per-lock waiter tree and one edge per lock, the top waiter's. The hold node is that one
  edge, and its donor summary is the tree's maximum. Linux reaches it with a trylock-and-retry on `wait_lock`, which our rules forbid.
- **Wake the waiter to re-file** (NR10's way for a PI futex): one wake per change. The holder is lifted only when W next runs, and a fall
  is slow at W's new, lower priority. It is also a wake for an event that is not the one the wait names.
- **Keep A** with a stated bound: the owner ruled it out.

## Acceptance

Write each test first and watch it fail against STR1's code where it can fail.

1. **A host reference model** (`kcore/tests/hold_prio_model.rs`).
   - **The reference** is obviously correct and recomputed from scratch at every step: threads with base priorities, holds as FIFO queues
     with a holder, and call edges. Every thread's effective priority is the least fixed point of `eff(t) = max(base(t), eff of every
     thread blocked on t)`, where a thread queued on a hold is blocked on that hold's holder, and the refusals follow the reference's own
     depth and cycle rule.
   - **The run:** random sequences of queue, leave (kill or interrupt), release, abolish, `set_base` of any thread (a queued one
     included), and call-edge donate and revoke to and from waiters and holders. They are applied to `kcore::hold` over `VecQueue` and the
     host graph.
   - **The checks at every quiescent point:** every thread's effective priority equals the reference's, `donate::audit` holds with the
     hold nodes in it, the order of grants is the order of queueing, and an edge is refused exactly when the reference refuses it.
   - **The D23 cases are fixed tests in the same file:** W second behind F, raised by a donation from X; W raised by `set_base`; the
     transitive X -> S -> W -> A -> H; and the falls back when X leaves and when `set_base` lowers W. They **fail on STR1's code**.
   - **Mutation checks**, recorded in the file's header: the hold node's edge not moved at a hand-over; a leave that keeps its edge. Each
     makes the model fail.
2. **Loom and shuttle** (`kcore/tests/hold_prio_loom.rs`).
   - **Three races:**
     - `set_base` of a non-first waiter against the holder's release;
     - a donation to a non-first waiter, and its end, against that waiter's leave;
     - X -> S -> W -> A -> H with X's edge revoked while H releases A.
   - **The check:** whatever the interleaving, at the end every thread's effective priority equals the reference's, and `audit` holds.
   - **A negative control feature** that must **fail** the models: `fault-hold-node-stale-retarget`, a hand-over that moves the hold
     node's edge without bumping the generation, so a walk in flight writes into the old holder.
   - `hold_loom.rs`, with its `fault-hold-release-wakes-nobody` control, is moved to the new edges and still passes, and still fails
     under its control.
3. **Work counts** (`kcore/tests/hold_work.rs`, in the manner of `stream_work.rs`). With `HostGraph::takes`, a priority change of the
   **last** waiter takes the same number of node locks at queue depths 1 and 1,000, and so do a leave, an acquire and a hand-over. None of them
   locks the node of a waiter other than the one involved.
4. **Suite (QEMU), at one hart:** two tests in `init/src/stream_tests.rs`, sampling the holder's effective priority with `object_get_info`
   THREAD, as `a_low_holder_runs_at_the_third_waiters_priority` does:
   - `a_waiter_behind_the_first_raised_by_a_donation_raises_the_holder`. H (5) appends 1 MiB. F (5) queues. W (5) holds stream `s`'s seek
     hold (an `AT_SEEK` append) and queues second. X (40) calls on `s`. **H is seen at 40.**
   - `a_waiter_behind_the_first_raised_by_thread_set_sched_raises_the_holder`. As above with no X: the test raises W to 40 with
     `thread_set_sched` on W's handle. H is seen at 40, and back at 5 once W is set to 5 again before its turn.
   - Both fail on STR1's code. The engineer may watch that with one `make kquick` and no other boot.
5. **Lock census.** The hold code takes `PI` on new call paths (pairs with a hold node), and there is a new instance of a covered class.
   Before the PR is opened, run one `make os-ktest-4` with `OS_CENSUS_OUT=<file>` and `scripts/lock_census.py check <file>`, and say so in the
   PR (`TESTING.md` rule 4). Add or adjust the `LOCK-ALLOW.md` rows it asks for. Update the lock-order table's `PI` row (17): its instances
   are the threads' ids and the hold nodes' one reserved instance, and an edge pairs a thread with a thread or a thread with a hold node.
   If a table of nodes with a lock of its own is chosen, add the new class row with its reason.
6. **Reference docs, in the same PR:**
   - INVARIANTS **ST2**: "the holder runs at the best **current** priority of its waiters: every waiter lends to the hold's node and the
     node to the holder (`Kind::Hold`, `Kind::HoldOwner`), so a waiter's later change of priority reaches the holder by the donation walk;
     a hold counts two edges against the depth limit". Remove "as it was when each waiter queued" and the D23 note.
   - The **DN1-DN3** row: the graph's nodes are threads and hold nodes; a hold node has base 0 and one out-edge, to its holder.
   - SYSCALLS.md's stream paragraph (`:991`): the same change to "the holder runs at the best priority waiting".
   - **ABI:** no call's registers, statuses or layout change, so the ABI version does not move. The engineer checks this against
     SYSCALLS.md's written rule for the version pair, and says so in the PR.
7. **Existing checks stay green:** `hold_model.rs` (its assertions on which thread lends move to the hold node), `donate_model.rs`,
   `donate_concurrency.rs` and its `fault-donate-*` controls, `stream_model.rs`, `stream_work.rs`, `record_bytes.rs` (with the measured
   bytes), and `kfuzz-gen`'s stream calls. CI runs them; run locally only the test being written.
8. **Review:** a Fable first review (kernel, concurrency), aimed at the lock order of section 4, the hand-over races of section 5 and the
   node's lifetime under the epoch. Then an Opus re-review of the fix diff only. The ticket has its own PR into `epic/streams`.

## Open questions for the owner (not decided here; the engineer stops on them if the answer is needed)

1. **SCHED-SMP-SPEC 4.8 speaks of threads only** ("A thread has at most one out-edge", DN1 over threads). This design adds a node per hold
   that is not a thread. The rules hold for every thread, and the hold node keeps "one out-edge". The planner reads it as within KERNEL-V1-SPEC's
   2026-12-20 amendment ("runs at the best priority among them"), with no amendment needed. **Does the owner want a dated amendment
   to 4.8 that names hold nodes?** It would need the owner's approval, and this ticket makes none.
2. **The depth limit through holds.** A hold now counts two edges against `MAX_DONATION_DEPTH` = 8 (a spec number). The deepest realistic
   chain (a call, then the stream's hold, then the file's) is five edges. Past eight, the lend is refused and counted, and the waiter is still
   served in turn. Planner's recommendation: count holds like any node and keep 8. **Is that acceptable, or should the limit rise?**
   Raising it is a spec change.
