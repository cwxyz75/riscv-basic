---
id: Q-SIGCTX
kind: decision
title: A context taken in a wait cannot be resumed once its pc was changed
area: signals
horizon: long
refs: [USER-VIEW-SPEC, OD477]
---
USER-VIEW-SPEC's signals amendment says the changes a handler made to its `ucontext` count. A signal that finds its thread inside a C
library call is delivered by that thread, and its context is of a point inside the library, as on Linux for a signal that interrupts a
system call (`libc/src/sigctx.rs`). Every change the handler makes counts, and at a call's end it is Linux's behaviour throughout.

The one difference: in a wait (`pause`, `sigsuspend`, a call a server has), a changed `pc` leaves the call for good, as `siglongjmp`
does, and code that later comes back to the old `pc` ends the process with a named line. Linux would resume the call. A thread that
was preempted by a handler while blocked in such a call can therefore not be switched away from and back.

Also short of Linux: a backtrace from such a context does not cross the library (no frame pointers in user space; a separate piece of
work), and a changed `pc` in a `vfork` child ends the child with `SIGSEGV`.

Question: accept the difference in waits, with this sentence for the spec, or ask for the call's state to be held by the kernel:
"A handler that changes the `pc` of a context taken in a wait leaves that call for good, as `siglongjmp` does; resuming that context
later ends the process with a named line."
