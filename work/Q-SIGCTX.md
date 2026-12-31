---
id: Q-SIGCTX
kind: decision
title: Register edits in the ucontext of a signal delivered inside a library call
area: signals
horizon: long
refs: [USER-VIEW-SPEC, OD477]
---
USER-VIEW-SPEC's signals amendment says the changes a handler made to its `ucontext` count. For a handler that its own thread runs
(at a library call's return or in a blocking call; `libc/src/sigctx.rs`) the registers in the context are those of a point inside the
library, not the program's at its call as on Linux. So:

- with the `pc` unchanged, only `uc_sigmask`, `uc_stack` and `fcsr` are applied: the other registers may hold the library's own values,
  and loading changed ones could leave a mask or a depth wrong;
- code that a changed `pc` sent elsewhere and that comes back to the old `pc` ends the process (what it left is gone);
- a backtrace does not cross the library (no unwind tables, no frame pointers in user space).

Signals that reach a thread in the program's own code, and faults, go through the signal thread and are not affected. One that arrives
while the thread is inside any library call, or while the frame of an earlier signal is on its way, is delivered by the thread itself and
so is affected.

Question: accept this (and amend the spec to say it), or ask for the program's registers at its call to be captured at every library
entry that can run a handler (an assembly stub on each such entry, or frame pointers in all of user space)?
