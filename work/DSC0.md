---
id: DSC0
kind: slice
title: "The descriptors epic (umbrella): any open descriptor can be passed to a child or a started program, shares its state as on Linux, and closes on exec when asked"
area: libc
horizon: long
complexity: H
change_risk: M
epic: descriptors
blocked_by: []
refs: [OD389, OD399, OD428, T136, T147, DL1, USER-VIEW-SPEC, S4-SPEC]
---

**Purpose.** Unix programs expect every descriptor to cross `fork`, `exec` and `posix_spawn` unless it is marked close-on-exec. Here `fork` drops sockets,
started programs get the three standard streams only, close-on-exec is ignored, and flags are each process's own.

## The design in one page

- **One bundle.** A started program's descriptors travel as **one extra handle**: a channel holding records and handles. The shell and the launcher forward it unread,
  so they need no new trust and no larger limits. Only the two programs read it.
- **A record per description**, not per descriptor: kind, flags, what the kind needs, its handles, and the descriptor numbers that share it.
- **Shared flags** (`O_NONBLOCK`, `SHUT_RD`) are user bits on one kernel event per description, made when a description first crosses to another process. The kernel counts its
  holders, and nothing is mapped. A file's offset and append flag are already in its stream (STR1).
- **Close-on-exec** is a bit of the table's cell, so `dup` clears it and two descriptors of one description differ.
- **`exec` still starts a second process here.** The waiting one lets go of everything first. A true `exec` with the same PID needs the process server (SGN9).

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
| DSC1 | Close-on-exec everywhere, `pipe2`, `dup3`, and an `exec` that lets go of what it holds | — |
| DSC2 | The bundle: files, pipes, standard streams, eventfd, timerfd, signalfd and epoll reach a started program | DSC1 |
| DSC3 | Status flags shared between processes | DSC2 |
| DSC4 | Kernel: `vmo_seal` with Linux's four seals | — |
| DSC5 | `pidfd_open`, `waitid(P_PIDFD)`, `memfd_create` | DSC2, DSC4 |

**Place in the sequence:** after `streams` (a file's record is its stream), before `sockets`, which adds its own kinds to the bundle.

**Spec amendments this epic needs:** S4-SPEC (the spawn request's bundle and the `Descriptors` startup role), USER-VIEW-SPEC (what a started program inherits), The owner approved them, with the sentences they change in specs this list does not name, and they are in the specs as amendments dated 2026-12-20 (OD443; the drafts are `docs/records/spec-drafts-2026-12-20.md`). Tickets build what they say.
KERNEL-V1-SPEC (seals).

**Done when** a program started with ten open descriptors of every kind uses them all, and one marked close-on-exec is gone.
