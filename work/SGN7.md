---
id: SGN7
kind: slice
title: "kill by PID, group and session, child events pushed by the process server, waitpid for any child, and orphans adopted"
area: session
horizon: long
complexity: H
change_risk: H
epic: signals
blocked_by: [SGN4, SGN6]
refs: [SGN0, OD377, OD399, OD441, SIG2, T137, T149]
---

## Today

`kill` goes to the shell, which checks the asker's chain (`sh.rs:1289-1350`). Signals travel as bytes in a channel that drops them when full (:1347). There are no groups or sessions. `waitpid` waits on process handles the parent holds (`spawn.rs:36-240`), behind one lock.

## The change

1. **`KILL(target, signal)`**: target is a PID, a group, the caller's group or everyone in view: the caller's scope and the scopes nested inside it (OD441; walked from the scope's own member list and its list of nested scopes, SGN6 (4)). Walk the target's own list, at most 256 members a turn, and go on from a cursor after serving others.
   For each: SIGKILL, SIGSTOP, SIGCONT and default actions are applied with the process handle the server holds; a caught one is added to the entry's pending set and **pushed** on its connection. The set is the truth, and a signal leaves it **when libc acknowledges the push**, not when it is sent. If the connection is full, push when it is WRITABLE again. Nothing is dropped.
2. **What libc tells the server:** caught, ignored and blocked-by-all sets, in a call that ends before `sigaction` returns. So a default SIGTERM ends a program that never made a signal thread.
3. `setpgid`, `getpgid`, `setsid`, `getsid` with POSIX's checks, from the entry and its lists.
4. **Children.** The server binds TERMINATED, STOPPED and RESUMED of each process once. An event goes to the parent: `{ pid, status }`. libc keeps `CHILDREN` filled from these events, and `waitpid` waits on the process's port as now and then sends `REAP(pid)`, one way. **`waitpid` is never a call held open**, so an interrupted one cannot lose a status.
   An entry stays until it is reaped, or at once if the parent ignores SIGCHLD.
5. **Orphans** go to the session's leader's starter (sessiond), by splicing the child list, and it reaps on their event. `getppid` changes by the event.
6. `CHILDREN`'s lock: a map under a lock held for a lookup only, with each waiter on its own futex, so `waitpid(-1)` in two threads wakes one.
7. Delete the shell's broker signal path, the signal byte channel and its role, `FORWARD_TO`, and `reactor.rs`'s leader and follower code. A `fork` child now hears signals.
8. `SO_PEERCRED` and `SCM_CREDENTIALS` (SKT8 item 7) by `TICKET` and `WHO`; `pidfd_open` of others in view (the caller's scope or one nested inside it, OD441), and `waitid` and `waitpid` with a group (DSC5).

## Acceptance

- **Host:** `pidtable` model with groups, sessions and orphan rules, against POSIX's text written as a table. **Work count:** a signal to a group of 3 among 100,000 processes touches 3 entries; a group of 10,000 is sent in turns with other requests served between.
- **Suite:** `kill_of_a_group_reaches_every_member`, `a_thousand_signals_to_a_stopped_program_are_not_lost_as_a_set`, `an_orphan_is_reaped`, `two_threads_in_waitpid_get_one_child_each`, `a_program_out_of_scope_cannot_be_signalled`.
- **C, against the host:** `children.c`, `groups.c`. T136 (7) is struck. **Fable review.**
