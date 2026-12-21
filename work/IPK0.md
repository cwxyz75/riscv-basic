---
id: IPK0
kind: slice
title: "The ipc-kernel epic (umbrella): a signal to the peer, sockets whose room is exact and paid for by their maker, vectors and peek, no system-wide cap on queued bytes, and a timed-out call that takes its request back"
area: ipc
horizon: long
complexity: H
change_risk: H
epic: ipc-kernel
blocked_by: []
refs: [OD387, OD388, OD397, OD406, OD425, OD429, OD430, OD431, T364, KERNEL-V1-SPEC, CONCURRENCY]
---

**Purpose.** The kernel half of the rationalization's sockets work: K1, K2 and K3 of `docs/records/ipc-libc-rationalization-2026-12-14.md`, with what the owner settled on
2026-12-20 (OD429 to OD431). It replaces T364. The `sockets` epic is its user and follows at once, before the freeze.

## The design in one page

| Piece | Rule |
|---|---|
| Peer signals | A holder may set and clear eight user bits on the other end of a channel or socket, and clear its own. A set is an edge even when the bit is up. |
| Socket room | Each end owns one page from its creation, paid by its maker. More pages are charged to the maker as data queues. Short of room always means "wait for the reader". |
| Capacity | A ceiling the holder sets, not a reservation. 64 KiB by default. One call moves at most 64 KiB whatever the capacity. |
| The cap | RAM / 32 for all queued bytes goes. It is one global counter written by every send, read, post and bind, and it let one program's data refuse another's. |
| Timed-out calls | If the server has not read the request, it is taken back with its handles, and the caller is told so. |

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

## Tickets

| Ticket | What | Blocked by |
|---|---|---|
| IPK1 | `object_signal_peer`, the SIGNAL_PEER right, user bits on channel and socket ends | — |
| IPK2 | Socket data in pages: the reserved page, exact WRITABLE, settable capacity, the all-or-nothing write | — |
| IPK3 | `socket_readv`, `socket_writev`, peeking, the SOCKET topic with byte counts | IPK2 |
| IPK4 | The cap goes: true sizes charged to jobs, port teardown in slices, a bound on one wake | IPK2 |
| IPK5 | A call that times out, or whose caller is killed, takes back an unread request | — |

**Place in the sequence:** after `descriptors`, right before `sockets`.

**Spec amendments this epic needs:** KERNEL-V1-SPEC 2.5 (the queued-bytes row goes) and 4.7 (what a socket charges), its call section (timeouts), and the list of calls. The owner approved them, with the sentences they change in specs this list does not name, and they are in the specs as amendments dated 2026-12-20 (OD443; the drafts are `docs/records/spec-drafts-2026-12-20.md`). Tickets build what they say.
**ABI:** a major version, since WRITABLE's meaning, a timeout's effect and default rights change.

**Done when** no kernel path reads or writes a system-wide count of queued bytes, and a socket write is never refused for a quota while the socket is empty.
