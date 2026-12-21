---
id: SKT0
kind: slice
title: "The sockets epic (umbrella): a connection state lives on its kernel socket, accept is a call that takes a waiting connection, sockets are inherited, and AF_UNIX exists"
area: net
horizon: long
complexity: H
change_risk: H
epic: sockets
blocked_by: []
refs: [OD389, OD390, OD397, OD398, OD411, OD427, OD429, T100, T357, UV9, S9-SPEC, NET-SPEC, USER-VIEW-SPEC]
---

**Purpose.** What a TCP connection has been through (connected, failed, finished, reset) reaches a program as messages that the first reader eats and keeps in its own memory. So a second process holding the
same socket can wait for ever, and `accept` works only for the process that prepared for it. This epic moves that state onto kernel objects and into `netd`, where every holder sees it.

## The design in one page

| Today | After |
|---|---|
| CONNECTED, CONNECT_FAILED, PEER_FIN, RESET notices, read once | user bits on the socket: set by `netd`, levels, seen by every holder (IPK1) |
| Addresses, error, options cached in libc | `QUERY` to `netd`, which keeps the record until the last holder closes |
| Accepts posted in advance, ACCEPTED, ROOM, QUEUED, ACCEPT_STARVED | one bit "a connection waits" and a call `ACCEPT` that brings a fresh pair |
| libc decides on a lingering close | `netd` does, at the last close |
| A blocked socket call hears no signal and answers EAGAIN | it waits where every blocking call does and answers EINTR |

## Rules for every ticket

File and line references are to commit 1c1cfc87 (2026-12-20); find the named function if a line has moved.

- **Waits.** Every wait names the event that ends it. No sleep, poll, back-off, retry loop or timeout as the end of a wait
  (CONCURRENCY rules 1 to 4). No system call answers RETRY or a status that means "call again". A deadline exists only where the program
  gave one or the outside world is being waited for. A shortage is a plain failure (OD451): a kernel call never sleeps for room.
- **Performance antipatterns** (the owner's list, as in NR0; reviewers check each):
  - no scan of a whole class of objects, and no unbounded list walked on a per-call path;
  - no global atomic written, and no single-instance lock taken, on a per-call or per-event path;
  - no work, allocation or copy under a lock that grows with a size the caller chose: slice it, with a preemption point between slices;
  - no wake-all: wake only those who can now proceed;
  - no recursion over a structure a user shapes.
- **The client pays.** Memory made on a caller's behalf is charged to the caller's job.
- **Tests.** Write the acceptance test first and watch it fail. Logic goes on the host, syscall behaviour in the suite, and only what the
  machine alone shows in QEMU. Run no smoke, no soak and no full gate: CI does. A change that touches kernel locking runs the one
  lock-census boot `TESTING.md` rule 4 asks for.
- **Reviews.** Kernel and security tickets get a Fable review and their own PR; the rest get the default review.
- **Specs.** Only the amendments of 2026-12-20 that the owner approved for this epic (OD443). `SYSCALLS.md`,
  `INVARIANTS.md` and the ABI version change in the same PR as the code.

**`netd` never holds a call open** for something that may take long. A long wait is a signal bit the client waits on.
**One recorded exception** to "no wake-all": processes that share a listener (SKT2).

## Tickets

| Ticket | What | Blocked by |
|---|---|---|
| SKT1 | Connection state as bits, `QUERY`, connect as a call, linger in `netd`, libc's blocking in one place | — |
| SKT2 | `accept` as a call | SKT1 |
| SKT3 | TCP and UDP sockets cross `fork`, `exec` and `posix_spawn` | SKT2 |
| SKT4 | Buffer sizes, `sendmsg` and `recvmsg`, peek, `FIONREAD`, `F_SETPIPE_SZ`, atomic pipe writes | SKT1 |
| SKT5 | Connected UDP filtered in the stack; one copy less per datagram | SKT1 |
| SKT6 | A name for a local socket: a node in the file tree (OD434) | — |
| SKT7 | AF_UNIX stream, datagram and sequenced-packet sockets | SKT4, SKT6 |
| SKT8 | `SCM_RIGHTS` and `SO_PEERCRED` | SKT3, SKT7 |
| SKT9 | Ring doorbells on the channel's own bit | — |

**Place in the sequence:** after `ipc-kernel`, before `falloc`, so FA10 to FA13 convert the network code in its final shape.

**Spec amendments this epic needs:** S9-SPEC 4.4, 6, 8.2 to 8.5, 9.2 to 9.4; NET-SPEC 5.5 (the doorbell, and T357's correction) and 7.5; USER-VIEW-SPEC 8 and 15 (`/run`); S4-SPEC 7 (socket nodes). The owner approved them, with the sentences they change in specs this list does not name, and they are in the specs as amendments dated 2026-12-20 (OD443; the drafts are `docs/records/spec-drafts-2026-12-20.md`). Tickets build what they say.

**Done when** a pre-forked server's workers all accept from one listener, a child can finish its parent's connection, and no notice code for a stream's state is left.
