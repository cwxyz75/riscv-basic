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
- **Ids.** A hold node has a `Tid`-typed id with a tag bit (bit 63) that no thread id has, and **an index and a generation** in the other bits.
  `Graph::slot` resolves a tagged id only through a **validated lookup** (the index into a table read under the epoch, and the generation
  checked, as `klock::ttab` does for threads). **An id is never a node's address**: `KGraph::slot` is reached with ids from many sources, the
  PI futex's owner word among them (`v & OWNER_MASK`, `pifutex.rs:305`). Add a `debug_assert` in `slot`: a tagged id always resolves through
  the table, so a forged one finds nothing.
- **The lock.** The node's lock is class `PI`, with **one reserved instance for every hold node** (`u32::MAX`). The checker compares
  instances strictly ascending (`klock/src/lib.rs:779`, :828). `NodeMutex::set_instance` truncates a tid to 32 bits (`lib.rs:706-708`), so
  this relies on thread ids staying below 2^32 − 1; write that down as an invariant in the `PI` row. Two hold nodes are never locked together:
  an edge always has a thread at one end (a waiter to a hold, a hold to its holder), and the walk, `first_donor`, `audit` and `take_back`
  hold one node or one such pair. `lock_pair` gets a `debug_assert` that at most one end is tagged. So "two `PI` at once, ascending"
  (lock-order row 17) orders a pair with a hold node as thread first, then hold node, and no new class is needed for the node.
- **Edge kinds.** `Kind::Hold` now means *a waiter lends to a hold's node*. A new `Kind::HoldOwner` means *a hold's node lends to the thread
  that has the hold*. `DonateNode::lift`, `set_lift` and `set_lift_begin` are deleted, and so are `HoldWaiter::prio` and `HoldState`'s
  `count`, `mask`, `lifted` and `lent`. `HoldState` keeps `holder`, `n` (`stream_remove` reads it), the node's id, and the holder its
  `HoldOwner` edge was made to, or none if it was refused (so `settle` stays idempotent). Every `match` on `Kind` handles the two kinds,
  `pi_thread_gone`'s among them (below).
- **What records that a thread is queued on a hold, and on which:** the thread's own out-edge, `Out { to: hold node, kind: Kind::Hold }`.
  This field exists already. A thread blocks on one thing, so it has one out-edge (SCHED-SMP-SPEC 4.8). Nothing is added per thread.
- **Who makes and frees nodes: a trait kcore calls.** `kcore` is `#![forbid(unsafe_code)]` and has no `klock` (`kcore/src/lib.rs:7`,
  `kcore/Cargo.toml`), yet the records that own holds are made and dropped in `kcore`. So `kcore` names a trait, for example
  `HoldNodes { fn make(&mut self, job) -> Result<Tid, VmoError>; fn retire(&mut self, id: Tid); }`, and is given it on every path that
  makes or drops a hold:
  - `new_file`, reached from the first content size (`set_content_size_step`);
  - `new_stream`, reached from `stream_create`;
  - `stream_remove` (`file.rs:1060`);
  - every path that drops a `Vmo`'s `file` (the VMO's destruction, and any other drop of a `FileRec`). The engineer lists them in the PR.

  **The kernel implements the trait** with a sharded table read under the epoch (as `klock::ttab` is). The node is freed through the epoch
  (`klock::kdomain`), after `donate::leaving(node)` marks it gone. The walks' `KGraph` pin covers it, and a walk that reaches a gone node
  stops at the `gone` and generation checks it already makes (`Walk::step`). The table's shard locks are a **new lock class**. They go into
  the lock-order table with their reason, are never taken under `PI`, and take nothing under them. **The make and the retire run outside
  the family's section:**
  - the make, before the section that publishes the record;
  - the retire, after the section that took the record out. Its id is carried out of that section.

  The reason: `kdomain`'s retire can reclaim when full (`retire_off`, `kdomain.rs:208`), which must not happen under `VMO`.

  **The host implements the trait** with a growable map and `failalloc`. `HostGraph` needs nodes added while it is shared: give it interior
  mutability, or a pool made up front. The models (`stream_model`, `stream_allocfail`, the hold tests) then make and retire nodes as the
  kernel does.
- **The charge.** The node is part of what its record costs: the file's append-hold node with the `FileRec`, charged to the VMO's job; a
  stream's node with the `StreamRec`, charged to `stream_create`'s job. A failed `make` is that call's QUOTA or NO_MEMORY, with nothing
  changed. `VMO_RECORD_BYTES` (`kcore/src/job.rs:61`) is a constant charge for every VMO's record, so it either grows by the node or the
  file record's charge takes the node. The engineer chooses, measures, and updates `record_bytes.rs`.
- `pi_apply` (`thread.rs:2677`) returns at once for a tagged id, because a hold node is not a thread: no run queue, port refile or futex mark.

### 2. The hold's operations (`kcore::hold`), all under the family's `VMO` lock as today

| Event | Under the family lock | Edges (each a pair of `PI` locks, ascending; then its walk) |
|---|---|---|
| Acquire, hold free | `holder = me` | none: **the uncontended path takes no `PI` lock**, as today |
| Acquire, hold taken | link the node at the back; `n += 1` | **first**, if the hold has no `HoldOwner` edge (the first waiter, or an earlier make was refused): `hold -> holder` (`Kind::HoldOwner`); **then** `me -> hold` (`Kind::Hold`) |
| Leave (kill, interrupt) | unlink in O(1); `n -= 1` | revoke `me -> hold`; if `n` is now 0, revoke `hold -> holder` |
| Release, a waiter first | unlink the first waiter F; `holder = F`; mark granted last | revoke `hold -> old holder`; revoke `F -> hold`; if `n > 0`, `hold -> F` (this order walks the old holder once) |
| Release, nobody waiting | `holder = 0` | none |
| Abolish (stream destroyed) | as today, in batches of 16 | revoke each waiter's `-> hold`; then `hold -> holder`; `leaving(hold)` in the first batch |

**Why `hold -> holder` is made first.** It is made while the node has no donors (height 0), so its check walk checks the holder's chain.
`me -> hold` then has a check walk that starts at the node and goes through the holder, so **a cycle or a chain that is too long is always
refused on one waiter's own edge**. That waiter stays queued, served in turn, lending nothing, and the hold's edge survives for the others.
If `hold -> holder` itself is refused (the holder is deep in a chain of its own), `HoldState` records "no `HoldOwner` edge". The next
contended acquire, and the next hand-over, make it again: **one bounded attempt per event, never a loop or a wait**. Until then the waiters
lend nothing, which is the documented clamp of section 5.

**Refusals are counted.** `HoldState`'s operations return what the graph refused. The kernel's `with_hold` callers add `Cycle` and
`TooDeep` to `DONATIONS_REFUSED`, as `pi_donate_for_call` does (`thread.rs:2808-2817`). Today `hold.rs:369` drops the error, and kcore
cannot reach the kernel's counter. `NoThread` is not counted: that is a waiter that came after `leaving(hold)` on a stream being
destroyed, and it sees BAD_HANDLE (`Gone`).

**Where the node goes** (`stream_destroyed`, `stream.rs:153-197`, which loops: abolish batches run, `remove_stream` can say no, and late
waiters are abolished again). `leaving(hold)` comes in the first batch. **The retire comes only after the section in which `stream_remove`
succeeds**, with the node's id taken out of the removed record, and outside every section. The same goes for every drop of a `FileRec`.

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
- **A walk** holds one `PI` lock at a time and takes no other lock, and it never takes `VMO`. It can start under:
  - `OBJ` (7, `pi_donate_for_call` under the channel's lock, `thread.rs:2802`);
  - `FUTEX` (13, the PI futex);
  - `VMO` (14, the hold operations and the fence);
  - nothing (`set_priority_held`).

  Nothing takes `VMO` while holding `PI`.
- **The graph of lock classes stays acyclic:** OBJ, FUTEX or VMO to PI; PI to PI (ascending, a pair at most); and the sink's `RQ` (19) only
  after the node's lock is let go (`pi_apply`, as today). The node table's new class is taken alone, outside every section.
- **Lock census.** These are **new reach paths**. A waiter's rise now carries on through hold, holder and the holder's chain, so `pi_apply`
  sinks for the holder and beyond fire under `OBJ`, `FUTEX` and `VMO`. The census note and the `LOCK-ALLOW.md` rows name these paths, not
  only the pairs with a hold node. `TESTING.md` rule 4 applies (below).

### 5. Chains, cycles and the limit

- **Transitive case.** X waits on stream `s`'s seek hold S, held by W, and W waits on the file's append hold A, held by H. The edges are
  X -> S -> W -> A -> H, four of them. A rise of X walks four steps and H runs at X's priority. A later `thread_set_sched` of W walks
  W -> A -> H.
- **Depth.** A hold node is a node, so every hold counts **two edges** against `MAX_DONATION_DEPTH` (8; SCHED-SMP-SPEC 4.8). Under STR1
  the first waiter's edge carried only its own height, so the heights of the waiters behind it were never counted. A channel call in front of X makes five edges. At the limit, the
  existing publish-then-check refuses the edge, on the waiter's own edge because `hold -> holder` is made first
  (section 2): the waiter stays queued, is served in its turn, lends nothing, and `DONATIONS_REFUSED` counts it (section 2). This is a **plain, documented clamp**, already the rule for every kind of edge (SCHED-SMP-SPEC 4.8:
  "refused (no edge), so no propagation is ever cut short"). It is never a retry or a wait.
- **Cycles** are found by the check that already exists, with no scan. An edge is published, then a check walk of at most
  `2 * MAX_DONATION_DEPTH` steps runs from its receiver. If the walk reaches the donor, the maker takes its own edge back. A ring through a
  hold, for example H (transitively) waiting on something W holds while W waits on H's hold, has the waiter's edge refused (`hold -> holder`
  is made first, so the waiter's check walk is the one that reaches it), and that waiter stays queued. Holds themselves cannot form a ring: a call takes the stream's hold, then the file's, and never the reverse (ST2). So a ring
  needs another kind of edge, and that is a deadlock of the program's own making, ended by a kill or an interrupt as every hold wait is.
- **The races.** A walk passing W -> hold while W leaves, or hold -> H while a hand-over moves the hold's edge to F, meets a changed
  generation and stops. Whoever ended or moved the edge walks its own change (`take_back`, `unlink`'s carry). DN1 holds at every quiescent
  point. These are the graph's existing rules (TTB2, `donate_concurrency.rs`), now applied to hold nodes.

### 6. Death, leaving and the holder

- **A waiter that is killed or interrupted** leaves in O(1): it is unlinked, its edge to the hold is revoked, and if it was the last waiter
  the hold's edge to the holder goes too.
- **A waiter that is granted** loses its edge to the hold in the same hand-over that makes it the holder.
- **The holder** lets go of every hold before its call returns, killed or not (`stream.rs`: the call's end releases). So a thread never
  reaches the end of its life holding a hold. If it did, `pi_thread_gone`'s loop (`kernel/src/user/waits.rs:723-738`, whose `_ =>` arm
  revokes any donor that is not a PI futex's) would revoke `hold -> holder` silently, before `donate::gone` runs. So the `debug_assert`
  (the kind is not `HoldOwner`, and the donor is not tagged) goes **in that loop**. The hold's `settle` already tolerates an edge that is
  no longer there.
- **A stream's destruction** (`abolish`) revokes each waiter's edge, batch by batch, then the hold's own edge. It marks the node gone in
  the first batch, and retires it only after the section in which `stream_remove` succeeds (section 2). A file record's node is retired after
  the section that drops the record. No call is in it then: a call holds a reference on the VMO.

### 7. Cost, memory, payer

- **Per event**, each O(1) work plus walks of at most 8 steps, each step O(1):
  - a priority change of a queued waiter: one walk;
  - a contended acquire: one or two edges;
  - a leave: one or two;
  - a contended release: three (STR1 does two edge operations and two lift walks here).
- **The uncontended acquire and release take no `PI` lock.** None of these costs depends on how many threads wait.
- **Memory per hold:** one `DonateNode` and `Side`, about 0.4 KiB. `HoldState` loses its counts and mask, about 0.26 KiB, so the net is
  about +0.15 KiB a file with a content size and a stream. The engineer measures it and updates `record_bytes`.
- **Memory per thread:** `DonateNode::lift` goes (likely nothing after padding: measure it). Per wait: `HoldWaiter::prio` goes.
- **The payer:**
  - a stream's node is charged to the job its `stream_create` names, with the `StreamRec`;
  - a file's append-hold node is charged to the VMO's job, with the `FileRec`;
  - a refusal is the creating call's QUOTA or NO_MEMORY, as for the record (CONCURRENCY rule 4).

### 8. The antipatterns (the owner's list of 2026-12-15, NR0), checked

| Rule (quoted) | How this design meets it |
|---|---|
| "no scan of a whole class of objects (every thread, every process, every VMO, every region of a space, every op in flight), and no scan of an unbounded list on a per-call path" | A priority change walks the chain (at most 8 nodes), never the queue. The hold's best is the hold node's donor mask (O(1)). Leave, hand-over and the edges are O(1). `abolish` is a destruction path in batches of 16, as today. |
| "no global atomic written on a per-call or per-event path" | None added. The node's state is per hold, and `DONATIONS_REFUSED` is written only on a refusal, as today. |
| "no single-instance lock on a per-call path" | Only per-hold and per-thread `PI` locks and the per-family `VMO`. The hold nodes' shared `PI` instance number is a label for the order check, not a shared lock: every node has its own lock. The node table is sharded, and its lock is taken only when a record is made or destroyed, outside the family's section. |
| "no sleep, poll, timeout or backoff as the end of a wait" | The hold's wait is unchanged: release, kill, interrupt or the hold's going. No step retries in a loop: a refused edge is a clamp (a missing `HoldOwner` edge is made again once, at the next contended acquire or hand-over), and a stale generation ends a walk, whose mover walks its own change. |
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
     thread blocked on t)`, where a thread queued on a hold is blocked on that hold's holder. **For refusals** the reference has explicit
     hold nodes: two edges per hold, `hold -> holder` made first, so a refusal for depth or a cycle falls on the waiter's edge. A hold whose
     `HoldOwner` edge was refused lends nothing until the next contended acquire or hand-over makes it again. The reference then leaves out
     of the fixed point every edge it refused.
   - **The run:** random sequences of queue, leave (kill or interrupt), release, abolish, `set_base` of any thread (a queued one
     included), and call-edge donate and revoke to and from waiters and holders. They are applied to `kcore::hold` over `VecQueue` and the
     host graph.
   - **The checks at every quiescent point:** every thread's effective priority equals the reference's, `donate::audit` holds with the
     hold nodes in it, the order of grants is the order of queueing, and an edge is refused exactly when the reference refuses it.
   - **The D23 cases are fixed tests in the same file:** W second behind F, raised by a donation from X; W raised by `set_base`; the
     transitive X -> S -> W -> A -> H; and the falls back when X leaves and when `set_base` lowers W. Add fixed cases for the refusals:
     a ring through a hold, refused on the waiter's edge with the hold still lending for the others; a `hold -> holder` refused for depth
     and made again at the next acquire; and a refusal returned to the caller to count. These tests use the new API, so they cannot be run
     on STR1's code: the fail-first is watched in the suite tests (item 4).
   - **Mutation checks**, recorded in the file's header: the hold node's edge not moved at a hand-over; a leave that keeps its edge;
     `me -> hold` made before `hold -> holder`. Each makes the model fail.
2. **Loom and shuttle** (`kcore/tests/hold_prio_loom.rs`).
   - **Three races:**
     - `set_base` of a non-first waiter against the holder's release;
     - a donation to a non-first waiter, and its end, against that waiter's leave;
     - X -> S -> W -> A -> H with X's edge revoked while H releases A.
   - **The check:** whatever the interleaving, at the end every thread's effective priority equals the reference's, and `audit` holds.
     The release race must really put a walk through the hold in flight during the hand-over (a yield point between the walk's steps).
   - **A negative control feature** that must **fail** the models: `fault-hold-node-stale-retarget`, a hand-over that moves the hold
     node's edge without bumping the generation, so a walk in flight writes into the old holder.
   - `hold_loom.rs`, with its `fault-hold-release-wakes-nobody` control, is moved to the new edges and still passes, and still fails
     under its control.
3. **Work counts** (`kcore/tests/hold_work.rs`, in the manner of `stream_work.rs`). With `HostGraph::takes`, a priority change of the
   **last** waiter takes the same number of node locks at queue depths 2 and 1,000. So do a leave, an acquire and a hand-over that leave at
   least one other waiter queued, with fixed priorities. (Depth 1 differs by design: the first waiter makes `hold -> holder`, and the last
   leave ends it.) None of them locks the node of a waiter other than the one involved.
4. **Suite (QEMU), at one hart:** two tests in `init/src/stream_tests.rs`, sampling the holder's effective priority with `object_get_info`
   THREAD, as `a_low_holder_runs_at_the_third_waiters_priority` does:
   - `a_waiter_behind_the_first_raised_by_a_donation_raises_the_holder`. H (5) appends 1 MiB. F (5) queues. W (5) holds stream `s`'s seek
     hold (an `AT_SEEK` append) and queues second. X (40) calls on `s`. **H is seen at 40.**
   - `a_waiter_behind_the_first_raised_by_thread_set_sched_raises_the_holder`. As above with no X: the test raises W to 40 with
     `thread_set_sched` on W's handle. H is seen at 40, and back at 5 once W is set to 5 again before its turn.
   - Both fail on STR1's code. The engineer may watch that with one `make kquick` and no other boot.
5. **Lock census.** The hold code takes `PI` on new call paths (pairs with a hold node). There is a new instance of a covered class, a new
   class (the node table's shards), and new reach paths of the walk's sinks under `OBJ`, `FUTEX` and `VMO` (section 4).
   Before the PR is opened, run one `make os-ktest-4` with `OS_CENSUS_OUT=<file>` and `scripts/lock_census.py check <file>`, and say so in the
   PR (`TESTING.md` rule 4). Add or adjust the `LOCK-ALLOW.md` rows it asks for. Update the lock-order table's `PI` row (17): its instances
   are the threads' ids and the hold nodes' one reserved instance, and an edge pairs a thread with a thread or a thread with a hold node.
   Write down the invariant that thread ids stay below 2^32 − 1. Add the node table's new class row with its reason.
6. **Reference docs, in the same PR:**
   - INVARIANTS **ST2**: "the holder runs at the best **current** priority of its waiters: every waiter lends to the hold's node and the
     node to the holder (`Kind::Hold`, `Kind::HoldOwner`), so a waiter's later change of priority reaches the holder by the donation walk;
     a hold counts two edges against the depth limit, and a refusal falls on the waiter's own edge and is counted". Remove "as it was when
     each waiter queued" and the D23 note.
   - `kcore/src/hold.rs`'s module comment: rewrite its lending paragraph. Also fix its claim that the seek hold is under the stream's
     `OBJ` (`hold.rs:5`): it is under the family's `VMO` (`stream.rs:44-60`, `file.rs:1046`).
   - The **DN1-DN3** row: the graph's nodes are threads and hold nodes; a hold node has base 0 and one out-edge, to its holder.
   - SYSCALLS.md's stream paragraph (`:991`): the same change to "the holder runs at the best priority waiting".
   - **ABI:** no call's registers, statuses or layout change, so the ABI version does not move. The engineer checks this against
     SYSCALLS.md's written rule for the version pair, and says so in the PR.
7. **Existing checks stay green:** `hold_model.rs` (its assertions on which thread lends move to the hold node), `donate_model.rs`,
   `donate_concurrency.rs` and its `fault-donate-*` controls, `donate_noalloc.rs` (the hold operations allocate nothing under `PI`),
   `stream_model.rs`, `stream_work.rs`, `stream_allocfail.rs` (which now sweeps the node's allocation too), `record_bytes.rs` (with the
   measured bytes), and `kfuzz-gen`'s stream calls. `donate::audit` loses `Snap.lift`, and `HostGraph::audit`'s ids include the hold
   nodes. CI runs them; run locally only the test being written.
8. **Review:** a Fable first review (kernel, concurrency), aimed at the lock order of section 4, the hand-over races of section 5 and the
   node's lifetime under the epoch and the `HoldNodes` paths. Then an Opus re-review of the fix diff only. The ticket has its own PR into `epic/streams`.

## Open questions for the owner (not decided here; the engineer stops on them if the answer is needed)

1. **SCHED-SMP-SPEC 4.8 speaks of threads only** ("A thread has at most one out-edge", DN1 over threads). This design adds a node per hold
   that is not a thread. The rules hold for every thread, and the hold node keeps "one out-edge". The planner reads it as within KERNEL-V1-SPEC's
   2026-12-20 amendment ("runs at the best priority among them"), with no amendment needed. **Does the owner want a dated amendment
   to 4.8 that names hold nodes?** It would need the owner's approval, and this ticket makes none.
2. **The depth limit through holds.** A hold now counts two edges against `MAX_DONATION_DEPTH` = 8 (a spec number). The deepest realistic
   chain (a call, then the stream's hold, then the file's) is five edges. Past eight, the lend is refused and counted, and the waiter is still
   served in turn. Planner's recommendation: count holds like any node and keep 8. **Is that acceptable, or should the limit rise?**
   Raising it is a spec change.
