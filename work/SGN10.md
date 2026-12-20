---
id: SGN10
kind: slice
title: "The terminal knows its session and foreground group: keys signal the whole group, a hang-up reaches it, and one key always gets the user out"
area: session
horizon: long
complexity: M
change_risk: M
epic: signals
blocked_by: [SGN7]
refs: [SGN0, OD436, OD122, OD124, OD263, T47, T132, T149]
---

## Today

`consoled` holds KILL copies of the foreground programs' handles, kills them itself on Ctrl-C and Ctrl-\\, and sends the shell events that can be lost (`consoled.rs:276-303`). Only the pipeline's first processes are reached, not what they started (`sh.rs:547-610`), against OD263.

## The change

1. `consoled` keeps, per terminal, a session and a foreground group. `TIOCSCTTY` sets the first; `tcsetpgrp` the second, through the process server, which checks that the group is in the session and tells `consoled`. `tcgetpgrp` reads it.
2. INTR, QUIT and SUSP become `KILL(-group, signal)` from `consoled`, on a connection to the process server that may signal its terminal's session only. `consoled` gives up every process handle.
3. **Hang-up:** SIGHUP to the session's leader and the foreground group, then SIGCONT to stopped members. The orphaned-group rule (SIGHUP, SIGCONT) is the process server's, at the exit that orphans a group, from the lists of SGN6.
4. **The escape key (OD436): Ctrl-]** (0x1D). `consoled` takes it before any mode of the terminal, so no program sees it or can turn it off, and sends SIGKILL to the foreground group. At the shell's own prompt it does nothing: the shell's group is never the target.
   The profile may name another control key (`"escape_key"`), or none; `sessiond` gives it to `consoled` with the terminal, and a program cannot change it.
5. The shell puts each pipeline in a group, gives it the terminal with `tcsetpgrp`, and takes it back when the group stops or ends. Delete `sigint_foreground`, `stop_foreground`, `quit_foreground`, the kill list, `JobInterrupt`, `JobStop`, `JobQuit`, and `swallow_interrupt`'s 500 ms wait.
6. A message to the process server that cannot be sent at once is kept (one bit per signal) and sent when the channel is WRITABLE.

## Acceptance

- **Host:** `proto::tty`: each key in each mode gives the group signal or the byte.
- **Shell test:** Ctrl-C ends a three-process pipeline with a grandchild and not the shell; Ctrl-Z and `fg`; a program in raw mode that blocks every signal is ended by the escape key, and by the one the profile names instead; the key at the prompt leaves the shell alone; a hang-up ends the session's foreground (with a test-only way to hang up).
- **Suite:** `tcsetpgrp_refuses_a_group_of_another_session`, `consoled_holds_no_process_handle`.
- T47 and T149 (1) are struck. Default review; Opus on the authority `consoled` holds.
