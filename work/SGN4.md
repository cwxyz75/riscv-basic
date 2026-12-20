---
id: SGN4
kind: slice
title: "A signal interrupts a thread at any moment: asynchronous delivery, pthread_kill, sigsuspend and ppoll without a lost signal, and thread cancellation"
area: libc
horizon: long
complexity: H
change_risk: H
epic: signals
blocked_by: [SGN3]
refs: [SGN0, SIG3, T56, T137]
---

## The change

1. **Choosing a thread.** A process signal goes to a thread whose mask allows it: the first thread if it can, else from a set of threads kept by "has this signal unblocked", updated by `pthread_sigmask`. No walk over all threads. If none, it stays pending for the process, and the unblocking call takes it.
2. **Delivering**, on the signal thread, per target, as states driven by its port:
   1. mark it in the target's `pending`; `thread_interrupt`; `thread_suspend(AT_USER)`; bind STOPPED_AT_USER;
   2. at the stop: if `depth > 0`, resume: the target delivers on its way out (SGN2);
   3. if `pc` is in a blocking stub before its `ecall`, move it to the stub's "interrupted" exit. Otherwise a signal that came between the check and the call would be lost. The stubs are libsys's: mark their ranges in a table libsys exports, beside `symbols-v1.txt`;
   4. write the frame and resume.
   Two signals for one target queue on it; masks add up; a target that ended gives BAD_STATE, and a process signal picks another thread.
3. **`sigsuspend`, `pselect`, `ppoll`, `epoll_pwait`**: swap the mask, look at pending, call through a marked stub, swap back. Step 3 closes the gap.
4. **`pthread_kill`, `raise`** to the calling thread, `tgkill`. `sigwait` and `signalfd` take from the pending sets first, then wait on the process's change bell as now.
5. **`pthread_cancel`** (T56): a reserved internal signal. Deferred: acted on at cancellation points, which are `block_on`'s callers. Asynchronous: by a frame whose handler runs the cleanup stack. Key destructors run at thread exit (T52).
6. The libc sleep-path list and its process-wide lock go (OD399 (1)): the target is interrupted directly. `reactor.rs` keeps what the children need until SGN7.

## Acceptance

- **Host, loom:** the target's states against its own depth, mask change and exit: each signal is delivered once or stays pending. Negative control: skip the stub check.
- **Suite, at several harts by the epic gate:** `a_spinning_thread_runs_a_handler`, `two_threads_signalling_a_third_lose_nothing` (counted), `a_signal_between_the_check_and_the_sleep_is_not_lost` (a fault feature widens the gap), `a_cancelled_thread_runs_its_cleanups`.
- **C, against the host:** `sigasync.c`, `cancel.c`. **Open POSIX:** `pthread_kill`, `pthread_cancel`, `sigsuspend` groups.
- **Count:** `pthread_mutex_lock` and a sleeping `read` take no process-wide lock. T56 closes. **Fable review.**
