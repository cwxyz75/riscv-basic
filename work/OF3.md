---
id: OF3
kind: slice
title: Ports and channels: user packets, an O(1) oldest-first ready list, and WRITABLE that means room for a maximum-size message
area: ipc
horizon: long
complexity: H
change_risk: H
epic: object-finish
blocked_by: [OF2]
refs: [OBJ0, OD265, T28, T220, W-SPEC, OS-ARCHITECTURE, L21, R4]
---

**Folds in** T28 and T220 (closed into this item in the planning PR; their text is in git history, `git show e9dbab8b:work/T28.md`
and `:work/T220.md`). Three changes to the same wake paths, one PR and one ABI bump.

### 1. User packets: `port_queue`

**Why.** A port reports only signal changes of bound objects (`port_wait_many` records are key, observed signals, four bytes of
zero). Real OSes let a thread post to the multiplexer: Zircon `zx_port_queue`, NT `PostQueuedCompletionStatus`, Solaris
`port_send`, kqueue `EVFILT_USER`, Linux `eventfd` with its payload. A level signal is not a substitute: two posts coalesce and one
is lost; a queue keeps each. Thread pools, completion delivery and the signal thread of SIG4 need the queue.

**Owner's answer (OD265).** Add it. (I first recommended against, on the ground that an event bound to a port gives a wake-up;
that was convenience.)

**Shape.** `port_queue(port, key, payload)`: a fixed-size payload (32 bytes, as Zircon's) and the caller's `key`; the `port_wait_many`
record grows (a `type`: signal or user, the payload; a versioned record, OD258). Rights: a port right to queue (WRITE or a
per-kind one: the engineer chooses and records it). **Memory:** the packet is allocated and charged **at `port_queue`**, never at
wait, so blocking never allocates (class N): charged **to the port's job**, as a channel message is charged to the peer's job (SYSCALLS, `channel_write`: QUOTA when the peer's job is at its
queued-data limit) and as a binding is (kernel bytes and the system-wide budget; QUOTA or NO_MEMORY, nothing changes on an error). Say plainly in
SYSCALLS that the right to queue is the right to spend the port's job's quota: the handle `port_create` returns has it, and a duplicate given to a
sender should carry it only when that is meant, and credited when taken or when the port dies. A packet in a port that is
destroyed is freed with it. User packets and ready bindings are one **first-come order**: `port_wait_many` gives the oldest first.

### 2. The ready list (was T220)

W-SPEC 3 and 2 call for a per-port first-come list of ready bindings, so that a poll reports the oldest ready binding and costs O(1).
Today `port_poll_in` rotates through all bindings from a cursor and tests each (`binding_ready`), and a commit that evaluates a port
scans its bindings once. Real OSes do it in O(1) (Linux's epoll `rdllist`, kqueue's active queue, NT's completion queue). Build it
as T220 says: a per-port list updated when a touched object's signals change (invariant P1: the list equals the scan after every
step, **the scan kept as the test oracle**), the reverse index from a bound object to its bindings that L21c's `Slot::watchers` count
stands in for; the poll takes the head, the commit reads the list's length. The fairness property of the rotation (no binding
starves) must be shown to hold for first-come order (a binding that stays ready is re-queued behind the others, as a level trigger
should be) before the rotation goes.

### 3. WRITABLE means room for a maximum-size message (was T28; `Q-OBJ` D3: the peer's queue only, not its job's quota)

**Today** a channel's WRITABLE means "room for some message", so a 32 KiB reply to a client whose queue holds 230 KiB is refused with
SHOULD_WAIT while WRITABLE is set; every service on `rt::service` (memfsd, launcher, devmgr, blkd) holds the reply and **polls on a
timer** for backpressure.

**The real-OS rule is the pipe's:** POLLOUT means a write of `PIPE_BUF` will not block. Here: **WRITABLE is up exactly while the peer
exists and its queue has room for a message of `MAX_MSG_BYTES` (65,536) and its handles, and a free message slot** (the queue is
256 KiB and 128 messages). One threshold, no size-aware registration. Say plainly in SYSCALLS and INVARIANTS: WRITABLE observed means a
write of up to the maximum would have succeeded *then*; another writer to the same endpoint may take the room first (the guarantee is
per writer, as a pipe's). This changes what a signal means: a **major** ABI bump. Sockets are unchanged (they take short writes).

Then the users: `rt::service` and the services drop their timer poll and wait on WRITABLE (T28's "in one place"); `consoled`'s own
drop-oldest policy stays. R4 (the service runtime) lists T28 as `fixed_by`; update R4's text if it names the poll.

**Acceptance.** OBJ0's table rows: the host models (`port_model.rs`: user packets and bindings in one FIFO, oldest first, the
charge exact, P1 after every step, mutation: a packet taken twice, a charge not credited on destroy, a binding that starves;
`channel_model.rs`: WRITABLE iff the threshold, mutation: the old "some room" rule), the suite rows, the services' tests with the
poll gone (a grep-style check that no service polls on a timer for WRITABLE). `syscall-tests.tsv`, `abi-conformance`, SYSCALLS,
INVARIANTS, one major version bump. The wake paths are concurrency code: loom or shuttle for queue against close and against a
concurrent bound-object signal.
