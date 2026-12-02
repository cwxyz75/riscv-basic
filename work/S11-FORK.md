---
id: S11-FORK
kind: slice
title: fork shim over copy-on-write snapshot VMOs
area: libc
horizon: long
complexity: H
change_risk: M
epic: posix-memory
blocked_by: [T315]
refs: [PXM0, Q-PXM, OD118, OD119, OD157, OD220, OD232, KERNEL-V1-SPEC, SCHED-SMP-SPEC, USER-VIEW-SPEC, S9-SPEC]
---

S11 (compatibility). Acceptance: ported software that needs `fork` runs. OD8 leaves room for it. The layered-API direction (X-LAYERED-API) would keep it a library feature, not a kernel one.

## Note (2026-11-18, plan 4: the v1 kernel)

The kernel primitives are in plan 4: `process_clone_region` and SNAPSHOT children (MM8), `process_map_info` (MM7), a thread started SUSPENDED with written registers (EX1). The shim itself (the C library: enumerate regions, clone each, duplicate the handle table by role, start the child's thread with `a0 = 0`) is follow-on work after the freeze. A `fork` child runs in its parent's job (SNAPSHOT requires it).

## Plan (2026-12-01, the posix-memory epic, PXM0)

The FZ1 blocker is replaced by T315 (which carries Q-PXM: Q1 asks to run M4 before the freeze, Q5 how the child gets its
handles). Written for Q5 (b); with (a), the shim also rebinds every handle value `rt` and the C library keep.

**What.** `fork()` in the C library:

1. Refused in a process with more than one thread (SCHED-SMP-SPEC 5.9 keeps it refused): `ENOSYS`, said in the man-page comment.
2. `process_create` in the caller's own job; `process_clone_handles` (T315); in the child, close the handles that name the parent
   itself (its process and thread handles, the cached `process_self`).
3. Every region, enumerated with `process_map_info`: a piece of the C library's own table (OD220) is cloned by its kind
   (anonymous private: a SNAPSHOT child made with `vmo_create_child` and mapped at the same address with `process_map`, so the
   child's table holds handles to the child's own VMOs; anonymous or file shared: SHARE; file private: SNAPSHOT of the PRIVATE
   child; a LARGE VMO, T318, has no SNAPSHOT: a shared one is cloned SHARE, a private one makes `fork` fail `ENOMEM`, since sharing it
   would break POSIX's private copy; said in the PR), every other region (the image, stacks, the stack arena: OD157) with `process_clone_region` SNAPSHOT.
4. Descriptors: a file descriptor's open file description (offset, append, status flags) moves into a small shared page the
   table keeps (cloned SHARE), so parent and child share offsets as POSIX requires; a file connection is shared (the kernel's
   `channel_call` matches replies by transaction id), and the child's transaction ids are made distinct (a per-process prefix),
   since its counters are copies. Sockets and pipes are shared handles (S9-SPEC 5.10's "S11 must revisit it": a TCP socket shim's
   per-socket state moves to the shared page the same way, or the PR says which socket calls refuse in a child).
5. The child's first thread: `thread_spawn` SUSPENDED, `thread_write_state` with the parent's registers and `a0 = 0`, then
   resume; `pthread_atfork` handlers run in order; the parent gets the child's pid (the process koid, OD232) and keeps its process
   handle in the table `waitpid` and `kill` use (`libc/src/spawn.rs`), so no protocol change is needed.
6. `fork` and `vfork` coexist; `posix_spawn` keeps its own path.

**Acceptance, written first.** Independent oracles: (1) the Open POSIX Test Suite's `fork` conformance tests and the `pthread_atfork`
ones, host transcript against the OS's (the list run and skipped in the PR); (2) BusyBox `ash` built as the MMU variant (T139:
"`ash` cannot be built here ... without `fork`"), its own `shell/ash_test` subset that needs no job control beyond SIG3, against the
host's run; dash if it builds with the same libc (USER-VIEW-SPEC 3's probe). Suite: `fork_children_see_a_snapshot_and_write_privately`
(COW1 across processes), `a_shared_anonymous_mapping_is_shared_after_fork`, `fork_shares_file_offsets`,
`killing_a_fork_child_leaks_nothing` (the end-of-run check), `fork_in_a_threaded_process_is_refused`, a fork at the job's page
limit fails `ENOMEM` with nothing left behind.

**Invariants.** COW1, COW2 (a fork child is in its parent's job), H1 (handles), J6.

**Review:** default reviewer (the C library); the kernel half is T315's Fable review.

## Note (2026-12-01, PR 2: the C library's `fork`)

Built: `libc/src/fork.rs` (OD245), the suite's six `fork_*` tests and `open_posix_fork_cases_match_the_host` (the Open POSIX `fork` and `pthread_atfork` cases: list in
`libc/tests/c/pts.list`, the rest and why in `pts.skipped`). **Not built: the BusyBox `ash` MMU build as `sh` and the shell test's runs of it**, blocked by `Q-FORK-JOB` (a
program the launcher starts has a job of one process, so it cannot fork); the change and the test edit are written in that item. The item stays open until it is
answered and the ash build and its shell-test runs are done. Also open: when T318's LARGE VMO exists, `fork` must fail `ENOMEM` for a private one and clone a
shared one `SHARE` (the plan's rule).
