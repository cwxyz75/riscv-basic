# Rationalizing kernel IPC and the libc POSIX layer

*Record of 2026-12-14.* A proposal written with the owner after the libc-scale and server-io epics, then reviewed and settled the same day: the owner's answers are OD387 to OD399 in `docs/records/decisions.md`. It is the basis of the plan that follows; the work itself is in `work/`. Copied from the working document as it stood when the decisions were taken.

## Summary

The kernel's IPC objects are the right ones; what is wrong is where POSIX state lives. Today libc holds connection state, descriptor flags and signal state in its own memory, so it cannot survive `fork`, `exec` or descriptor passing, and every subsystem rebuilds waiting on its own. The proposal moves that state into kernel objects and servers, adds three small kernel mechanisms (all additive, landing before the v1 freeze), and rebuilds the libc descriptor layer around one rule: **a descriptor is a set of handles plus a small record that can be copied to another process.**

This builds on what is already queued: the epoll epic (EPL1 to EPL3: epoll, a cached port per thread, eventfd, timerfd, signalfd), LSC5 (a per-process port for children and signals), SIG4 (asynchronous signals over exception channels and a process server) and UV9 (AF\_UNIX). It does not repeat them.

## Principles

1. **libc is a cache, never the owner.** Any state that POSIX says is shared by the descriptors of one open file description, or survives `fork` and `exec`, lives in a kernel object, in a shared page the description owns, or in the server behind it.
2. **Signals tell the truth.** A WRITABLE end accepts a write now; a READABLE end yields bytes or an end-of-stream now. Nothing in userspace or in a server retries on a timer because a signal lied.
3. **One object per thing that changes.** A connection's data and its state change together, so a reader sees them on one object, in one look. No second channel whose messages have to be merged in order.
4. **Kernel changes are mechanisms, not POSIX.** They are general, additive and few (KERNEL-V1-SPEC 9: "may only add to the system library", with a decision). POSIX semantics are built in libc and the servers.
5. **Transports are reliable, so protocols are simple.** A request on a channel is answered or the peer is gone. No halfway retries or late-reply tables on top of `channel_call`.

## Diagnosis

Five root causes explain most of the oddities. Each symptom below is in the code today.

| Root cause | Symptoms today | Where |
| --- | --- | --- |
| **A connection's state is split across two objects and rebuilt in libc.** Bytes go on a kernel socket; connected, FIN and reset go as notices on a control channel. | `Stream`'s `Notes`, its relay event and `told` bits; the PEER\_FIN-before-shutdown ordering rule; sockets dropped from a `fork` child; no socket passing to a child | `rt/src/net.rs` `Stream`; `libc/src/fd.rs` `forget_sockets` |
| **WRITABLE does not account for quota.** A socket write can fail with QUOTA or NO\_MEMORY while WRITABLE is up. | `netd` retries on a 20 to 500 ms timer; `Stream::write` naps 2 ms in a loop | `init/src/bin/netd.rs` pump; `rt/src/net.rs` `write` |
| **Each subsystem builds its own wait.** | `poll` makes a port per pass with a 1 s cap; `wait_known` makes a port per wait; `sig::wait_any` is another | being fixed by EPL1 and LSC5 |
| **The service protocol has its own reliability layer.** | `call_with` resends at half the deadline; `netd` keeps 16 ids per connection; 16 late-reply slots, one overwritten when full, whose reply then stays queued | `rt/src/net.rs` `call_with`, `expect_late` |
| **Descriptor state lives in one process's memory.** | `O_NONBLOCK` is a libc atomic, not shared with a `fork` child as POSIX requires; `open` ignores `O_CLOEXEC`, so every descriptor leaks into children; the listener's posted accepts belong to one process, so pre-forked servers cannot share a listening socket | `libc/src/socket.rs` `SockObj`; `libc/src/psync.rs` (the `shm_open` note) |

The kernel socket itself, ports, channels with `channel_call`, futexes (with PI and shared forms), timers and exception channels are sound and stay as they are.

## Kernel: three additive mechanisms

Three groups of new calls remove the root causes on the kernel side. None changes an existing call's meaning, so the ABI gets a minor bump. They land before the v1 freeze, each with a recorded decision and a Fable review.

### K1. Peer user signals on channel and socket ends

`object_signal_peer(handle, clear, set)`: set or clear bits USER\_0 to USER\_7 on the **peer** of a channel or socket end. A new right, SIGNAL\_PEER, is in the default rights of both kinds. The bits are ordinary signals: `object_wait`, ports and EDGE bindings see them, and `object_signals` reads them together with READABLE and PEER\_CLOSED in one look.

- **What it replaces:** the control-channel notices for connection state, the relay event in `Stream`, and the separate event object that EPL2's eventfd pairs with its counter page.
- **Ordering:** a bit set before `socket_shutdown` or before a close is visible no later than the PEER\_CLOSED or WRITE\_CLOSED it precedes, because both are changes to one object under its lock. That turns today's "PEER\_FIN goes first" convention into a kernel guarantee.
- **Precedent:** Zircon's `zx_object_signal_peer` with `ZX_USER_SIGNAL_0..7`.
- **Rings.** Once K1 lands, a ring's doorbell is the channel's own signal bit rather than a separate event, so one object carries both the doorbell and the peer's death. OD380 gets a dated amendment saying so.

### K2. Sized sockets that charge their capacity

`socket_create_sized(job, flags, capacity0, capacity1)`: a socket pair whose ends have a fixed inbound capacity (4 KiB to 64 KiB, rounded to a page). **The capacity is charged to the job when the socket is made**, not byte by byte as data is queued. `socket_set_capacity(handle, bytes)` changes an end's own inbound capacity, charging or crediting the difference; shrinking below what is queued is BAD\_STATE.

- **Effect:** a write to a sized socket never fails with QUOTA or NO\_MEMORY. It fits or it is SHOULD\_WAIT, so WRITABLE is exact and both retry loops go.
- **POSIX:** `SO_RCVBUF` sets the real receive buffer. Pipes get Linux's 64 KiB default and `F_SETPIPE_SZ` works.
- **Cost:** an idle socket pins its capacity. A program with 100 idle 64 KiB pipes pins 12.5 MiB of quota where today it pins nothing. The defaults in section 5 keep this bounded; the old `socket_create` stays for callers that want occupancy charging.

### K3. Peek, vectors and a SOCKET info topic

- `socket_read` and `socket_write` take an iovec form (`socket_readv`, `socket_writev`), so `readv`, `writev`, `sendmsg` and `recvmsg` do not stage into a temporary buffer.
- A PEEK flag on `socket_readv`: copy without taking (`MSG_PEEK`).
- `object_get_info` topic SOCKET: bytes queued at this end, bytes queued at the peer, both capacities, and the shutdown state. This gives `FIONREAD`, `SIOCOUTQ` and `SO_RCVBUF` reads directly, and lets `netd` see how full the client's buffer is, which S9-SPEC 4.1 lists as open problem 2.

### Not proposed

- **Datagram sockets in the kernel.** Channels already carry framed messages with handles, so `SOCK_DGRAM` and `SOCK_SEQPACKET` over AF\_UNIX are channels.
- **Kernel signals (POSIX).** SIG4's design (a signal thread over exception channels, `thread_suspend` and `thread_read_state`) needs no kernel change and is the right one.
- **Handles carried in a byte stream.** `SCM_RIGHTS` on AF\_UNIX streams is built in libc (section 7).

## libc: one descriptor model

Every descriptor points to an **open file description** (LSC2 already counts them). The change is what a description is made of: **handles, plus a record that can be copied**, plus a libc-local cache that can always be rebuilt from those two.

### The transfer form

Each kind of description defines one serialisable form: its handles and a few bytes of record. One routine moves that form, and `fork`, `exec`, `posix_spawn` and `SCM_RIGHTS` all use it.

| Kind | Handles | Record |
| --- | --- | --- |
| File | the file's channel (and VMO for `mmap`) | the server's file id; the offset lives in the shared description page below |
| Pipe, standard stream | socket end | none |
| TCP stream | socket end, control channel | none: state is in the socket's user signals (K1) |
| TCP listener | listener channel | port, options |
| UDP | endpoint channel | bound address, connected peer |
| AF\_UNIX stream | socket end, side channel for rights | peer credentials |
| AF\_UNIX datagram or seqpacket | channel end | peer credentials |
| epoll | port | the interest list (fd, events, data), re-bound in the receiver |
| eventfd, timerfd, signalfd | as EPL2 defines them | as EPL2 defines them |

### State that POSIX shares

The status flags (`O_NONBLOCK`, `O_APPEND`) and a file's offset belong to the description, which a `fork` child shares with its parent. They go in a **description page**: a small shared VMO per description, mapped by every process that holds the description and updated with atomics. A description that never crosses a process boundary never makes one. File offsets already have a shared slot; this extends it to every kind.

The close-on-exec flag belongs to the descriptor, not the description. It is honoured: `O_CLOEXEC`, `FD_CLOEXEC`, `SOCK_CLOEXEC`, `pipe2`, `accept4` and `dup3` set it, and `exec` and `posix_spawn` skip those descriptors. Today they are all inherited.

### Readiness from one table

Each kind maps its handles' signals to POSIX events in one table, used by `poll`, `select` and epoll alike. EPL1 builds the engine; the table is the contract:

- **POLLIN:** READABLE, or PEER\_CLOSED, or WRITE\_CLOSED (end of stream is readable).
- **POLLOUT:** WRITABLE, exact on a sized socket (K2).
- **POLLHUP and POLLRDHUP:** PEER\_CLOSED; WRITE\_CLOSED for RDHUP.
- **POLLERR:** the RESET user bit (K1), or a pending `SO_ERROR`.
- **Regular files:** always readable and writable, as POSIX specifies.

### One waiter per thread

The port that EPL1 caches per thread is the only way any libc call waits on more than one object. Blocking `connect`, `accept`, `recv`, `waitpid` and `sigsuspend` bind what they need to it plus the signal port (LSC5) and wait once. `rt::net`'s `wait_known` and its per-wait port go.

## Files: a kernel stream over the file's VMO

A file's writes take one path whatever the offset: a kernel **stream** object over the file's VMO, copied from Fuchsia's `zx_stream`, with six additions. Today a write inside the file's size is a system call on the VMO, while a write past the end, an `O_APPEND` write and a truncate are messages to fsd (SIO4, OD383). The messages fail in ways the system call cannot: the server is gone, a timeout leaves the outcome unknown, `MAX_IO` makes the write short, and they hit queue quota. So a write's failures depend on where the file ends, which no real OS does.

### What is copied from Fuchsia

- **The stream.** A stream holds a VMO, a seek offset and a mode (read, write, append) fixed when it is made, with `stream_readv`, `stream_writev` and `stream_seek`. fsd makes one at open, from the open flags, and hands it to libc. `dup` and `fork` pass the same stream, so the offset is shared as POSIX requires. That removes the shared-offset page and its robust mutex. (Fuchsia's pages do not say outright that duplicates share the offset; confirm it in the source.)
- **Content size.** A byte-precise length the kernel keeps beside the VMO's page size. An append write moves the offset to it atomically, a write past the end grows it and zero-fills any gap, and a seek from the end measures from it. `ftruncate` becomes a system call that sets it.
- **A VMO that never needs resizing.** The file's pager VMO is made as large as a file may be (Fuchsia's `ZX_VMO_UNBOUNDED`), so growth is a change to the content size and no resize call.
- **POSIX-shaped errors.** A write that does not fully fit is short. Only a write of zero bytes fails, with `FILE_BIG`, `OUT_OF_RANGE` or `NO_SPACE`, which become `EFBIG` and `ENOSPC`. A read past the end is short.
- **The pager, which we already have.** Our pager copies Zircon's (T317, OD249): READ requests, `pager_query_dirty`, `pager_writeback_begin` and `pager_writeback_done`, a WRITEBACK notice, and decommits that keep dirty pages. Reclaim already drops a clean file page first.

### What is added

1. **A dirty trap.** The first write to a clean page waits for fsd to acknowledge it (Fuchsia's `ZX_VMO_TRAP_DIRTY` and `OP_DIRTY`), a wait that can always be killed (PG1). fsd reserves disk blocks and acknowledges, or fails it with NO\_SPACE: a stream write is then short or `ENOSPC`, and a store through `mmap` gets `SIGBUS`, as POSIX says and as Linux's `page_mkwrite` does. Without it, an append that finds the disk full is found only at writeback, after `write()` succeeded, and the data is lost. fsd acknowledges ranges it already holds blocks for in advance, so the trap fires only for holes and growth.
2. **A dirty budget in fsd.** Nothing limits how many dirty pages build up today, so a writer faster than the disk fills memory and then fails on QUOTA or NO\_MEMORY. Each writer's own job limit caps what it leaves dirty (addition 5), and fsd also keeps a budget of dirty pages per filesystem, matched to the disk, holding back acknowledgements past it until writeback frees room. The writer waits for something certain to happen (CONCURRENCY rules 2 and 3), the policy stays in fsd, and the effect is Linux's `balance_dirty_pages` throttling.
3. **Zero pages past the content size.** A pager VMO today never reads as zeros on its own. A page a stream adds past the content size is zero-filled by the kernel, dirty and still trapped (Fuchsia's `DIRTY_RANGE_IS_ZERO`). A touch past the end through `mmap` is failed by fsd, so the program gets `SIGBUS`.
4. **An append lock on the VMO.** POSIX makes `O_APPEND` atomic across every open of the file. Two opens have two streams over one VMO, so reading and advancing the content size is locked on the VMO, not the stream. It is a new lock class, so it needs a design note under CONCURRENCY.md and a lock census run.
5. **The writer pays for what it dirties (D7).** A clean page is charged to fsd's job. When the dirty trap fires, the page's charge moves to the writing thread's job, and it moves back when the page is written back, shrunk away or decommitted. A writer at its limit waits for its own dirty pages to be written back, or fails with QUOTA if it has none. Pager pages become an exception to OD192 and INVARIANTS COW2.
6. **A zero-children signal (Q-LETGO).** fsd hands each client a reference to the file's VMO and keeps the VMO until the kernel signals that no reference or mapping is left, as Zircon's `ZX_VMO_ZERO_CHILDREN` does.

### Pages in memory

The VMO stands for the whole file, but only touched pages are present. Clean pages are reclaimed under memory pressure and fetched again from fsd. Dirty pages stay until fsd writes them back, on the WRITEBACK notice, its commit interval, `fsync` or `msync`, and are then clean and reclaimable. The dirty budget bounds how many can be outstanding.

### Who moves to streams

Four users move, and the rest stay as they are.

- **memfsd's files, first.** Each `/tmp` file is already a VMO of its own (T16), and boot-image files in `/bin`, `/etc` and `/home` are read-only children of the image VMO. memfsd still answers the data-VMO request with NOT\_SUPPORTED, so every read and write of its files is a message capped at `MAX_IO`. A stream over the VMO a file already has needs no pager, so memfsd can come before fsd and try out the stream object before the dirty trap exists. It also covers `shm_open` and `sem_open`, which are files in `/tmp`.
- **Rust programs that bypass libc.** `cat`, `sh`, `basic`, `init`, `httpd` and others read through `rt::fs::File`, which always uses the message protocol, even for fsd files. The stream wrapper goes in `rt`, so libc and these programs share one path.
- **`rt::direct`, retired.** Its copy of the file size in a page the server shares, its loop on RETRY when a page is not yet supplied, and its fall-back to messages all go. The stream calls wait for the pager and retry inside the kernel, never answering RETRY (CONCURRENCY rule 1). `fstat`'s size, `lseek(SEEK_END)` and `ftruncate` become system calls on the stream.
- **/proc.** procd renders a file again for every read, so a read that takes several chunks can mix two renderings. procd renders each file once at open into a small VMO and hands out a read-only stream, so each open sees one consistent snapshot, as Linux's `seq_file` gives.
- **Unchanged.**
  - **Pipes, sockets and the console:** byte streams to a peer, not stored data, so they stay kernel sockets, as Fuchsia's pipes are.
  - **`/dev/null`, `/dev/zero` and `/dev/urandom`:** devices with no data behind them and little traffic.
  - **Directories:** `READDIR` stays a message, as in Fuchsia.
  - **The launcher:** already maps the executable's VMO.
  - **Rings, the block service and netd's buffers:** not files.

### What it removes and what it costs

- **Removed:** the two write paths, the `APPEND` and past-the-end write messages with their timeouts and unknown outcomes, the `MAX_IO` short writes, and the shared-offset page.
- **Unchanged:** `mmap` keeps the VMO, and a read stays one system call.
- **memfsd:** a stream over its ordinary VMO works with no pager, and running out is quota, which becomes `ENOSPC`.
- **Who pays:** the writer's job for the pages it dirties, fsd's job for clean cache (D7).
- **Kernel and specs:** a stream object, content size, the dirty trap with its moving charge, the zero-children signal and the per-VMO append lock land before the freeze (FZ1). SYSCALLS.md and the filesystem specs change, and the specs need the owner's approval. This belongs in the same epic plan as K1 to K3.

## Network sockets

The data path of S9-SPEC 4.4 stays: the client makes the socket pair, `netd` keeps the send and receive buffers and pumps bytes. What changes is where the connection's state is reported, who holds the accept queue, and the request protocol.

### A connection's state on its socket

`netd` reports state with user bits on the client's socket end (K1). The control channel carries only requests: connect, abort and option changes.

| Bit | Set by `netd` when | The client sees |
| --- | --- | --- |
| USER\_0 CONNECTED | the handshake completes | `connect` returns; POLLOUT |
| USER\_1 FAILED | the connect fails; the error code is in the SOCKET info topic's record word | `connect` fails; POLLERR and `SO_ERROR` |
| USER\_2 FIN | every byte before the peer's FIN is written, just before `socket_shutdown` | `read` returns 0 |
| USER\_3 RESET | a reset or a retransmission give-up, just before `netd` closes its end | `read` fails with `ECONNRESET`; POLLERR |

A reader that sees PEER\_CLOSED or WRITE\_CLOSED reads FIN and RESET in the same `object_signals` result. The `Notes` struct, its event and the merging of notices go. Because a TCP descriptor is now two handles and no private state, it is inherited by a `fork` child, passed to `exec`, and sent with `SCM_RIGHTS` like any other descriptor. `forget_sockets` goes.

### The accept queue belongs to the stack

Today the client posts up to 16 accepts, each with a fresh channel and socket pair, and keeps its own halves in a private table keyed by cookie. Only the process that posted can accept, and a failed re-post shrinks the backlog without telling anyone.

- **`netd` holds the queue.** Established connections wait in `netd` up to `backlog` (default `SOMAXCONN` 4096, clamped by the account's reservation, S9-SPEC 6). Their send and receive buffers are charged to the listener's account, as they are now.
- **`accept` posts on demand.** It sends one pair with **all four handles**, and the stack answers with the client's halves in the reply. Any process holding the listener can accept, so pre-forked servers work. A nonblocking `accept` keeps one post outstanding.
- **Failures are visible.** A refused post (quota, a bad handle) is the error of that `accept` (`ENOBUFS` or `EMFILE`), never a silent loss.

### The request protocol

- **No halfway retry.** `call_with` waits once for the whole deadline. A reply comes, or `netd` is gone (PEER\_CLOSED) and every connection is reset anyway (S9-SPEC 5.11). The late-reply table and `netd`'s 16-id memory go, once nothing resends (OD379).
- **Every blocking request has the caller's deadline**, which for a socket call is its `SO_SNDTIMEO` or `SO_RCVTIMEO`, or none. A request that `netd` cannot answer at once is answered later by a reply, not polled.

### Buffers, options and UDP

- **Sized sockets (K2)** with these defaults: TCP 64 KiB receive, 16 KiB send; pipes 64 KiB. `SO_RCVBUF` and `SO_SNDBUF` set the kernel capacity and the stack's buffer together, and `getsockopt` reports the effective sizes, never 0.
- **Connected UDP is filtered in the stack**: `connect` on a datagram socket is a request, so other senders' datagrams are never queued or charged.
- **Errors as Linux reports them**: a blocking `connect` that hits its timeout is `EINPROGRESS`; `MSG_PEEK` and `FIONREAD` work on streams (K3) and on datagrams (the next message's size).
- **AF\_INET6 answers `EAFNOSUPPORT`** cleanly, and `getaddrinfo` with `AI_ADDRCONFIG` returns no IPv6 results, so programs that try IPv6 first fall back. IPv6 itself is out of scope here.

## Signals

SIG4 is the right design and should be un-deferred: after sockets, signals are where unmodified software breaks most. It needs no kernel change. Today a signal is a byte on a channel, read only when the program waits or calls libc, so a CPU loop never sees `SIGINT` or `SIGALRM`, `SIGCHLD` does not exist, and a `SIGSEGV` handler never runs.

What breaks without it: `alarm`-based timeouts, Ctrl-C in a compute loop, servers that reap children on `SIGCHLD`, and every runtime that uses fault handlers (garbage collectors, JITs, guard pages, `mprotect` write barriers).

Three refinements to SIG4 as written:

1. **Delivery respects libc's own critical sections.** Each thread's control block has an "inside libc" depth. The signal thread suspends a target, and if the depth is non-zero it sets a pending flag and resumes it; the thread runs the handler itself when the depth returns to 0. This keeps `malloc`, stdio and the descriptor table safe from a handler that calls them, which real programs do even though POSIX forbids it.
2. **The signal port is the per-thread waiter's.** A blocked call is woken through the port it already waits on (LSC5 and EPL1), so `EINTR` and `SA_RESTART` have one implementation.
3. **Fault signals come first.** Synchronous `SIGSEGV`, `SIGBUS`, `SIGILL` and `SIGFPE` from the exception channel are the smallest piece and unblock the most runtimes. They need no process server, so they can land before SIG4's part 1 (identity), which waits on decision Q-UV5.

## Missing POSIX interfaces

With the descriptor model and K1 to K3 in place, most missing IPC interfaces are thin. Sorted by how much existing software needs them.

| Interface | Built over | Needs | Who uses it |
| --- | --- | --- | --- |
| `socketpair(AF_UNIX, SOCK_STREAM)` | a sized socket pair and a side channel pair | K2 | test harnesses, `subprocess` pipes, event loops' wake-up pairs |
| `sendmsg`, `recvmsg`, `readv`, `writev` | `socket_readv`, `socket_writev`; channel writes for datagrams | K3 | nearly every network program |
| AF\_UNIX bound to a path | `bind` registers a name in the registry under `/run`, served by a listener channel; `connect` sends a fresh pair through it | UV9, Q-UV6 | D-Bus, X11, tmux, PostgreSQL and MySQL local connections, `ssh-agent` |
| `SCM_RIGHTS` | transfer forms on the side channel, each tagged with the stream offset it was sent at (the description page's write count); `recvmsg` hands them over when it reads that byte | the transfer form | privilege separation, `systemd` and `nginx` socket hand-over |
| `SCM_CREDENTIALS`, `SO_PEERCRED` | the peer's identity from the process server, carried in the connect | SIG4 part 1 | D-Bus, `polkit`-style checks |
| `pidfd_open`, `waitid(P_PIDFD)` | a process handle as a descriptor; TERMINATED is POLLIN | nothing new | modern process supervisors, Python's `asyncio` child watcher |
| `memfd_create`, `ftruncate`, `F_ADD_SEALS` | an anonymous VMO as a descriptor; `vmo_set_size` | nothing new | Wayland, browsers, JITs |
| `shm_open` | a VMO namespace at `/dev/shm` served by a memory-only server, not files in `/tmp` | a small server | anything using POSIX shared memory |
| `F_SETPIPE_SZ`, `FIONREAD`, `MSG_PEEK` | `socket_set_capacity`, the SOCKET topic, PEEK | K2, K3 | shells, `ssh`, protocol sniffing |
| SysV `shmget`, `semget` | the `/dev/shm` server with integer keys; semaphores on shared futexes | the same server | older PostgreSQL, X's MIT-SHM |
| POSIX `mq_*` | a queue server over channels | a small server | rare; last |

`eventfd`, `timerfd`, `signalfd` and epoll are EPL1 to EPL3 and not repeated here.

## Sequencing

Five phases after the epoll epic. Phases 1, 2 and 3 can run side by side; phase 4 needs phases 1 and 2. The kernel slices of phases 2 and 3, CALL1 and lifting the fork-children limit all land before the freeze (FZ1), and so does phase 5.

1. **libc only, no spec change.** Honour close-on-exec; the description page for shared status flags and offsets; the transfer form for files, pipes and epoll across `fork`, `exec` and `posix_spawn`; `pidfd_open`, `memfd_create`; drop the halfway retry (OD379); fix the four older defects of Q-LIBCWAIT (\`waitpid\`'s one lock, \`poll\`'s 1 s cap, \`stream\_write\`'s naps, pipes always ready), checking each against what the epoll epic built.
2. **The kernel mechanisms.** K1, K2 and K3 as one kernel slice with its own decision, Fable review and SYSCALLS.md entries; minor ABI bump. Lifting the fork-children limit (INVARIANTS COW3) is a kernel slice of its own here.
3. **Files on streams.** The stream object, content size, the dirty trap with the writer's moving charge, the zero-children signal and the per-VMO append lock as a second kernel slice with its own decision, Fable review and lock census; then memfsd hands out streams, which needs no pager; then the stream wrapper in rt, shared by libc and the Rust programs; then fsd with the dirty trap and its dirty budget; then procd's snapshots. libc drops the APPEND and past-the-end messages and the shared-offset page.
4. **Sockets rebuilt.** `netd` and `rt::net` move to user bits and sized sockets; the stack-held accept queue; TCP and UDP descriptors join the transfer form; `socketpair`, `sendmsg` and `recvmsg`; then AF\_UNIX with `SCM_RIGHTS` (UV9).
5. **Signals.** SIG4 before the freeze, fault signals first: the process server with global PIDs and a view scoped to the caller's job subtree; the libc sleep lock goes.

## Spec impact

These specs and references change. Each epic's plan lists the sections it amends, and the owner's approval of that plan is the permission for exactly those sections.

| Spec | What changes |
| --- | --- |
| SYSCALLS.md (reference) | K1 to K3: new calls, the SIGNAL\_PEER right, the SOCKET topic; `channel_call` stamps call ids, drops a marked reply nobody waits for, withdraws an unread request and resumes an interrupted one (D3, OD379) |
| SYSCALLS.md (reference), files | the stream object and its calls; content size; the dirty trap; zero pages past the content size on a pager VMO; a pager VMO that never needs resizing |
| S4-SPEC 7 (the file protocol) | open hands out a stream; the APPEND and past-the-end write messages go; truncate is a system call |
| FS-SPEC F5 | who pays for file pages a stream adds, and the dirty budget (D7) |
| KERNEL-V1-SPEC 9 | nothing in the text: the kernel additions land before the freeze, and the freeze review covers them |
| S9-SPEC 4.4, 6 and 8 | connection state as user bits instead of notices; the accept queue in `netd`; posts on demand; capacity charging |
| NET-SPEC 7.5, OD189 | no automatic halfway resend in the client (OD379 amends OD189); the amendments need the owner |
| S9-SPEC 9.3 | `FD_SETSIZE` goes from 256 to 1024, and `select` accepts `n` up to the soft descriptor limit (D6) |
| USER-VIEW-SPEC 15 | AF\_UNIX built now (Q-UV6) |
| INVARIANTS.md (reference), OD192 | pager pages are an exception to COW2 (a dirty page's charge moves to its writer and back, D7); COW3 no longer caps live fork children; zero pages past a pager VMO's content size |
| CONCURRENCY.md rule 3 (reference) | a wait for a pager is met by a priority ceiling (fsd and blkd at 21 or above), not inheritance (Q-PAGERPRIO) |
| OD380 | once K1 lands, a ring's doorbell is the channel's own signal bit, not an event |
| USER-VIEW-SPEC 15 (Q5), S11-PROCSRV | PIDs are global, from the process server, and a caller sees only those in its own job subtree |

## Decisions

The owner settled every open question on 2026-12-14, so the plan can be written. Each answer still needs its own entry in `docs/records/decisions.md` and its question item closed. The sections under the table give the reasoning.

| Question | Decision | What other systems do |
| --- | --- | --- |
| Kernel work and the freeze | K1 to K3, the stream slice, CALL1, lifting the fork-children limit and SIG4 all land before FZ1 | A freeze certifies the contracts that ship; changing them straight after needs another review |
| Spec amendments | Permission per epic: each epic's plan lists the spec sections it amends, and approving the plan approves those | Not applicable |
| D1. Socket capacity | Charge capacity when the socket is made, commit pages as data arrives; raise the IPC allowance to megabytes, tied to RAM | Linux bounds each socket by its buffer and the total by `tcp_mem` |
| D2. Inheriting sockets | Sockets cross `fork`, `exec` and `posix_spawn` like any descriptor, unless close-on-exec | Every Unix |
| D3. The retry protocol | OD379: a call has one outcome; local clients stop resending | QNX and Zircon tie a reply to its waiting caller |
| D4. Backlog | `listen` honours its backlog up to `SOMAXCONN` 4096, held in `netd` | Linux's default since 5.4 |
| D5. Signals | SIG4 runs as the plan's last phase, before the freeze, fault signals first | Every Unix delivers asynchronously; Fuchsia's Linux layer does it in user space as SIG4 will |
| PIDs (Q-UV5) | Global numbers from the process server; a caller sees and signals only PIDs in its own job subtree | Linux PID namespaces, FreeBSD jails |
| D6. `FD_SETSIZE` (Q-FDSET) | 1024; `select` accepts `n` up to the soft descriptor limit; S9-SPEC's 256 amended to what OD373 built | glibc, musl, the BSDs and macOS use 1024 |
| D7. Who pays for file pages | The writer's job pays for the pages it dirties; clean cache stays with fsd | Linux charges file pages to a memory cgroup and throttles its dirtying |
| Pager priority (Q-PAGERPRIO) | A priority ceiling: fsd and blkd run at 21 or above; CONCURRENCY rule 3 is narrowed to allow it | Linux and Zircon lend nothing to a page-in |
| Let-go file VMOs (Q-LETGO) | A zero-children signal: fsd keeps a file's VMO until no client reference or mapping is left | Zircon's `ZX_VMO_ZERO_CHILDREN` |
| Ring doorbells (OD380) | OD380 is amended once K1 lands: a ring's doorbell becomes the channel's own signal bit | Zircon's `object_signal_peer` on an eventpair |
| AF\_UNIX (Q-UV6) | Built in the sockets phase, with paths under `/run` through the registry | Expected by D-Bus, X and most daemons |
| Close-on-exec | Fixed in phase 1, in libc | Every Unix honours `O_CLOEXEC` and `FD_CLOEXEC` |
| libc sleep lock (Q-LIBCWAIT 1) | Kept until SIG4, which removes the reason for it | A Unix kernel has no per-process lock on the sleep path |
| Older libc defects (Q-LIBCWAIT 2) | Fixed in the libc phase | Not applicable |
| Fork children (Q-LIBCWAIT 3) | The limit of about 63 live children is lifted in the kernel before FZ1 | No Unix limits live children but by `RLIMIT_NPROC` |

### D1. Charge capacity, commit lazily

The charge is accounting, not memory. The kernel takes the capacity from the job's allowance at creation, commits a page only when a write needs it, and frees it when the reader drains it. An idle 64 KiB pipe then uses no RAM, only 64 KiB of allowance. That gives an exact WRITABLE without pinning memory.

The allowance has to grow for this to work. 192 KiB covers three 64 KiB pipes; no real OS has a limit that small. Tie it to RAM, as T79 already proposes. The alternative, keeping per-byte charging plus a job-wide "quota free" signal, would have to raise WRITABLE on every socket of the job at once, which is a larger and costlier kernel change.

### D2. Inherit sockets

Yes. Unmodified software relies on it constantly:

- PostgreSQL's postmaster accepts and then forks a backend per connection.
- `inetd`, `tcpserver` and socket activation hand a connected socket to a child as its standard input.
- Pre-forked servers (Apache's prefork, `gunicorn`) share one listening socket among children.

All of these fail today.

### D3. Decided as OD379: a call has one outcome

OD379 (owner, 2026-12-14) answers Q-CALLABANDON. A `channel_call` either did not happen or has one outcome, as a local system call does. CALL1 builds it, before the freeze (FZ1).

- **Stamped ids.** The kernel stamps each call's id from a counter per end, with a reserved bit, so a reply cannot reach the wrong caller.
- **Marked replies.** A server marks its replies. A marked reply that no caller waits for is dropped, handles closed. A plain write of a stamped id is refused, so a relay that passes ids through fails loudly.
- **Interrupted calls.** An interrupted call can be resumed without being sent again; a thread keeps up to four. A request the server has not read is withdrawn, so `EINTR` means nothing happened.
- **Telling the server.** A server that replies too late is told so. State a server grants comes back as a handle in the reply, so a dropped reply releases it.
- **No client resends.** Local clients stop resending, which amends OD189; a timeout still means the outcome is unknown. The spec amendments still need the owner. One-shot reply rights were not chosen.

This removes the late-reply drain in `rt::net`, and the suite tests that read a late reply after a timeout are rewritten.

### D4. Backlog 4096

`netd` holds established connections up to the backlog the program asked for, at most 4096. A queued connection costs only its state plus any data that arrives before `accept`. Its buffers are allocated on demand, charged to the listener's account and bounded by its reservation. When the queue is full, new SYNs are dropped, as Linux does, and the peer retries them. The program posts a socket pair only when it calls `accept`.

### D5. Signals before the freeze

SIG4 runs as the plan's last phase, before the freeze (FZ1), with fault signals first. It needs no kernel change: a signal thread suspends the target, pushes a frame and resumes it at the handler, as Fuchsia's Linux layer does.

### D6. `FD_SETSIZE` is 1024, not much larger

`FD_SETSIZE` is part of the ABI. The size of `fd_set` is compiled into every program and every library that passes one, and software sizes its own arrays by it. A much larger value would not help: programs that need many descriptors use `poll` or epoll, and a bigger `fd_set` costs every `select` caller a larger copy and scan.

What real systems do past 1024 is let the caller pass a bigger bitmap. Linux's `select` reads `n` bits from the caller's memory, and macOS has `_DARWIN_UNLIMITED_SELECT`. Recommend the same:

- `FD_SETSIZE` 1024 in `<sys/select.h>`, as EPL1 already plans.
- `select` accepts `n` up to the soft `RLIMIT_NOFILE` and answers `EINVAL` above it, as Linux does.
- The soft limit stays 1024 and the hard limit 65536, as OD373 already sets them. That is Linux's pairing, chosen so that a program that never raises its limit can never pass `select` a descriptor it cannot hold.

This needs S9-SPEC 9.3 amended from 256 to 1024.

### Close-on-exec

I confirmed it in the code. `open` ignores `O_CLOEXEC`; `F_DUPFD_CLOEXEC` behaves like `F_DUPFD`; `F_SETFD` does nothing on sockets; `mkostemp` ignores its flags. Every child inherits every descriptor, which causes real bugs. A pipe's write end held by an unrelated child means the reader never sees end of file: the classic hang in `popen` and `subprocess` when several children run at once.

Fixed in phase 1, in libc only, with no spec change:

- A per-descriptor flag in the table. It belongs to the descriptor, not the description, so `dup` clears it.
- Set by `O_CLOEXEC`, `F_SETFD`, `F_DUPFD_CLOEXEC`, `SOCK_CLOEXEC`, `pipe2`, `accept4`, `dup3`, `epoll_create1` and the `EFD_`, `TFD_` and `SFD_` flags.
- `exec` and `posix_spawn` skip flagged descriptors; `fork` keeps them all.

### D7. The writer pays for the pages it dirties

KERNEL-V1-SPEC 4.7 charges a job for every byte it causes, and FS-SPEC F5 keeps the cache on fsd only until pager-backed VMOs allow per-client charging. The cost a writer causes is a page that cannot be reclaimed until it is written back, so that is what it pays for.

- **Clean pages** stay charged to fsd's job: the file cache, capped and dropped first by reclaim.
- **A page that goes dirty** moves its charge to the writer's job at the dirty trap, which knows the writing thread. A new page past the end is dirty from the start.
- **When it is written back**, shrunk away or decommitted, the charge moves back to fsd. The first job to dirty a page pays; a second writer pays nothing.
- **A writer at its limit** waits for fsd to write back that job's own dirty pages (rules 2 and 3), as Linux's per-cgroup throttling does. With nothing waiting to be written back, it fails with QUOTA (rule 4).
- **Cost:** a payer per dirty page, a job kept referenced until its dirty pages are gone, models and a lock census for the moving charge, and an exception to OD192 and INVARIANTS COW2 (a page never changes payer) for pager pages.

### Pager priority: a ceiling

A file read or write that misses a page waits on fsd's pager, and the wait lends no priority. fsd and blkd run at 21 or above, beyond what a launched program can reach (20), so no program's thread keeps them off a hart. Both are needed, because ring requests from fsd to blkd lend nothing (OD380). CONCURRENCY rule 3 is narrowed to allow a fixed priority here. A client above the ceiling, a root job's thread or one in the real-time band, is not covered, and low-priority readers are served at the ceiling.

### Let-go file VMOs: a zero-children signal

fsd hands each client a reference to a file's VMO and keeps the VMO until the kernel signals that no reference or mapping is left, as Zircon's `ZX_VMO_ZERO_CHILDREN` does. fsd never lets go of a VMO a client still holds, so a holder can no longer wait for ever on a pager with no handle. It is part of the stream kernel slice.

### PIDs: global, with a scoped view

The process server of SIG4 hands out numbers unique across the system. A caller sees, waits for and signals only the PIDs in its own job subtree, as Linux PID namespaces and FreeBSD jails do. SIG4's text recommended PIDs local to each session; this replaces it.

### Fork children: the limit goes before the freeze

A process cannot have more than about 63 live `fork` children: the 64th `fork` fails with `EAGAIN` at the 64-link copy-on-write limit (INVARIANTS COW3; read from the code, not confirmed by a boot). No Unix has such a limit, and `make -j64` would reach it. The copy-on-write tree is changed so that it does not cap live children, before FZ1. Its size is not known until it is designed.

### The libc sleep lock waits for SIG4

A libc call about to sleep takes the per-process lock over the list of sleeping threads, which lets a signal byte wake one; that breaks CONCURRENCY rule 7. Once SIG4's signal thread interrupts a sleeping thread directly, the list and its lock have no job left, so they go in the signals phase.
