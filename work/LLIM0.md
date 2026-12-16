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
refs: [T375, LLIM5, T372, OD406, OD408, OD72, OD373, OD374, OD393, S4-SPEC, S7-SPEC, S9-SPEC, KLIM0]
---

**Purpose.** The limits policy (OD406: limits are memory quotas, not counts; a fixed figure only for hardware, a wire or ABI format or
a bound on one call's work, and then Linux's) applied to the C library and the runtime; the design is OD408. Today a program's heap
stops at 128 MiB whatever its job allows; a program can hold 64 `FILE`s, 32 `atexit` handlers and 32 thread keys; `select` stops at
256; a program gets at most 64 arguments, 16 environment strings and 1,024 bytes a string; `main` runs on a 1 MiB stack libc maps for
it; RLIMIT_NOFILE stops at 65,536. After this epic each is gone (memory is the limit) or Linux's figure.

**Order of the epics.** kernel-limits first. This epic follows KLIM4 (the 8 MiB grow-down main stack), KLIM5 (`process_clone_handles` copying
any handle table in slices) and KLIM6 (253 handles a message): LLIM3 and LLIM4 wait for them. **LLIM2 and LLIM1 need nothing from the
kernel and may start at once**, after T375 (first in the epic: a kernel fix from the scan review, 2026-12-16). quota-defaults comes after LLIM1 (it removes the launcher's per-program page quota, which today stops a
program at 136 MiB just above the heap's 128 MiB).

## The children, in order

| # | Item | What | Size (lines of diff) | Review | Blocked by |
|---|---|---|---|---|---|
| 0 | T375 | `job_set_sched`'s `cap_priorities` walks every user thread in the system: it walks the subtree's processes and their live threads instead (kernel; scan review 2026-12-16) | see T375 | Fable (own PR), lock census | none |
| 1 | LLIM2 | stdio stream list, `atexit` and thread keys with no count (keys from a high-water mark and a min-heap of freed keys; `pclose` reads the pid from the stream); `FD_SETSIZE` 1024 and `select` up to the soft limit (OD393); `sysconf` answers the limits | 800-1000 | default | none |
| 2 | LLIM1 | the heap: large blocks as mappings of their own, a 16 GiB chunk range in the window below the mapping arena, bookkeeping per chunk by longest free run (no chunk without room is read) | 1100-1500 | default | none |
| 3 | LLIM5 | the `mmap` piece table as an arena-backed tree keyed by address, with a per-handle count (no scan or shift per call) | 900-1100 | default | none |
| 4 | LLIM3 | startup message v2 and spawn protocol v2: strings in a VMO, ARG_MAX 2 MiB, 128 KiB a string, no counts, 252 handles; libc's environment one array edited in place (no leak) | 1700-2100 | Fable (own PR) | KLIM6 |
| 5 | LLIM4 | `main` on the 8 MiB stack, RLIMIT_STACK, RLIMIT_NOFILE hard 1,048,576 with a two-level shared-description directory (free count per chunk, new chunk before a wrap), the lowest free descriptor by a two-level bitmap, `fork`'s lookups by binary search | 900-1200 | default | KLIM4, KLIM5, LLIM5 |
| - | T372 | a sliced mapping or stack whose tables went stale is retried by the kernel (a ring of the 8 latest freed table ranges; only the slices it names rebuilt), never RETRY | M | default, lock census if a take moves | none (before the smoke) |

**T375 first**, alone (Fable, kernel locking: its own PR with the lock census). Then LLIM2, LLIM1 and LLIM5 may share one feature PR
(no files in common between LLIM1 and LLIM5; LLIM2 and LLIM5 both edit `libc/src/compat.rs` but different functions, `sysconf` and the
`mmap` family; all default review). LLIM3 is alone (Fable). LLIM4 comes after LLIM5 (its `fork` lookups use the address-ordered
`pieces_for_fork` LLIM5 keeps). T372 is kernel and rides on the epic before its smoke. LLIM1 to LLIM5 touch no kernel locking: no lock
census for them.

## How each is checked

Logic on the host (`heapcore`'s model and schedules, `proto`'s goldens and round trips, `fdtable`, `mapcore`; every table that lost a
count has a step-count test at two sizes, as KLIM12's), run once, targeted, by the
engineer (OD405: the feature gate only builds; the epic gate runs the host tests). C behaviour by C programs with a Linux-host
transcript (`ctest limits`, `ctest args`; the mechanism of `ctest mmap`, TEST-TOOLS.md), run on the OS by the shell test or by the
suite (which serves the spawn requests for `ctest args`). The heap's growth to its job's limit by the suite with `hog` in a job of its
own (the 256 MiB boots and the 4 GiB boot). No test waits on time.

## Done

Every child merged and the epic gate (smoke) green on the pull request into `main`; the children and this item closed with
`work.py done` in the epic's closing commit. The PR into `main` says that OD393 is built (LLIM2). The spec amendments were made by the
planning PR (S4-SPEC 5, 6, 9; S7-SPEC; S9-SPEC 9.1, 9.3, 12).
