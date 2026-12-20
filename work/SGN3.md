---
id: SGN3
kind: slice
title: "A signal thread delivers faults: SIGSEGV, SIGBUS, SIGILL, SIGFPE and SIGTRAP run a handler on the faulting thread, which can repair the cause and return"
area: libc
horizon: long
complexity: H
change_risk: H
epic: signals
blocked_by: [SGN1, SGN2]
refs: [SGN0, OD391, SIG3, KERNEL-V1-SPEC]
---

## The change

1. **The thread** starts at the first caught handler, `sigwait`, `sigaltstack` or timer, before that call returns. It has its own stack and a port (it binds STOPPED_AT_USER of each target, SGN1), uses no heap and no libc lock but the action table's, blocks every signal, and never waits for one target: each target's stop is an event on its port.
   It is not counted in `OTHER_THREADS`, or `fork` would refuse (`fork.rs:254`). If it faults itself, the process ends at once with a named line.
2. **The exception channel** is installed at the first handler for one of the five signals, and not before: each thread it covers pays for a place.
3. **A fault:** the message names the thread and the cause. If the signal is caught and not blocked, build the frame, write the state, and answer `exception_resume(RETRY)`, which runs the handler. Blocked or default: answer NEXT, and the process ends as today with the right status.
4. **The frame** is Linux riscv64's `rt_sigframe`: `siginfo` (128 bytes), `ucontext` (flags, link, stack, mask padded to 128 bytes, `pc` and x1 to x31, then FP), and the vector extension's record. Write it on the alternate stack if `SA_ONSTACK` and not already there, else below `sp`, aligned to 16; RISC-V has no red zone.
   Set a0 to a2, `ra` to the restorer, `pc` to the handler. The layout lives in a host-tested crate `sigframe`, checked against Linux's headers.
   A frame that cannot be written (a stack overflow with no alternate stack) ends the process with SIGSEGV; the write is `process_vmo`-checked and never faults the signal thread.
5. **Return.** A thread cannot load all its registers and jump, so the restorer sets "sigreturn" in its block, posts a packet to the signal thread's port (`port_queue`) and sleeps on a futex word in its own block, in a marked stub, sleeping again for as long as the word says "waiting": a second signal may interrupt it and runs on top. The signal thread writes the saved state back with `AT_USER` and resumes it. Changes a handler made to `ucontext` count. Measure the cost and put it in the PR.
6. `siglongjmp` from a handler drops the frame, lowers the live-frame count and drops its parked calls (SGN2). Add `sigsetjmp`, which saves the mask.
7. **`fork`:** the parent holds the action table's lock over the snapshot, so the signal thread is quiet. The child closes its copies of the thread handles, exception channel, port and timers, unmaps the copied stack, and starts its own thread at need. **If the calling thread has a live signal frame** (a count in its block), the need is now: `fork` was called in a handler, whose return asks a signal thread to restore it. Take a new `thread_self` handle and start the thread before `fork` returns in the child.

## Acceptance

- **Host:** `sigframe/tests`: offsets equal Linux's (a table made from the kernel's headers); random register states survive a write and a read.
- **C, against the host:** a handler that maps the page and returns; `si_addr` and `si_code`; a fault on an overflowed stack with `sigaltstack`; a fault inside the handler.
- **Open POSIX:** `mmap/11-2`, `munmap/1-1` and `1-2` leave `pts.skipped`.
- **Suite:** `fp_and_vector_registers_survive_a_handler`, `a_fault_in_one_thread_leaves_the_others_running`, `fork_works_with_a_signal_thread`, `a_fork_inside_a_handler_returns_in_both`, `a_second_signal_during_the_return_is_handled`, `a_program_that_catches_nothing_has_no_signal_thread`, `a_fault_in_the_signal_thread_ends_the_process`.
- **Fable review**: it rewrites running threads.
