---
id: SGN9
kind: slice
title: "A true exec: the new program takes over the PID, the parent never notices, and the old process is gone"
area: libc
horizon: long
complexity: H
change_risk: H
epic: signals
blocked_by: [SGN7]
refs: [SGN0, DSC1, DSC2, OD118, T136, DL1]
---

## Today

`exec*` starts a second process, waits, and exits with its status (DSC1 made it let go of its descriptors). It costs a process, and a signal to the PID reaches the one that waits.

## The change

1. `EXEC_PREPARE` on the caller's own connection gives a fresh connection for the new image. **From then on the server keeps signals for the PID and pushes none:** the commit gives them, with any pushed and not acknowledged (SGN7), to the new connection; a failed exec gives them to the old one. The caller bundles its descriptors (DSC2), its mask, ignored signals, alarm, working directory and **its `fcntl` lock owner channels** (STR13: POSIX keeps those locks over `exec`), and starts the image through the launcher, charged to the same job.
2. The new program's first act is `HELLO` on that connection, made in `rt::startup` so that Rust programs do it too. It is a call, and the server answers it **at the commit**: this is the one call held open, and only between the two steps below, both made by a process that is running.
3. `EXEC_COMMIT(new process handle)`: in one step the server swaps the handle under the PID, unbinds the old one, clears caught handlers to default, answers HELLO, and answers the caller, which then ends with no exit handlers run. If the caller dies before the commit, the reservation goes, and HELLO's connection closes, which ends the new program.
4. A failure before the commit leaves the caller as it was, with the errno of the launcher's refusal (ENOENT, EACCES, ENOEXEC, E2BIG, ENOMEM).
5. **Nobody else may take the old process's end for the child's end.** SGN7 already feeds `waitpid` from the server; the shell's own jobs move to it in SGN11. Until then the shell asks the server for its jobs' ends: do that part here.
6. Other threads of the caller end at the commit, with the process. Close-on-exec is DSC1's.
   **A `vfork` child here is the parent process itself**, with a second descriptor table (`libc/src/spawn.rs:866-874`). Its exec must never commit on the caller's connection, or the parent's PID would go to the new program. When `in_vfork_child()`: RESERVE, start, BIND, then the return to the parent as now.
7. `/proc/<pid>/cmdline` changes by the commit.

## Acceptance

- **Host:** `pidtable` model with exec at random moments, against: one live process per PID; a parent sees one end.
- **Suite:** `exec_keeps_the_pid_the_parent_and_the_group`, `a_failed_exec_changes_nothing`, `a_vfork_child_that_execs_leaves_its_parent_running`, `a_signal_between_prepare_and_commit_is_delivered_once`, `a_c_program_execs_a_rust_one`, `fcntl_locks_survive_exec`, `a_caller_killed_before_the_commit_leaves_no_process`, `a_signal_sent_during_exec_reaches_the_new_program`, `a_chain_of_100_execs_holds_one_process`.
- **C, against the host:** `exec.c`. T136 (5) is struck. **Fable review.**
