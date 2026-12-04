---
id: LSC5
kind: slice
title: "libc-scale 5: children bound once to a per-process port; a signal check in O(1); waitpid by events"
area: signals
horizon: long
complexity: M
change_risk: M
epic: libc-scale
blocked_by: [LSC4]
refs: [LSC0, OD280, OD122, T149, SIG4, docs/prompts/sync-scale.md]
---

**What.**
- **Today.**
  - `sig::deliver()` (`libc/src/sig.rs` about line 177) does a `channel_read` drain, then `object_wait(TERMINATED, 0)` and
    `object_signals` per child (`libc/src/spawn.rs` about lines 91-119), under the CHILDREN lock.
  - It runs before every blocking pipe or stream read or write, and on every `poll` pass.
  - `wait_any` binds **every live child** to a fresh port each time (`sig.rs` about line 302).
  - A process with C children pays about 3C+5 system calls per blocking read.
  - `waitpid` loops over every child (`spawn.rs` about line 777).
- **Change.**
  - The C library keeps one long-lived port per process, the **signal port**.
  - Each child's process handle is bound to it once, at spawn: ONESHOT on TERMINATED, with the child's pid as the key.
  - The signal channel is bound once.
  - A signal check is a non-blocking `port_wait_many` on that port: O(events), not O(children).
  - `waitpid` and `wait` consume the TERMINATED events into a table of exited children (pid to status) and answer from it.
  - `wait_any` waits on its own object and the signal port together, with no per-call bindings.
- **Semantics.** POSIX's must not change: `SIGCHLD` default and ignored dispositions, `WNOHANG`, `waitpid(-1)`, process groups as
  they are today.
- **`fork`.** The child makes its own signal port.

**Acceptance, written first.**
- `ctest children` (new): a process with 200 children, of which 50 exit in a known order. The test does 1000 blocking pipe reads
  in between and `waitpid`s each in turn, plus `WNOHANG` cases. The transcript is the host's.
- Count the system calls of one blocking pipe read with 200 live children: a constant, read from a `debug_stat` syscall counter if
  there is one, otherwise from the libc's own counter in a test build. Record the number in the test.
- The existing signals tests (`ctest signals`, the shell's job control) stay green.

**Review.** Default. **PR.** One PR into `epic/libc-scale`.
