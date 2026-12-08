---
id: IPF1
kind: slice
title: "ipc-fast 1: channel_call in at most two lock sections; a reply-and-wait call; rt::service::run replies and waits in one call and takes batches"
area: ipc
horizon: long
complexity: H
change_risk: H
epic: ipc-fast
blocked_by: [OLF0]
refs: [IPF0, OD278, DC1, L24, KW1, R4, docs/prompts/sync-scale.md]
---

**What.**

1. **`channel_call` in at most two lock sections** of its channel on the fast path: one to enqueue the request and register for
   the reply, one to take the reply. Today it takes about ten, counting `notify_sync`, `commit_wake`, `forget`, `finish_read`, the
   `pi_revoke` section and `direct_call`'s `notify`.
   - The priority edge (DC1) and its revocation ride in those sections, or after them with no object lock.
   - The hand-off (L24) stays.
   - `channel_read`'s separate `lend_to_reader` section merges into the read's section.
2. **A reply-and-wait call** (seL4's ReplyRecv, QNX's reply-then-receive).
   - It writes one message (bytes and handles) to a channel, then waits on a port for up to `capacity` packets, as
     `port_wait_many` does.
   - Its arguments are a versioned record (OD258) holding the channel, the message, the port, the buffer, the capacity, the
     deadline and the record size.
   - Errors: the write's errors first, with nothing waited for; then `port_wait_many`'s.
   - The name, number and record layout are the engineer's, recorded in an OD entry.
   - ABI bump; SYSCALLS.md; `abi_conformance.rs`; `syscall-tests.tsv`; `rt::sys`.
3. **`rt::service::run`** (`rt/src/service.rs`, about line 672) replies through the new call and takes batches through
   `port_wait_many` (up to 16 packets) instead of one packet per call.

After the registry epic (ORG4) `channel_call`'s full path takes no `OBJ0` (call ids atomic, `UThread::call` deleted by TTB3, ORG4's wait protocol);
its two sections are the call's own `OBJ` takes.

**The locking design (OD326 (5); review M8).** No new lock and no new class.
- **State.** The request and the reply are queued in the channel pair under the pair's `OBJ` (both ends, ascending `ObjId`, `with_pair`, as today), with
  the end's port's `PORTQ` inside when it is bound. The caller's reply slot (its txid and a `reply_ready: AtomicBool`) is in the caller's end's call
  map, under that end's `OBJ`. The DC1 edge's state is TTB2's: the caller's donation node holds its call record (`pi_call_begin`: the txid it waits
  in) under the caller's own `PI` node lock.
- **The DC1 edge is made and ended with no object lock held** (not inside the sections). The reader makes it after its read's section:
  `pi_donate_for_call(caller, me, txid)` takes the caller's and the reader's `PI` node locks in ascending thread id, checks under the caller's lock that
  its call record still names `txid` (a caller that timed out, was killed or got its reply has cleared it), publishes the edge and runs TTB2's check
  walk (one node lock at a time). The caller ends it after its second section: `pi_call_end` clears its call record and the edge under the same two
  locks, then walks the change. Why not inside the sections: `PI` under `OBJ` is legal, but the check walk takes up to 8 node locks in turn and would
  lengthen every call's object hold; the call record under the caller's node lock already serialises "lend" against "the call ended" (pair below), so
  the object lock adds nothing. `channel_read`'s separate `lend_to_reader` step is this `pi_donate_for_call`, with no section of its own.
- **Per path** (fast path: the server is waiting):

| Path | `OBJ` (channel pair) | `PORTQ` | `PI` node locks | Other |
|---|---|---|---|---|
| `channel_call`, the caller | 2: (1) check, enqueue the request with caller and txid, register the reply slot, collect the server's wake; (2) take the reply by txid (or the timeout, peer-closed or interrupt answer), unregister | at most 1, inside (1) if the server's end is bound | 2 at the end (`pi_call_end`), plus a walk one at a time if a priority changed | the sleep between is ODV1's `wait_prepared` (`ready`: `reply_ready`, the own `killed`, the own interrupt flag); wakes delivered by ORG4's `call_end`; user copies under the caller's `AS` alone (MLK1) |
| `channel_read` of a call request, the server | 1: dequeue, report caller and txid | at most 1 | 2 (`pi_donate_for_call`) and the check walk | none |
| the reply (`channel_write` with the txid, or the new call's write) | 1: enqueue, set the caller's `reply_ready`, collect its wake | at most 1 | 0 | none |
| the reply-and-wait call | 1 for the write; then `port_wait_many`'s `PORTQ` (and the bound objects' `OBJ` as today) | 1 or more, as `port_wait_many` | 0 | the wait is `wait_prepared` |

- **Readers.** `reply_ready` is read by the sleeping caller's `ready` with `Acquire` (set with `Release` under the pair's `OBJ` before the wake); a
  stale `false` only delays to the wake. The call record is read only under its node lock.
- **Two-step pairs.** (i) A request read after its caller left the call: the reader's `pi_donate_for_call` finds the call record cleared and lends
  nothing (c, as SCHED-SMP-SPEC 4.8 says of a timed-out call). (ii) A reply written after the caller timed out: section (1)'s registration is gone and
  the reply is discarded as today. (iii) An edge made and the call ending at once: both take the caller's node lock; `pi_call_end` either runs first (the
  lend finds no record) or after (it ends the edge it finds): (a).
- **Rows.** None: by the time this epic runs, no class with one instance is on these paths (ORG4, TTB2). The census check is the suite test below.

**Acceptance, written first.**
- Suite `channel_call_takes_two_sections`: KSC1's counters around a `channel_call` round trip with a server blocked in the new
  call; the client's call takes its channel's `OBJ` at most twice, and no class with one instance (census cells, with ORG5's `census_noise()`).
  Today it takes about ten.
- Host, `kcore/tests/ipc_model.rs`'s DC1 case: a read racing the caller's timeout and its kill (loom): no edge survives the call's end. Negative
  control: the lend without the call-record check under the caller's node lock.
- Suite `reply_and_wait_*`:
  - the reply is delivered and the next request is taken in one call;
  - a write error returns before waiting;
  - a deadline with no request returns TIMED_OUT with the reply delivered;
  - a killed server stops waiting.
- `ipc_model` gains the operation and its reference.
- The services' suite tests stay green with the new loop. These are the independent check: the real servers, unchanged clients.
- INVARIANTS DC1 (the edge's sections).

**Review.** **Fable**, in this PR. **PR.** One PR into `epic/ipc-fast`.
