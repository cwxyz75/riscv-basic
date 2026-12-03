---
id: OF2
kind: slice
title: CPU-time clocks for timers: a timer that fires after a thread's or a process's CPU time, not wall time
area: kernel
horizon: long
complexity: H
change_risk: H
epic: object-finish
blocked_by: [OF1]
refs: [OBJ0, OD265, OF1, SIG4, SCHED-SMP-SPEC]
---

**What.** OF1's timer takes a `clock` argument. Here it learns two more clocks: **THREAD_CPU** and **PROCESS_CPU**, whose subject is a
thread or process handle given at `timer_set` (INSPECT on it). A timer on a CPU clock fires when that thread has run, or that
process's threads together have run, for the deadline's worth of CPU time (an absolute CPU time, or relative to the current
reading: the engineer chooses and records it). This is what `ITIMER_PROF`, `ITIMER_VIRTUAL`, POSIX `CLOCK_THREAD_CPUTIME_ID` and
`CLOCK_PROCESS_CPUTIME_ID` timers and `RLIMIT_CPU` (SIGXCPU) need, and every real OS does it in the kernel (Linux posix-cpu-timers,
NT's job and thread time limits). Without it a user-space sampler could only be as precise as its period.

**Owner's answer (OD265).** In the kernel, not sampled. (I first recommended sampling from user space; the real-OS rule is the
kernel, and the scheduler already does nanosecond CPU accounting, `cpu_ns` in the THREAD and PROCESS topics, and job budgets.)

**Design requirements.**
- The scheduler arms the hardware timer for the earlier of its own next event and the **remaining CPU time** of any armed CPU
  timer of the thread it is about to run (and of its process, divided by the number of that process's threads running now,
  re-evaluated when one starts or stops). Tickless (OD131): no periodic accounting tick is added.
- **A stated lateness bound.** A CPU timer fires within a documented bound of its CPU time: write it in SYSCALLS and test it.
  A process with k threads running on k harts accrues CPU time k times as fast as the wall clock; say how the arming copes
  (arm for the shortest, re-arm on each start or stop) and what the bound is.
- A suspended process or thread (`process_suspend`, `thread_suspend`) accrues no CPU time and its timers do not fire; a thread
  that has ended makes the timer's subject gone: the timer fires once if its deadline was reached, otherwise it is disarmed with its
  signal set (the engineer chooses and records one rule: the one POSIX needs for `timer_create` on a dead thread is ENOENT-like).
- The hook is allocation-free and bounded (KW1); a thread with no CPU timer pays one flag test per switch.
- The cost of `cpu_ns` as read by `object_get_info` stays what it is.

**Not here.** A **job's** CPU clock (NT's job time limit) and `SIGXCPU` delivery (SIG4 builds the signal over this timer).

**Acceptance.** The host model and the suite rows in OBJ0's table (a spinning and a sleeping thread: only the spinner's timer fires on
time; a process timer counts all its threads; suspended time does not count); the lateness bound measured at four harts in the
kernel-only boot; the scheduler's existing differential and conformance suites unchanged (no policy change); mutation: a hook that
arms for the wall clock fails the sleeping-thread test. SYSCALLS, INVARIANTS and the version bump as OF1.
