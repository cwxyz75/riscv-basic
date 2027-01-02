---
id: LF6
kind: slice
title: "Processes in libc: spawn, fork, bundle, threads, signals and timers reserve before a child exists"
area: libc
horizon: long
complexity: H
change_risk: H
epic: libc-falloc
blocked_by: [LF2, LF4, DL8]
refs: [LF0, CONCURRENCY]
---

Slice F of the `libc-falloc` epic (LF0; `docs/records/libc-falloc-plan.md`). Slice letters in the text: A=LF1, B=LF2, C=LF3, D=LF4, E=LF5, F=LF6, G=LF7, H=LF8.

Files: `libc/src/spawn.rs` (45 sites), `fork.rs`, `bundle.rs`, `unixrights.rs`, `unixrec.rs`, `thread.rs`, `sig.rs`, `ptimer.rs`, `psync.rs`. About 75 sites.

- The child table's room (the entry, its list links, the pid, group and koid sets) is reserved in `fork`/`posix_spawn` before the child exists. Noticing and reaping use `insert_reserved`.
- The hard case is a child this process did not start and first learns of while waiting (`listed_child`, `adopt_child`). `waitpid` has no `ENOMEM`. The slice must design this: probably leave the child unnoticed and look again on the next call. The plan did not resolve it.
- Acceptance: the sweep's `fork`, `posix_spawn`, `execve`, `popen`, `system`, `waitpid`, `pthread_create`, `sem_open`, `timer_create` and `signalfd` scenarios, plus one where a child ends while the parent's heap refuses everything and the parent still reaps it.
- `docs/reference/CONCURRENCY.md` applies: reservations move work under existing locks.

**Review.** Fable, in its own PR.

**To design in this slice.** The late-noticed child (`listed_child`, `adopt_child`): the plan did not resolve it.
