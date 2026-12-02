---
id: Q-PXM-START
kind: decision
title: How the first thread of a process whose handles were cloned is started (process_clone_handles meets process_start)
area: kernel
horizon: long
epic: posix-memory
refs: [T315, S11-FORK, OD235, KERNEL-V1-SPEC]
---

**Found by T315 (2026-12-01), building `process_clone_handles` (OD235 (5)).** The spec says the target's handle table must be empty when the
handles are cloned (KERNEL-V1-SPEC 3.5, the amendment of 2026-12-01, item 2), and that `process_start` makes the bootstrap channel end the new process's
**handle 1** (it needs a Created process: `thread_spawn` needs a Running one). A fork child needs both: its handles cloned before it runs
(its copied memory names them), and a first thread. So `process_create`, `process_clone_handles`, `process_start` is the only order the calls allow, and
`process_start` cannot give a clone a handle 1: slot 0 of the clone is the parent's slot 0 (its own bootstrap channel, if it has DUPLICATE; the C library's
`rt::BOOTSTRAP` is the value 1).

What T315 did, so the kernel is safe: `process_start` of a process whose handle table has ever held a handle is BAD_STATE (its insert asserted that the
first handle is value 1: a clone made that assertion reachable from user mode). Nothing else changed. The consequence is that S11-FORK cannot start the child
it has cloned until this is answered.

**Options.**

1. `process_start` of a process with handles inserts the bootstrap end into the lowest free slot and says its value (`a1`); the shim closes it or keeps it.
   Handle 1 stays the bootstrap channel for every process that has none cloned. Changes `process_start`'s results (an ABI addition), and `rt`'s
   `BOOTSTRAP` constant means the parent's channel in a fork child, which is what a fork child wants.
2. A flag of `process_start`'s `features` word (HD5): *no bootstrap* (the handle argument is 0; a clone's handle 1 is the clone's). The word is reserved today
   and refuses unknown bits; this names one. The child gets no new channel, and the fork shim does not need one.
3. `thread_spawn` accepts a Created process for its first thread (the process becomes Running), so the shim never calls `process_start` for a clone.
   Changes SCHED-SMP-SPEC 5.3's "a running process" and the launcher's assumption that a started process has its bootstrap.

**Recommendation: 2.** It is the smallest change, keeps handle 1 meaning "the bootstrap" wherever there is one, refuses by default, and says what
a fork child is: a process that inherited its handles and has no bootstrap of its own.

Source: T315.
