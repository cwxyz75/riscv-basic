---
id: LSC0
kind: slice
title: "The libc-scale epic (umbrella): a scalable allocator, an fd table that never blocks others, condvars and writer-preferring rwlocks, sockets and children without global serialisation"
area: libc
horizon: long
complexity: M
change_risk: M
epic: libc-scale
refs: [OD275, OD280, T26, T333, T52, T100, docs/prompts/sync-scale.md]
---

**Purpose.** The first userspace epic of the IPC and synchronisation program (OD275, OD280; read `docs/prompts/sync-scale.md`). The
C library and the Rust runtime serialise threads that have nothing to do with each other:
- a spinning global heap lock;
- the fd-table lock held across file-server round trips;
- signal checks that poll every child before every blocking call;
- a socket's mutex held across a blocking `recv`.

It may start at once, beside the kernel epics: it touches `rt/`, `libc/` and the clients of `rt`, not the kernel.

## The children, in order

| # | Item | What | Size (lines of diff) | Review | Blocked by |
|---|---|---|---|---|---|
| 1 | LSC1 | The allocator: size classes, per-thread caches, a futex lock, growth outside it; one allocator for Rust and C (T26, T333 (1)) | 900-1400 | default | none |
| 2 | LSC2 | The fd table: open-file objects, the table lock only for lookup, insert and remove, never across a call to a server; a table that grows | 700-1100 | default | LSC1 |
| 3 | LSC3 | `rt::sync::Condvar` with a waiter count and requeue; `pthread_rwlock` prefers writers, with targeted wakes | 500-800 | default | LSC2 |
| 4 | LSC4 | Sockets: separate read and write locks, `poll` without the socket lock (T100 (1)); `channel_call` in the net, blk and launch clients | 500-900 | default | LSC3 |
| 5 | LSC5 | Children: bound once to a per-process port; a signal check in O(1); `waitpid` by events | 500-800 | default | LSC4 |

The chain is linear because each child touches `libc/src/fd.rs`, `libc/src/sig.rs` or `rt/src/lib.rs`, which the others also touch.

## How each is checked

Oracles are the host's: a C program built for the host and for the OS prints the same transcript (the mechanism of `ctest mmap`,
`ctest pshared` and `posix_tests.py`, `TEST-TOOLS.md`). The Open POSIX Test Suite (already fetched, pinned) covers the pthread
calls.

| Item | Host | Suite or shell test | QEMU only |
|---|---|---|---|
| LSC1 | allocator logic against a reference model (random alloc and free, sizes, threads) | `ctest malloc` transcript (multi-threaded stress) | none |
| LSC2 | fd-table logic tests | `ctest fdthreads` transcript | none |
| LSC3 | `rt::sync` under loom where the logic is pure | `ctest rwlock` transcript; Open POSIX `pthread_rwlock_*` and `pthread_cond_*` directories | none |
| LSC4 | none new | `ctest sockets` extended | none |
| LSC5 | none new | `ctest children` transcript | none |

New `ctest` steps go in the shell test (`scripts/s4e_shell_test.py`), which has its own 20-minute budget (TESTING.md "Budgets"):
keep each step under a few seconds.

## Done

Every child merged with its review, and the epic gate green on the pull request into `main`. There is no checkpoint smoke.
The manager closes the children and this item; T26 closes with LSC1 (`work.py done T26 "built in LSC1" <PR>`).
