---
id: LLIM0
kind: slice
title: "The libc-limits epic (umbrella): a heap with no ceiling of its own, the C library's tables grown, Linux-sized arguments, stack and descriptor limits"
area: libc
horizon: long
complexity: H
change_risk: M
epic: libc-limits
blocked_by: []
refs: [OD406, OD408, OD72, OD373, OD374, OD393, S4-SPEC, S7-SPEC, S9-SPEC, KLIM0]
---

**Purpose.** The limits policy (OD406: limits are memory quotas, not counts; a fixed figure only for hardware, a wire or ABI format or
a bound on one call's work, and then Linux's) applied to the C library and the runtime; the design is OD408. Today a program's heap
stops at 128 MiB whatever its job allows; a program can hold 64 `FILE`s, 32 `atexit` handlers and 32 thread keys; `select` stops at
256; a program gets at most 64 arguments, 16 environment strings and 1,024 bytes a string; `main` runs on a 1 MiB stack libc maps for
it; RLIMIT_NOFILE stops at 65,536. After this epic each is gone (memory is the limit) or Linux's figure.

**Order of the epics.** kernel-limits first. This epic follows KLIM4 (the 8 MiB grow-down main stack), KLIM5 (`process_clone_handles` copying
any handle table in slices) and KLIM6 (253 handles a message): LLIM3 and LLIM4 wait for them. **LLIM2 and LLIM1 need nothing from the
kernel and may start at once.** quota-defaults comes after LLIM1 (it removes the launcher's per-program page quota, which today stops a
program at 136 MiB just above the heap's 128 MiB).

## The children, in order

| # | Item | What | Size (lines of diff) | Review | Blocked by |
|---|---|---|---|---|---|
| 1 | LLIM2 | stdio stream list, `atexit` and thread keys with no count; `FD_SETSIZE` 1024 and `select` up to the soft limit (OD393); `sysconf` answers the limits | 700-900 | default | none |
| 2 | LLIM1 | the heap: large blocks as mappings of their own, a 16 GiB chunk range in the window below the mapping arena, bookkeeping per chunk | 1000-1400 | default | none |
| 3 | LLIM3 | startup message v2 and spawn protocol v2: strings in a VMO, ARG_MAX 2 MiB, 128 KiB a string, no counts, 252 handles | 1600-2000 | Fable (own PR) | KLIM6 |
| 4 | LLIM4 | `main` on the 8 MiB stack, RLIMIT_STACK, RLIMIT_NOFILE hard 1,048,576 with a two-level shared-description directory | 400-600 | default | KLIM4, KLIM5 |

LLIM2 and LLIM1 may share one feature PR (no files in common; both default review). LLIM3 is alone (Fable). None touches kernel
locking: no lock census.

## How each is checked

Logic on the host (`heapcore`'s model and schedules, `proto`'s goldens and round trips, `fdtable`), run once, targeted, by the
engineer (OD405: the feature gate only builds; the epic gate runs the host tests). C behaviour by C programs with a Linux-host
transcript (`ctest limits`, `ctest args`; the mechanism of `ctest mmap`, TEST-TOOLS.md), run on the OS by the shell test or by the
suite (which serves the spawn requests for `ctest args`). The heap's growth to its job's limit by the suite with `hog` in a job of its
own (the 256 MiB boots and the 4 GiB boot). No test waits on time.

## Done

Every child merged and the epic gate (smoke) green on the pull request into `main`; the children and this item closed with
`work.py done` in the epic's closing commit. The PR into `main` says that OD393 is built (LLIM2). The spec amendments were made by the
planning PR (S4-SPEC 5, 6, 9; S7-SPEC; S9-SPEC 9.1, 9.3, 12).
