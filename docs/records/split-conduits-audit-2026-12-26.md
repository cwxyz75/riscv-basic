# Split control/data conduits: audit (2026-12-26)

**Record.** A Fable audit made at the owner's request; the SC tickets and the change to OQ7 point to it. Owner's answers (OD467) are in `docs/records/decisions.md`.

---


# Split control/data conduits in the IPC system: audit (2026-12-26)

Read against `origin/epic/sockets` at `7ad514c0` (OQ0 merged, OQ1 to OQ8 not started). Read-only: nothing was edited, built, booted or tested. Linux, FreeBSD and Fuchsia comparisons are from memory, not looked up.

## 0. Verdicts in one page

| Case | Split? | Verdict | When |
|---|---|---|---|
| TCP stream endpoint (channel + socket) | Two objects, but the channel carries no notices | **Keep two objects.** Fix one thing: `Abort` and `SetOption` are one-way sends, not calls (SC1) | Any time; after OQ5 to avoid a netd conflict |
| Description-flags event | A separate object, yes | **Keep the event; do not move flags to socket user bits.** Two real defects sit beside it (SC2, SC3) | See below |
| `unixd` record state vs its "changed" notification | **Yes, real** | **Fix** (SC2): `unixd` raises the change bit on `R` in the commit | Fold into OQ7 before it starts |
| OQ7's own design (state in `unixd`, handles in `R`'s queue) | **Yes, a new split the plan creates** | **Fix in OQ7's ticket text** before it is built | Before OQ7 |
| `SHUT_RD` of a stream (event flag + peer's user bit) | **Yes, real** | **Fix** (SC3): shut-read is the kernel socket's state | After OQ6 |
| tty read-ahead (`PENDING`) | **Yes, small** | **Fix** (SC4): peek, then a bounded read | After OQ4 |
| consoled control channel vs tty socket | Two objects | Keep (different holders, different authority) | |
| Pipes, socketpair, AF_UNIX after one-queue | No | Keep | |
| AF_UNIX datagram / seqpacket, listener hello | No (one channel) | Keep | |
| UDP endpoint | No (one channel: datagrams, notices, error bit) | Keep | |
| Files (server connection + kernel File stream) | Two objects | Keep (offset and append are in the stream; control is calls) | |
| `unixd` `R` and claim channel `T` | Two objects | Keep (`T`'s lifetime is the claim) | |
| poll/epoll watch lists, bundles, rings | No | Keep | |

Nothing found needs to happen **before** the one-queue work. Two items should change OQ7's text before OQ7 starts.

## 1. Verified facts, and what was said wrongly

### 1.1 TCP/UDP endpoint

- **A stream's endpoint channel carries no notices.** `Connected`, `PeerFin`, `Reset` and the posted-accept notices are retired numbers (`proto/src/net.rs:644-660`). State is five user bits on the client's socket end, set by netd with `object_signal_peer` (`proto/src/net.rs:610-622`; `daemons/src/bin/netd.rs:1564-1575`).
- The remaining notices (`SEND_FAILED`, `LINK_DOWN`, `LINK_UP`, `proto/src/net.rs:663-667`) go only to UDP and echo endpoints: netcore's `endpoints` map holds only those (`netcore/src/lib.rs:552-580, 667-680`), and they travel in the same channel as the datagrams.
- **The channel is not calls-only.** `Connect`, `Query`, `WatchDrain`, `Accept` and `ConnectUdp` are calls. **`Abort` and `SetOption` are plain `channel_write`s with no answer** (`rt/src/net.rs:1151-1158`, `send_msg` at 349). libc ignores their failure (`libc/src/socket.rs:752`, `1758`).
- Because of that, netd has an ordering workaround: when the socket read says end-of-stream it first drains the endpoint channel "before choosing" FIN or RST, and it reads the socket's `PEER_CLOSED` signal to decide (`daemons/src/bin/netd.rs:2424-2439`). This is the one place where control and data order is reconciled by hand.
- **Two close events.** `Stream::drop` closes the socket, then the channel (`rt/src/net.rs:1183-1187`). netd treats the socket's close as FIN or RST (`netd.rs:2376-2380, 2424-2445`) and the channel's close as the last holder's close: drain, then orphan (`stream_closed`, `netd.rs:1788-1838`). Both orders are handled; I found no case that loses data.
- **Poll watches one object per endpoint**: a stream its socket, a listener its channel (`LISTENER_WAITING`), UDP its channel (`libc/src/socket.rs:1937-1987`). The only second object is the flags event for `SHUT_RD` when the description is shared (`socket.rs:1989-1994`).
- A bundle record of a connection carries the channel, the socket and the flags event (`libc/src/socket.rs:454-458`, `libc/src/bundle.rs:251-253`).

### 1.2 The description-flags event

- `Shared` is one word: the flags while local, the event's handle once shared (`libc/src/descflags.rs:105-164`, `waitcore/src/shared.rs`). The fast path is a load; a shared description costs one `object_signals`, and only after the kernel answered SHOULD_WAIT (`descflags.rs:257-265`).
- **The event carries six bits, not two**: `O_NONBLOCK` (24), `SHUT_RD` (25), `SHUT_WR` of AF_UNIX message sockets (26), `BOUND` (27), and the D31 pair `CHANGED_A`/`CHANGED_B` (29, 30) (`descflags.rs:20-39`, `waitcore/src/shared.rs:15-22`).
- **Users**: `fd::Stream` (pipes, tty, socketpair, AF_UNIX stream; `fd.rs:136`), `SockObj` (TCP, UDP, listener, and a socket with no endpoint yet; `socket.rs:281`), `UnixObj` (`unix.rs:136`), and the special kinds in `fdkinds.rs:203` (eventfd and the like).
- **Not used for files.** A file's offset and append mode are the kernel File stream's, shared by a duplicate (`fd.rs:233-238`, `bundle.rs:5-6`). A file with no stream keeps `pos` and `append` per process (`fd.rs:233-236`); I did not check which servers give no stream.
- **It is not only made on sharing.** A socketpair or AF_UNIX stream end makes the event at its first read that may sleep, shared or not (`fd.rs:1386-1392`, also `1575`, `1653`, `unixrights.rs:501`, `unix.rs:2044, 2098`), and every such read then waits on two objects (`sig.rs:697-712, 788-793`).
- The event rides in a bundle only for records with the `SHARED` flag (`fdbundle/src/lib.rs:68, 463`), which is every kind above, not files.

### 1.3 Kernel user bits

- Each channel end and socket end has one byte of user bits (24 to 31) (`abi/src/lib.rs:1359-1360`, `kcore/src/ipc.rs:571`).
- **The holder and the peer write the same eight bits.** `object_signal` (SIGNAL) changes the end's own; `object_signal_peer` (SIGNAL_PEER) changes the other end's; there is no partition (`kcore/src/ipc.rs:4405-4459, 4480-4520`). Both rights are in a socket's default rights (`abi/src/lib.rs:414-424`).
- Clear-then-set is one take of the pair's locks, so there is no read-modify-write problem.
- On a stream end bits 24 to 28 are netd's and 29 is `PEER_SHUT_RD` (`sockshim/src/lib.rs:326-329`). Two bits are free.

### 1.4 What was said wrongly or left out

1. "The control channel may still carry PeerFin/Reset/connect outcome": it does not. But "calls only" is also wrong: two requests are sends.
2. "O_NONBLOCK and SHUT_RD ... through a separate event": the event holds six bits, three of them D31's wake bits.
3. "An extra handle in every bundle": in every record of a kind that has flags; not files. And the event is also made for an unshared pair end that reads.
4. "User bits, the mechanism TCP state uses": TCP's bits are written by the **peer** (netd). The same byte is writable by whoever holds the other end, so description flags there could be changed by the other side of a pipe or socket.
5. S9-SPEC sixth amendment, item 2, says "a holder that dies at any point loses nothing". That depends on how the old parked message is removed at a commit, which neither the plan nor the amendment says (section 2.3).

## 2. Per case

### 2.1 TCP stream endpoint: keep two objects, make the channel calls-only (SC1)

**Why two objects is right.** The socket is the stream and its state (bytes, connection bits, end and reset, ordered by the kernel's K1-ORDER rule: the bit is set before the shutdown). The channel is the capability to make calls about that connection. Folding control into the service connection would make `getpeername` or `setsockopt` depend on the holder's ambient `/svc/net`, so a program given only the descriptor could not use them. Linux and FreeBSD have one in-kernel socket and control is a system call, which is a call. Fuchsia's stream socket is a `zx::socket` for bytes with signals for state, plus a FIDL control channel; netstack3 keeps that shape. This design is the same one.

**The defect.** `Abort` and `SetOption` are asynchronous, so their order against the socket's close and shutdown is not given by the caller; netd restores it by draining the channel when the socket ends. A failed send (queue full, quota) is silent: `SO_LINGER {1,0}` then closes with a FIN instead of an RST, and `setsockopt(TCP_NODELAY)` reports success for an option the stack never saw.

**Target.** Both become calls answered at once, like `Query`. `setsockopt` returns the stack's status. netd's drain-before-choose loop (`netd.rs:2427-2430`) is deleted, because a call that returned was applied. The rule "a stream's endpoint channel carries calls and nothing else" goes in `proto::net` and the wire golden test.

- Removes: one ordering workaround, two silent failures.
- Risk: low. A call to netd is already how `Query` works; no new wait class (CONCURRENCY rule 3: a call, with inheritance).
- Effort: small (rt/net.rs, proto/net.rs, netd.rs, two libc call sites, wire tests, one suite test).
- Conflicts: netd.rs is touched by OQ5 (small). Run after OQ5.
- Spec: S9-SPEC 8.2's table lists both with no reply. Draft amendment in section 4.

### 2.2 Description flags: keep the event; socket user bits are the wrong place

Reasons, in order of weight:

1. **A description is not a socket end.** A socket before `connect` has no kernel object; a TCP listener and UDP are channels; AF_UNIX message sockets are channels; eventfd-like kinds are events; `connect` replaces a description's objects. The flags must outlive and precede all of them. This is the same fact that made `unixd` necessary (plan 2.7: "no kernel object stands for an open description"). The event is that object for flags.
2. **Integrity.** The peer writes the same byte. A pipe's writer could set the reader's `O_NONBLOCK`. Fixing that needs a kernel partition of the byte, and after netd's five bits and `PEER_SHUT_RD` only two own-only bits would be left, with six needed.
3. **Kernel-made and foreign ends** (the tty socket whose other end is consoled's, a startup stream) have a peer that is not libc.
4. **It would not delete the event**, only move two bits for one kind of description. Two mechanisms instead of one.
5. **`O_NONBLOCK` has no order against the data.** It qualifies a call at the moment it must choose between a sleep and EAGAIN, as Linux's `f_flags` does. There is nothing to disagree about.

Cost today is already low: no call while unshared, one `object_signals` after SHOULD_WAIT when shared, one handle per shared description.

**But three things on or beside the event are real splits**: `SHUT_RD` of a stream (2.4), the `CHANGED` bits (2.3), and the forced event for unshared pair reads (goes with 2.4).

### 2.3 `unixd`: state in the record, notification on the event (SC2), and OQ7's new split

**Today.** A holder commits the new state to `unixd` on the claim channel and then, as a separate step in its own process, flips the event's `CHANGED` bits (`libc/src/unix.rs:644-650`, `descflags.rs:174-183`). `bind` does the same with `BOUND` (`unix.rs:993-997`). A holder killed between the two leaves other processes' pollers and name-waiting receives asleep on a change that happened. That is a lost wake with no backstop, in exactly the owner's shape: state in one object, its notification in another, written by two steps.

**Target.** `unixd` flips the change bit itself, on `R` (its end's `object_signal_peer`, so every holder's end sees it), in the same pass as the commit and before it answers. Watchers bind `R` instead of the event. `CHANGED_A/B` leave `descflags.rs`. A receive that waits for a name binds `R`'s change bit when the description has a record; `BOUND` stays only as the in-process latch for a description with no record.

- Removes: the lost-wake window, two event bits, one client step.
- Risk: low to medium (the A/B flip protocol moves to the server; the watcher's bind-before-look order is unchanged).
- Conflicts: OQ7 rewrites `unixd`'s commit and `libc/src/unixrec.rs`. **Fold this into OQ7.**

**OQ7 as planned creates a new split.** After OQ7 the record's version and body are in `unixd` (read by `Get`) and its handles are in `R`'s queue (read by `channel_read` PEEK|DUP). A reader makes two reads of two places. A commit between them gives it body v5 with the handles of v6. The plan's 2.7 read handles "only under the claim"; OD466 (2) and the sixth amendment dropped the take-and-park and do not say the claim stays for a read.

Also unspecified: **who removes the old parked message at a commit.** `unixd` cannot (it does not hold `R`'s reading end, and must not, or it becomes a holder and the cycle returns). Only a holder can take it. If the committer takes the old one before `Commit`, the queue is empty for a moment and a committer killed there loses the handles. If it takes it after, a committer killed there leaves old and new queued and a peek sees the old one for good.

**Recommendation for OQ7's text** (not a new ticket):
1. The parked message carries `{version, body}` as its bytes and the handles as its handles. One PEEK|DUP then reads a whole, consistent record. `Get` is no longer needed for a state that names handles.
2. The committer sends `Commit` (the server queues the new message behind the old and answers), then takes the old front message under the claim.
3. Whoever is next granted the claim first takes every message but the last (the repair for a committer that died between the two).
4. `unixd` flips the change bit when the claim ends, not at the commit, so a woken watcher peeks the new record.
5. Stated cost: after a committer dies in that window, a peek without the claim reads the older, consistent record until the next claim. If that is not acceptable, a reader whose peeked version is older than the version in `unixd`'s last answer takes the claim.

I did not verify that the CHANNEL topic lets `unixd` see `R`'s queue length (plan risk 5).

### 2.4 `SHUT_RD` of a stream: move it into the kernel socket (SC3)

**Today.** `shutdown(SHUT_RD)` on a socketpair or AF_UNIX stream is two writes to two objects: the flag on the event, then `PEER_SHUT_RD` on the peer's end (`fd.rs:791-794`, `unix.rs:1674`). On TCP it is the event flag only; netd is not told. Consequences:

- Killed between the two writes: the reader's holders see end-of-file and stop reading; the writer is never told and blocks when the buffer fills.
- Every blocking read of a pair end waits on two objects, and makes an event to do it even when nothing is shared.
- Poll has a second watch for it.
- `SHUT_WR` has the mirror problem: the kernel knows, but the mark for `poll` is each process's own (`fd.rs:137-138`, `socket.rs:283-284`), so another holder's `poll(POLLOUT)` does not report the write that would now fail.

**Target.** Shut state is the socket pair's, in the kernel. `socket_shutdown(socket, how)` gains READ: it shuts the **peer's** write side in the same take of the pair's locks that WRITE uses (Zircon's socket disposition does this). The reader's end then shows WRITE_CLOSED, which every read already waits for; the peer's writes fail as after its own shutdown. One new signal on an end, "this end's write side is shut", lets every holder's `poll` see it. libc: `SHUT_RD` of any stream description is that one call; `PEER_SHUT_RD`, the event watch in stream reads and stream `look`, the forced `share()` before a pair's read, and the per-process `shut_wr` marks go. The event keeps `SHUT_RD`/`SHUT_WR` only for channel-based sockets (AF_UNIX message sockets, UDP), which have no kernel shutdown.

- Removes: a two-object write, a wait object on every blocking pair read, an event per reading pair end, a poll watch, one user bit, two per-process marks.
- Breaks or changes: netd's write into a client end that shut read is refused. Today any refusal there resets the connection (`netd.rs:2376-2380`); it must discard instead (see question 2). `socket_shutdown` gains an argument (the epic's one ABI bump covers it).
- Risk: medium. Kernel hot path (`socket_shutdown` is on the quiet path), a new signal bit, census run required.
- Effort: medium (kernel small; libc read and poll paths in fd.rs, sig.rs, unix.rs, socket.rs, sockshim; netd).
- When: **after OQ6** (same kernel files) and after OQ4 (same libc read paths). Not before one-queue.
- Specs: KERNEL-V1-SPEC and S9-SPEC amendments (drafts in section 4). Needs the owner's permission.

### 2.5 tty read-ahead (SC4)

End of input on a terminal is the in-band byte 0x04. libc reads a chunk from the tty socket, hands out the part before the 0x04 and keeps the rest in a process-local buffer (`PENDING`, `libc/src/fd.rs:3260, 3284-3288, 3346-3351`). Those bytes have left the shared stream: a program started next, or another holder, never sees them, and no signal says they are there (hence the `changed(false)` call and the `pending` field in `Local`).

**Target.** A terminal read peeks (`socket_read` PEEK), finds the boundary, and reads exactly that many bytes. Nothing is held back. `PENDING`, `Local::pending` and the tell go.

- Cost: two calls for a terminal read. A terminal is not a hot path.
- Risk: low. Effort: small. After OQ4 (fd.rs).

### 2.6 The rest

- **consoled**: the tty socket is held by programs; the control channel by the shell (mode, size, foreground set, all calls; events pushed to the owner; `proto/src/console.rs`). Two holders with different authority. Ctrl-C delivers byte 0x03 on the socket and an event on the control channel; their order is not defined, and Unix's signal against `read` is not either. Keep.
- **Pipes, socketpair**: one kernel socket pair. After one-queue an AF_UNIX stream is the same. Not split.
- **AF_UNIX datagram, seqpacket, listener**: one channel; the bundle or the socket end rides in the message. Not split.
- **UDP**: one channel for datagrams, notices and the error bit. Not split. Observation only: a holder that got the socket in a bundle asks the stack for the connected peer once (`socket.rs:549-557`), so a later `connect` by another holder is not seen by its address-less sends. A cached copy of the stack's state, not a conduit split; not ticketed.
- **Files**: server connection (calls: size, sync, stat) plus the kernel File stream (bytes, offset, append). The state that must stay with the data is in the stream. Fuchsia's `fuchsia.io` plus `zx::stream` shape. Keep. I did not read fsd or memfsd.
- **`unixd` `R` and `T`**: `T` exists so that the claim's lifetime is an object's lifetime (a dead claimant releases). Keep.
- **poll/epoll**: a list of (object, mask). After one-queue and SC2 to SC4 a stream is one watch. libc's `Watchers`/`tell` path exists for state that no kernel signal shows; SC3 and SC4 remove two of its three uses on streams.
- **Bundles**: one channel of messages with their handles. Startup streams from the startup message are overwritten by the bundle before `main`; ordered, no race. Keep.
- **Driver rings** (`rt/src/ring.rs`, blk and net): shared memory plus a doorbell bit on the channel. Inherent to a shared-memory ring; not audited here.

## 3. Proposed tickets

All `kind: slice`, `epic: sockets` unless the owner prefers a later epic. Each brief points to `CONCURRENCY.md`. Ids are placeholders.

| Id | Area | What | blocked_by | Review | Complexity / risk |
|---|---|---|---|---|---|
| (note) | libc | **Change OQ7's text** per 2.3 points 1 to 5, and add SC2's scope to it | n/a | OQ7's own (raise to Fable: a changed protocol with a death window) | |
| SC1 | net | `Abort` and `SetOption` are calls; `setsockopt` returns the stack's status; netd's drain-before-choose removed; the rule "stream endpoint channel: calls only" in `proto::net` and `tests/wire.rs` | OQ5 | Opus | L / M |
| SC2 | libc | `unixd` flips the change bit on `R` in the commit; watchers bind `R`; `CHANGED_A/B` leave the event; name-waiting receives bind `R` when there is a record. **Only if not folded into OQ7** | OQ7 | Opus | M / M |
| SC3 | kernel | `socket_shutdown(socket, how)` with READ (shuts the peer's write side), the signal "this end's write side is shut"; libc stream `SHUT_RD`/`SHUT_WR` on it; `PEER_SHUT_RD`, the stream reads' event watch and forced share, the `shut_wr` marks deleted; netd discards after a client's `SHUT_RD`; SYSCALLS, INVARIANTS (K1-ORDER names it) | OQ6, OQ4 | **Fable**, census | M / H |
| SC4 | libc | Terminal reads peek then read to the boundary; `PENDING`, `Local::pending` and its tell deleted | OQ4 | Opus | L / L |

**Acceptance checks, written first**

- **SC1.** Suite: `setsockopt` on a stream whose stack refuses the option fails (must fail before: it reports 0). Suite: `SO_LINGER {1,0}` then `close` gives the peer an RST with the endpoint channel's queue full (must fail before). Host: `proto/tests/wire.rs` has replies for ops 17 and 18.
- **SC2 / OQ7.** Suite: a holder killed after `Commit` and before any later step; a poller in a second process wakes and sees the new state (must fail before: it sleeps). Host model (shuttle) of commit, repair and peek: a reader never installs a body with another version's handles; negative control: version not compared.
- **SC3.** Host (`ksys`): error order of `socket_shutdown` with `how`; after READ the peer's write is refused and the reader drains then ends. Shuttle: READ shutdown against a concurrent write, no byte accepted after the shutdown is visible to the writer. Suite: `shutdown(SHUT_RD)` by one holder ends a blocking read in another with one wait object (`debug_stat` count); a shutter killed right after the call leaves the peer's write failing (must fail before for the kill case). A Linux-host C test pins drain-then-EOF and EPIPE. Census run before the PR.
- **SC4.** `ctest`: a program reads up to the 0x04, exits, and the next program started on the same terminal reads the bytes typed after it (must fail before).

## 4. Draft spec amendments (not applied; each needs the owner's permission)

**S9-SPEC, "Amendment: a stream's endpoint channel carries calls only" (SC1)**

> It changes 8.2's table and item 15 of the amendment of 2026-12-20.
> 1. `Abort` (17) and `SetOption` (18) are calls, answered at once with a status. They stay idempotent.
> 2. A stream's endpoint channel carries calls from the client and their answers, and nothing else. The stack sends no message of its own on it.
> 3. `setsockopt` for an option the stack keeps fails with the stack's status.

**KERNEL-V1-SPEC, "Amendment: a socket end can shut its read side" (SC3)**

> It adds to sections 3.6 and 4.7.
> 1. `socket_shutdown(socket, how)`: `how` is WRITE (this end writes no more, as before), READ (the other end writes no more), or both. READ needs READ; WRITE needs WRITE. Each is irreversible and idempotent.
> 2. After READ, this end reads what is queued and then end of stream; the other end's writes are refused as after its own shutdown.
> 3. An end whose write side is shut, by either call, shows a signal for it to every holder.
> 4. The change and the pair's settle are one take of the pair's locks (K1-ORDER).

**S9-SPEC, "Amendment: `SHUT_RD` of a stream is the socket's" (SC3)**

> It changes item 2 of the amendment of 2026-12-20 (DSC3) and the `socketpair` line that sets a user bit on the peer's end.
> 1. `shutdown(SHUT_RD)` on a TCP stream, a `socketpair` or a connected AF_UNIX stream is `socket_shutdown` with READ. Every holder of either end sees it in the socket's signals. No user bit and no flag of the description event is used.
> 2. On a TCP stream the stack discards what arrives after it and keeps the connection. (Owner's choice, question 2.)
> 3. Message sockets are unchanged: their `SHUT_RD` and `SHUT_WR` are the description event's.

**S9-SPEC sixth amendment (OD465)**: if the owner accepts 2.3, item 2 gains "the queued message carries the record's version and state with its handles, so one read gives a consistent record", and the sentence "a holder that dies at any point loses nothing" gains the stated cost of point 5.

USER-VIEW-SPEC line 529 ("`O_NONBLOCK` and the read half's shut state are bits of one kernel event") would need the same change as S9 for streams.

## 5. Questions for the owner

1. **OQ7.** Accept that the parked message carries version and state with the handles (one read, one object), with the repair rule and its stated cost in 2.3? If not, the alternative is that every read of a record's handles takes the claim.
2. **TCP `SHUT_RD` (SC3).** After a client shuts read, should the stack discard arriving bytes and keep the connection (BSD), or keep today's behaviour (bytes pile up in the socket unread until the window closes, roughly Linux)? Discard is the simple one with a kernel shut-read. This decides whether SC3 covers TCP or only local streams.
3. **SC3 changes the frozen kernel spec** (one argument, one signal). Do it in the sockets epic under its single ABI bump, or leave `SHUT_RD` as it is? My recommendation is to do it, after OQ6.
4. **Where SC1, SC3 and SC4 go**: the sockets epic (they touch the same files and share its ABI bump) or a follow-on epic. SC2 belongs in OQ7 either way.
