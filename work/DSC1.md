---
id: DSC1
kind: slice
title: "Close-on-exec on every call that makes a descriptor, pipe2 and dup3, and an exec that lets go of its own descriptors before it waits"
area: libc
horizon: long
complexity: M
change_risk: M
epic: descriptors
blocked_by: [STR0]
refs: [DSC0, OD399, T136, T147]
---

## Today

- The table stores `Entry` alone (`libc/src/fd.rs:367-378`). `F_GETFD` and `F_SETFD` return 0 (:1989, :2016; `socket.rs:1038`) and `F_DUPFD_CLOEXEC` is a plain dup (:1975-1982).
- `open`, `mkostemp`, `epoll_create1`, `eventfd`, `timerfd_create`, `signalfd` and `socketpair` accept the flag and drop it. `pipe2` and `dup3` do not exist.
- `exec*` starts the program, waits and exits with its status (`libc/src/spawn.rs:853-892`). The waiting process keeps every descriptor, so a pipe's reader never sees the end.

## The change

1. The cell becomes `Cell { entry: Entry, cloexec: bool }` in `fdtable`. `dup`, `dup2` and `F_DUPFD` clear the bit; `dup3` and `F_DUPFD_CLOEXEC` set it from their argument; `F_GETFD` and `F_SETFD` read and write it under the table lock.
2. Set it from the flags of `open`, `openat`, `pipe2`, `dup3`, `accept4`, `socket`, `socketpair`, `eventfd`, `timerfd_create`, `signalfd`, `epoll_create1`, `mkostemp`, `fopen(.., "e")`, and in `popen`'s parent end. Add `pipe2` and `dup3` with their headers.
3. `fdtable` gains `for_exec(&self)`: an iterator over the cells a started program inherits. DSC2 uses it; here `posix_spawn` and `exec` use it for descriptors 0 to 2, so a standard stream marked close-on-exec is not passed.
4. **`exec` lets go.** After the shell answers that the program started, and before the wait: close every descriptor, the network connection, epoll sets and the memory of buffers;
   keep the process handle, the signal channel and what the wait needs. A failed start changes nothing. Do it in one function, `fd::release_for_exec`, called **after** the `in_vfork_child()` branch has returned: a `vfork` child is the parent process, and must let go of nothing.

## Acceptance

- **Host:** `fdtable/tests/model.rs` with the bit: every dup form, against a table written from POSIX.
- **C, against the host** (`libc/tests/c/cloexec.c`): the flag of each call above, read back with `F_GETFD`.
- **Suite:** `a_reader_sees_the_end_when_an_exec_ed_writer_exits` (hangs today; the test's own bound reports it), `a_failed_exec_keeps_every_descriptor`.
- T147 (2)'s `mkostemp` part is struck. Default review.
