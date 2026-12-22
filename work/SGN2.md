---
id: SGN2
kind: slice
title: "Signal masks, pending sets and the libc depth are per thread, and every blocking libc call can be ended by a handler and restarted"
area: libc
horizon: long
complexity: H
change_risk: M
epic: signals
blocked_by: [DL5]
refs: [SGN0, SKT1, SKT2, OD365, OD377, OD399, OD421, T56, T137, OD454]
---

## Today

- One process-wide `TABLE` holds handlers, the mask and the pending set (`libc/src/sig.rs`). A handler that changes the mask is overridden on return.
- Interruptible: stream reads and writes, sleeps, `poll`, `waitpid`, `sigwait`. Not: condition, semaphore, mutex and rwlock waits, where INTERRUPTED loops (`psync.rs:458-480`, `thread.rs:807-815`), file calls and shell calls. `thread.rs:903` and `:943` yield on an interrupt and try again.

## The change

1. **In the thread control block** (DL5): `mask`, `pending` (an atomic word), `altstack`, `depth`, `restart` (set by delivery: a handler without `SA_RESTART` ran), and the parked call's id.
   `pthread_sigmask` sets the caller's; a new thread inherits it. The process keeps the action table and a process-wide pending set.
2. **Depth.** `sigguard::enter()` raises it at each public entry that takes a libc lock or allocates, and lowering it to 0 looks at `pending` and delivers. Put it in the entry macro, not at each lock. Calls back into the program (`qsort`, `bsearch`, `atexit`, `pthread_atfork`, `pthread_once`) lower it for the call.
   A debug build panics when a libc lock is taken at depth 0. That check, not review, finds the entries missed.
3. **One way to block.** `sig::block_on(call)` wraps each blocking system call: depth 0 for the sleep, then on the answer:

   | Answer | No handler ran | Handler, `SA_RESTART` | Handler, no `SA_RESTART` |
   |---|---|---|---|
   | INTERRUPTED from a wait | wait again, same absolute deadline | the same | EINTR |
   | NOT_DELIVERED | send | send | EINTR |
   | INTERRUPTED, call kept (the server has the request) | `channel_call_resume` | resume | resume to the end, always: the outcome must be known. `ACCEPT` may have moved a connection and `QUERY` may have taken the error |

   So EINTR comes only from a wait, or from a call the server never read. A resume is short, since servers answer at once, with one exception: **`MakeRoom` (STR10) is answered when a write-back has made room**, so its resume can last as long as the disk takes. The handler has already run by then.
   **`MakeRoom` never ends in EINTR** (OD454): read by the server or not, with `SA_RESTART` or without, libc resumes it or sends it again, and the write goes on. Otherwise a write to a file would answer EINTR or not by how busy the server was. USER-VIEW-SPEC allows it: it says when EINTR may come, not when it must.
   What ends the wait early is the end of the program, a handler left by `siglongjmp` (item 5), or the server's answer, a disk error included. "Wait again" happens only after an interrupt this table consumed: it is the same wait going on.
4. Mutexes resume after the handler (POSIX); condition waits may return, as a spurious wake is allowed; `sem_wait` is EINTR.
5. **Nested file calls:** a thread keeps four calls at most. A handler that does file work while a file call is kept uses one each. At the fourth, `enter()` blocks delivery until one ends, so none is abandoned. If the kept calls are `MakeRoom`s, that can be as long as the disk takes: accepted (OD454), since it needs four handlers, one inside the other, each stalled in a write.
   **A handler left by `siglongjmp`** never resumes the call it interrupted. Each frame records the parked calls older than it; `siglongjmp` and `longjmp` drop the ids above the frame they go to and leave those calls to the kernel (its fifth park abandons the oldest, and a thread's exit the rest). Otherwise four rounds of `alarm` and `siglongjmp` would stop signals for good.
6. Remove the two `thread_yield` loops. Delivery is still at these points only; SGN3 and SGN4 add the rest.

## Acceptance

- **Host:** the table above as a pure function with a test per cell.
- **C, against the host** (`libc/tests/c/eintr.c`): each blocking call, with and without `SA_RESTART`: result, errno, and that a `write` to a file happened once.
- **Suite:** `a_handler_runs_while_its_write_waits_for_room`: a writer waits in `MakeRoom` on a stalled disk, with and without `SA_RESTART`, interrupted before and after fsd reads the request. The handler runs while the disk is still stalled, and in all four cases the write then ends with every byte written once and no EINTR.
  `an_interrupted_file_write_is_never_sent_twice`, `four_nested_file_calls_in_handlers_lose_none`, `ten_siglongjmps_out_of_a_blocked_read_still_hear_signals`, `an_interrupt_between_netds_read_and_its_answer_loses_no_connection`, `a_handler_may_allocate_while_the_heap_is_busy`.
- The debug check runs in every C test of the epic gate. T137 (2) and (3) are struck. Default review; Opus on `block_on`.
