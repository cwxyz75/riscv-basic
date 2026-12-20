---
id: SIG4
kind: slice
title: POSIX signals, done properly: a process server's identity, asynchronous delivery, routing, the terminal and job control, timers
area: signals
horizon: long
complexity: H
change_risk: H
fixed_by: [SGN12]
refs: [OD263, OD265, OF1, OF2, OF3, OD122, OD123, OD137, SIG2, SIG3, T137, T149, T152, T148, S11-PROCSRV, KERNEL-V1-SPEC]
---

Written 2026-12-03 and deferred by the owner; **un-deferred 2026-12-14 (OD391): it runs before the freeze, fault signals first**, as the last phase of the IPC and libc rationalization (OD387). It is userland work over the kernel contract: the kernel has no notion of signals (KERNEL-V1-SPEC 3.6) and gets none here. `Q-SIGINT` is answered (OD263: match POSIX). It replaces the unfinished parts of `SIG2`, `SIG3` and `T137` (they list it as `fixed_by`); strike their parts as this lands.

**Where it stands.** Signals today are a subset (OD119, OD122, OD123, OD124): a byte channel the shell brokers to each program, read only where the program waits or calls the library, so a CPU loop is never interrupted; no process groups, sessions or controlling terminal (`kill(0, ...)` is ESRCH, `setsid` fails); no process server, so a pid means something only to the shell that made it; stop and continue, SIGCHLD, SIGPIPE, SA_SIGINFO, `sigtimedwait` and the shell's `jobs`, `fg` and `bg` are built. What is missing is a design, not a list of calls.

**The parts, in order.**

1. **Identity: a process server** (extends `procd`; `S11-PROCSRV`). PIDs, process groups, sessions, the controlling terminal, parent and children, reparenting to init, `waitpid` for any child. PIDs are global numbers from the process server, with a view scoped to the caller's job subtree (OD392, answering `Q-UV5`).
2. **Asynchronous delivery** (was `SIG3`). A per-process signal thread that holds the process's exception channel and its threads' handles; an asynchronous signal is `thread_interrupt`, `thread_suspend`, `thread_read_state`, a pushed frame, `thread_write_state`, `thread_resume` (KERNEL-V1-SPEC 3.6, all built). Per-thread masks, `pthread_kill`, `sigaltstack`, SIGSEGV, SIGBUS, SIGILL, SIGFPE and SIGTRAP handlers from exception messages, `SA_RESTART` and `EINTR` for every blocking call (the futex waits and the file-protocol calls are not interruptible today: T137 (3)), the async-signal-safe list.
3. **Routing.** `kill` by pid, by `-pgrp`, with 0 and with -1, through the process server, which holds what it needs to deliver and checks the sender by capability and session, not by uid. `sigqueue` with a payload, real-time signals (`SIGRTMIN` to `SIGRTMAX`, queued), `sigwaitinfo`. SIGCHLD from the process object's own signals (TERMINATED, STOPPED), not from inside a wait.
4. **The terminal and job control** (OD263). INTR, QUIT and SUSP signal the whole foreground group; `tcsetpgrp`, `tcgetpgrp`, SIGHUP to the session leader and foreground group on hangup, SIGTTIN and SIGTTOU for a background group, orphaned process groups (SIGHUP then SIGCONT). The shell is not in the foreground group while a job runs. **The user's escape from a job that ignores everything** (T149 (1)) is the open design point: POSIX keeps SIGQUIT and SIGTSTP catchable, so the escape has to be a separate console key or the shell's own; propose it and have the owner confirm. T152's parts ride here.
5. **Timers.** `alarm`, `setitimer(ITIMER_REAL)`, `timer_create`, `timer_settime`, `timer_getoverrun` and `SIGEV_SIGNAL` over the kernel timer object (OF1: one-shot and periodic with an exact expiry count), and `ITIMER_PROF`, `ITIMER_VIRTUAL`, `CLOCK_*_CPUTIME_ID` timers and SIGXCPU (`RLIMIT_CPU`) over its CPU clocks (OF2; the owner chose the kernel over user-space sampling, OD265). **2026-12-15:** the CPU-clock timers need KLIM2 (`kernel-limits`, OD407): today at most 256 timers may wait on CPU clocks in the whole system (`kcore::timer::MAX_CPU_TIMERS`, QUOTA past it), so a per-process `ITIMER_PROF` or `ITIMER_VIRTUAL` fails once about 256 programs use one. This part starts after KLIM2 has merged. REALTIME timers are libc's: it re-arms a monotonic timer when `clockd`'s clock steps. (The C library has no wall clock yet: `clock_gettime(CLOCK_REALTIME)` is time since boot, and so a `CLOCK_REALTIME` `timerfd` (EPL2, OD403) is on the same clock. Giving libc `clockd`'s offset moves `clock_gettime`, the timed waits and `timerfd` together, and is where `TFD_TIMER_CANCEL_ON_SET` can be built.) The signal thread waits on a port that binds the timers and takes in-process posts from OF3's `port_queue`. This part cannot start before OF1 to OF3 have landed; parts 1 to 4 do not need them.
6. **The oracle.** The Open POSIX Test Suite's signal, `sigaction`, `sigprocmask`, `pthread_kill`, `sigqueue` and timer conformance tests, run as `scripts/posix_tests.py` already runs the `mmap` and `fork` ones (S11-MMAP, S11-FORK), plus host-compiled C programs that print the same transcript on Linux (`libc/tests/c/signals.c` is the model), and a shell test that stops, resumes and interrupts a spinning pipeline at `-smp 2` and `-smp 4`.

**Risk.** The riskiest userland slice so far: libc, the console server, the process server and the shell all change, and delivery into a running thread rewrites its registers. Checkpoints after part 2 with part 1, and after part 4.

**Acceptance.** Every test of part 6 passes or is listed with its reason; `alarm` stops a CPU loop; a SIGSEGV handler that repairs the mapping and returns; Ctrl-C ends a three-process foreground pipeline and not the shell; Ctrl-Z stops it and `fg` resumes it; `kill(-pgrp, ...)` reaches every member.

**2026-12-20 (OD433).** Cut into SGN1 to SGN12 (epic `signals`), with DL5. SGN12 closes it. Where they differ, the tickets win: a kernel change is needed after all (SGN1), and the CPU-timer limit that held back part 5 is gone.
