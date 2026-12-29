---
id: SGN0
kind: slice
title: "The signals epic (umbrella): POSIX signals delivered at any moment, PIDs that mean the same everywhere, a true exec, terminal and job control, timers"
area: signals
horizon: long
complexity: H
change_risk: H
epic: signals
blocked_by: []
refs: [OD391, OD392, OD399, OD421, OD432, SIG2, SIG3, SIG4, S11-PROCSRV, T137, T149, T152, KERNEL-V1-SPEC, USER-VIEW-SPEC]
---

**Purpose.** SIG4, cut into tickets. Today a signal is a byte that a program notices when it next waits: a loop is never interrupted, a fault handler never runs, and a PID means something only to the shell that made it.

**One kernel change is needed, which SIG4 did not foresee.** `thread_write_state` works only on a thread stopped at its return to user code, and a suspended thread that is blocked in a call stops **inside** the call. SGN1 adds a suspend that stops only at the return. It comes before the freeze.

## The design in one page

- **Delivery is in user space.** A signal thread in the process interrupts the target, suspends it at its return to user code, writes a signal frame on its stack, points it at the handler and resumes it. Faults arrive on the process's exception channel.
- **A program pays only if it catches.** The signal thread starts at the first caught handler, `sigwait` or timer. Default and ignored signals are applied by the process server.
- **libc is never interrupted halfway.** Each public entry that takes a lock raises a depth in the thread's block. At depth over 0 the signal is marked pending and the thread delivers it itself on the way out.
- **One process server, `procd`'s new half,** owns PIDs, parents, groups, sessions and the controlling terminal. It knows a caller by the connection it was given, never by a number in a message.
- **Waiting is by event:** the server pushes child events; no `waitpid` is a call held open.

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
| SGN1 | Kernel: suspend a thread at its return to user code; a handle to the calling thread | — |
| DL5 | ELF TLS and one thread control block (moved here from `dynlink`: the per-thread signal state lives in it) | — |
| SGN2 | Per-thread signal state, the libc depth, and every blocking call interruptible and restartable | DL5 |
| SGN3 | The signal thread, the frame, `sigaltstack`, and fault signals | SGN1, SGN2 |
| SGN4 | Asynchronous signals, `pthread_kill`, `sigsuspend`, `pthread_cancel` | SGN3 |
| SGN5 | Timers and the wall clock | SGN4 |
| SGN6 | The process server: PIDs and who each process is | — |
| SGN7 | `kill`, groups, sessions, child events, reparenting | SGN4, SGN6 |
| SGN8 | `sigqueue` and real-time signals | SGN7 |
| SGN9 | A true `exec`: the same PID, one process | SGN7 |
| SGN10 | The terminal: foreground group, keys, hang-up, the escape key | SGN7 |
| SGN11 | The shell's jobs by events; background reads and writes of the terminal | SGN10 |
| SGN12 | The Open POSIX signal and timer groups, and the old items closed | SGN5, SGN8, SGN9, SGN11, WN8 |
| WN1 | Kernel: a wake past an answer's room goes on the answer's chain; no scan of all records | — |
| WN2 | Kernel: a thread is made with its wait record, its own section and its kept-call set | — |
| WN3 | Kernel: a wait runs on its thread's own section and is never refused for memory | WN1, WN2 |
| WN4 | Kernel: `port_wait_many` delivers from the stack | — |
| WN5 | Kernel: the calls that make nothing cannot be refused at entry (spec amendment) | WN3 |
| WN6 | Kernel: `channel_call` never waits for room after its request is sent | WN3, Q-WN6 |
| WN7 | Supervisors and `rt::io` tell a failed wait from a closed terminal | WN3, WN4, WN5 |
| WN8 | Exhaustion tests end to end, signals included; T354 and documents; Q-FA9 closed | WN5, WN6, WN7, SGN4 |

**Order.** Fault signals first, as OD391 says: SGN1, DL5, SGN2, SGN3. SGN6 can run beside them.

**The wait guarantee (Q-FA9): a call that makes nothing never answers NO_MEMORY, and waiting makes nothing.** WN1, WN2 and WN4
start at once and beside SGN2; WN1 and WN2 both touch `kcore/src/observe.rs` (different functions) and are merged one after the
other. Then WN3, then WN5 and WN6 (both change `waits.rs` and `call.rs`: one at a time), then WN7. WN8 comes after SGN4. SGN3 and
SGN4 do not wait for these: a signal is delivered without them, and with them it is delivered when the heap refuses. Kernel tickets
WN1, WN2, WN3, WN5 and WN6 each run one lock-census boot and get a Fable review and their own PR.

**Place in the sequence:** after `falloc`, so the process server is built on fallible types; before `dynlink`, whose `libos.so` fixes a versioned surface over libc, the thread block and the signal frame.

**Spec amendments this epic needs:** KERNEL-V1-SPEC 3.6 (SGN1), USER-VIEW-SPEC (terminal, sessions, `/proc`, section 15), S4-SPEC (the startup role and the launcher), S7-SPEC (the thread block). The owner approved them, with the sentences they change in specs this list does not name, and they are in the specs as amendments dated 2026-12-20 (OD443; the drafts are `docs/records/spec-drafts-2026-12-20.md`). Tickets build what they say. **Also needed and not yet approved:** KERNEL-V1-SPEC 3.6 and 4.2 for the wait guarantee (WN5, WN6): `docs/records/spec-draft-2026-12-29-wait-guarantee.md`.

**Done when** SIG4's acceptance holds: `alarm` stops a loop; a SIGSEGV handler repairs a mapping and returns; Ctrl-C ends a three-process pipeline and not the shell; Ctrl-Z stops it and `fg` resumes it; `kill(-pgrp)` reaches every member.
