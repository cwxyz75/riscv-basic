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
refs: [SGN0, OD391, SIG3, KERNEL-V1-SPEC, OD454]
---

## The change

1. **The thread** starts at the first caught handler, `sigwait`, `sigaltstack` or timer, before that call returns. It has its own stack and a port (it binds STOPPED_AT_USER of each target, SGN1), uses no heap and no libc lock but the action table's, blocks every signal, and never waits for one target: each target's stop is an event on its port.
   It is not counted in `OTHER_THREADS`, or `fork` would refuse (`fork.rs:254`). If it faults itself, the process ends at once with a named line.
2. **The exception channel** is installed at the first handler for one of the five signals, and not before: each thread it covers pays for a place.
3. **A fault:** the message names the thread and the cause. If the signal is caught and not blocked, build the frame, write the state, and answer `exception_resume(RETRY)`, which runs the handler. Blocked or default: answer NEXT, and the process ends as today with the right status.
   **A PAGER exception is SIGBUS**, with `si_code` BUS_ADRERR and `si_addr`: a touch past a file's end (STR24), a store that a full disk refuses (STR10), a page that could not be read.
4. **The frame** is Linux riscv64's `rt_sigframe`: `siginfo` (128 bytes), `ucontext` (flags, link, stack, mask padded to 128 bytes, `pc` and x1 to x31, then FP), and the vector extension's record. Write it on the alternate stack if `SA_ONSTACK` and not already there, else below `sp`, aligned to 16; RISC-V has no red zone.
   Set a0 to a2, `ra` to the restorer, `pc` to the handler. The layout lives in a host-tested crate `sigframe`, checked against Linux's headers.
   **The signal thread never touches the target's stack** (OD454): the stack may be a mapping of a File, and a touch could then wait on a file server and stop every signal of the process. It saves the state in a save area it owns, one for each target, and points the target at a stub of libc's.
   The stub, on the target, copies the frame to the stack and calls the handler, so a wait or a fault there is the target's own. No other signal is delivered to that thread until the stub has copied the area.
   A fault inside the stub (a stack overflow with no alternate stack) ends the process with SIGSEGV.
5. **Return.** A thread cannot load all its registers and jump, so the restorer copies the frame back into the save area, for the same reason, sets "sigreturn" in its block, posts a packet to the signal thread's port (`port_queue`) and sleeps on a futex word in its own block, in a marked stub, sleeping again for as long as the word says "waiting". A second signal that comes from the start of the restorer until the state is back stays pending, since the save area is in use, and is delivered right after. The signal thread writes the saved state back with `AT_USER` and resumes it. Changes a handler made to `ucontext` count. Measure the cost and put it in the PR.
6. `siglongjmp` from a handler drops the frame, lowers the live-frame count and drops its parked calls (SGN2). Add `sigsetjmp`, which saves the mask.
7. **`fork`:** the parent holds the action table's lock over the snapshot, so the signal thread is quiet. The child closes its copies of the thread handles, exception channel, port and timers, unmaps the copied stack, and starts its own thread at need. **If the calling thread has a live signal frame** (a count in its block), the need is now: `fork` was called in a handler, whose return asks a signal thread to restore it. Take a new `thread_self` handle and start the thread before `fork` returns in the child.

## Acceptance

- **Host:** `sigframe/tests`: offsets equal Linux's (a table made from the kernel's headers); random register states survive a write and a read.
- **C, against the host:** a handler that maps the page and returns; `si_addr` and `si_code`; a fault on an overflowed stack with `sigaltstack`; a fault inside the handler.
- **Open POSIX:** `mmap/11-2`, `munmap/1-1` and `1-2` leave `pts.skipped`.
- **The tests that wait for this ticket:** STR10's `a_mapped_store_on_a_full_disk_is_sigbus` and STR24's C test of `ftruncate` under a mapping check the exit a PAGER exception gives until now. Make both check SIGBUS, caught and uncaught.
- **Suite:** `a_signal_onto_a_stack_whose_pager_is_silent_stops_only_that_thread`, `fp_and_vector_registers_survive_a_handler`, `a_fault_in_one_thread_leaves_the_others_running`, `fork_works_with_a_signal_thread`, `a_fork_inside_a_handler_returns_in_both`, `a_second_signal_during_the_return_is_handled`, `a_program_that_catches_nothing_has_no_signal_thread`, `a_fault_in_the_signal_thread_ends_the_process`.
- **Fable review**: it rewrites running threads.
