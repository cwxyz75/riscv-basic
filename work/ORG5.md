---
id: ORG5
kind: slice
title: "obj0-registry 0: census paths for the shared work every call can run: the FP slow save, the slow return, a thread's end and teardown, the cleanup and reaps, the memory waits; the burials' AIA and IOMMU on one path (OD337 quarantine)"
area: kernel
horizon: long
complexity: M
change_risk: M
epic: obj0-registry
blocked_by: [TTB0]
refs: [ORG0, OD326, OD329, OD330, OD335, OD337, LA3, LA6, LA7, SCHED-SMP-SPEC, IOMMU-SPEC, docs/records/notes/2026-12-08-fix-plan-review.md, docs/records/notes/2026-12-08-lock-census.md, docs/prompts/lock-audit.md]
---

**What.** The fix plan's review, blocker B1 (`docs/records/notes/2026-12-08-fix-plan-review.md`). Some work that takes `OBJ0` runs under the census path
of whatever call or trap the thread happens to be in, so a call that takes no `OBJ0` of its own still shows `OBJ0` on its path when a kill, a
migration, a pending register write or another call's destruction lands on it. Every later ticket that deletes a call's `OBJ0` row (ORG4, ODV2, ODV3,
OMM3, OLF1 to OLF4) would then see its row come back on some boot of the epic gate, and the census rule (g) forbids both keeping it and closing the PR.
This slice gives that work census paths of its own, under SCHED-SMP-SPEC amendment 2026-12-08 (j) ("shared work that the code already does, moved to a
census path of its own, keeps its rows on the new path"), as #913 (`switch_reap`) and #914 (`call_tail_drain`) did. **It changes no lock, no take and
no behaviour**: each site is wrapped in `census::enter_off(path)` and the old tag is put back with `census::set_path_off(was)` (`kernel/src/census.rs:94`,
`:104`; no preemption point is added, the census must change no behaviour).

It is the first child of `obj0-registry` because every area epic after it deletes call rows and needs these paths in place first; it is a slice of its
own (not part of ORG1) because it is pure plumbing with its own acceptance and touches the trap, FP and lifecycle files that ORG1 does not.

## 1. The paths (new constants in `census::path`, printed names in `census::name`)

| Path | What runs under it | Sites wrapped |
|---|---|---|
| `fp_slow` (new) | the FP and vector **slow** ways: `fp::entry_save`'s `bkl::lock` branch (`kernel/src/arch/riscv64/fp.rs:468-475`) and `return_to_user_with`'s (`fp.rs:680-686`), reached from the syscall arm and the timer, device and other trap arms (`arch/riscv64/trap.rs:642`, `:659`, `:758`, `:816`) | the two `bkl::lock` ... `bkl::unlock` brackets, from before the lock to after the unlock |
| `return_tail` (existing) | the **slow return** wherever it runs: `activate_current_slow` (`kernel/src/user/trap.rs:220`), reached from `trap_body`'s `user::activate_current` (arch `trap.rs:850`) at the end of every full-path call, not only from `return_tail` | `activate_current_slow` from its first line to its last; the quick way (`activate_quick`) stays on the caller's path (it takes no lock) |
| `thread_end` (new) | a thread's end and a process's teardown wherever it runs: `leave` (`kernel/src/user/lifecycle.rs`), `exit_process`, `teardown`, `run_deferred_teardowns` (`wake.rs:398`), `finish` | `leave` and `run_deferred_teardowns` (the others run inside them); a call's own prefix (`process_exit`'s marks, `process_kill`'s marks) stays on the call's path |
| `object_cleanup` (new) | the shared cleanup and reaps: `notify_held` (`kernel/src/user/wake.rs:257`: `cleanup_dead`, the pager reap `reap_closed_channels`, the job-channel reap `reap_closed_job_channels`) and every arm of `bury` (`wake.rs:342`); after ORG1, every call of `user::destroyed` and the counter-gated reaps | `notify_held`, `cleanup_dead_held` and `bury`; ORG1 keeps the wrap on `user::destroyed` and the reaps when it moves them |
| `memory_wait` (new) | a wait for another party's memory work reached from inside any call: a pager wait during a user copy (`waits.rs:pager_wait`, `pager_after_call`) and a walk's fence (`trap.rs:fence_restart`'s sections, `user/fence.rs:wait`) | `pager_wait`, `pager_after_call`, `fence_restart` and `fence::wait` |

Why `memory_wait` counts as shared work under (j): a copying call (`channel_write`, `socket_read`, `vmo_read`, ...) that touches a page a pager or a walk
holds waits for that party's work; its `OBJ0` takes are the memory area's state (LA5 F2 to F4, F7, F8), not the call's. The obj0-memory epic removes them
(OMM1 the pager part, OMM2 the fence part).

## 2. Rows (`docs/reference/LOCK-ALLOW.md`, in this PR)

- **Added** (moved takes, (j); each with the ticket that removes it or the exception that keeps it):
  - `OBJ0 fp_slow` (to go: OLF2), `OBJ0 thread_end` (to go: OLF3), `OBJ0 object_cleanup` (to go: OLF4: the last arm owner, the exception arm; ODV3,
    OMM1 and OLF3 take their arms' sections out before it), `OBJ0 memory_wait` (to go: OMM2).
  - **The quarantine (OD337 (2)):** `AIA object_cleanup` and `IOMMU object_cleanup`, labelled `exception 3, OD337` (the parser's form of OD337's
    "exception 3: quarantine (OD337)": `scripts/lock_census.py`'s `ALLOWED_BY` accepts `exception N, ODnnn`). They are the destroyer's 6.3 step 1 for a
    device domain (`iommu::closed`), a vector (`iommu::vector_closed`) and a wired interrupt (`aia::release`), run at once on the destroyer's path
    (IOMMU-SPEC 6.3 unchanged). **This ticket is the one owner of those rows**: no later ticket relabels them, and ODL3's audit keeps them.
  - A row of any other covered class the PR's gate census shows on the five paths, moved from the call paths where the work ran before (the memory
    classes' refills are in the refill column and need none; `TT` and `PI` are gone with thread-tables). The PR lists each with its source row.
- **Removed** (the take moved; the call takes none of its own):
  - `OBJ0 THREAD_YIELD` (the killed yielder's end, TTB2's analysis, now `thread_end`; the slow return, now `return_tail`);
  - `OBJ0 THREAD_INTERRUPT`, `THREAD_SUSPEND`, `THREAD_RESUME` (TTB3 took their own takes and relabelled them `to go: ORG5`);
  - the burial rows of `AIA` and of `IOMMU` (16 each, all `to go: OD326`): `CHANNEL_READ`, `HANDLE_CLOSE`, `HANDLE_DUPLICATE`, `JOB_KILL`,
    `OBJECT_GET_INFO`, `OBJECT_SIGNALS`, `PORT_CREATE`, `PORT_UNBIND`, `PORT_WAIT_MANY`, `PROCESS_EXIT`, `PROCESS_KILL`, `PROCESS_MAP`,
    `PROCESS_SELF`, `collector`, `page_fault_full`, `return_tail` (32 rows). Their takes are now on `object_cleanup`.
  - `FUTEX_WAKE`'s `OBJ0` row stays (its SHARED key's section is the call's own: to go: IPF3).
- **Sites:** no take site is added or removed (only `census::enter_off` calls).

## 3. A shared noise for the "takes no global lock" tests

New suite helper `census_noise()` (`init/src/bin/suite.rs`, beside `lock_census_counts_by_path`), run by every later `*_take_no_global_lock` test
inside its measured window: on another process, (a) kill a process whose thread loops `thread_yield`; (b) `thread_write_state` (GENERAL) on a suspended
thread, then resume it; (c) a first FP use and a first vector use on a thread that is then moved to another hart (as the FP migration tests do) and uses them again;
(d) close the last handle of a pager's channel end while a thread waits on one of its pages; (e) close a device domain and a granted vector
(skipped with a line on a machine with no IOMMU). TTB3's `thread_calls_take_no_global_lock` gains it in this PR; ORG4, ODV2, ODV3, OMM3, OLF1 to OLF4
use it when they write theirs.

## Acceptance, written first

- **Suite `incidental_work_has_its_own_paths`** (new): 200 rounds of `thread_yield`, `thread_suspend`/`thread_resume`/`thread_interrupt` on a thread
  of another process, and `object_signals`, with `census_noise()` running on another hart. `debug_stat` 351: `OBJ0` on `THREAD_YIELD`,
  `THREAD_SUSPEND`, `THREAD_RESUME`, `THREAD_INTERRUPT` does not rise; `AIA` and `IOMMU` on `OBJECT_SIGNALS` do not rise; entries of `thread_end`,
  `object_cleanup` and `fp_slow` rise (the noise ran). Fails today (`THREAD_YIELD` 0.0002 `OBJ0` per entry in the census).
  Negative control: a build feature `fault-census-no-thread-end` drops the `thread_end` wrap; the test fails on `THREAD_YIELD`.
- **Kernel test `census_paths_restore_the_tag`** (`smp_tests.rs`, beside `census_reap_has_its_own_path`): on `path_200`, call each wrapper of section 1
  that a kernel thread can reach (`object_cleanup`'s around a `notify_held` with nothing to do, `memory_wait`'s and `thread_end`'s around a closure that
  takes a test lock); after each, the hart's tag is `path_200` again and the test lock's take is counted on the wrapper's path.
- The epic gate's census passes with the rows of section 2.

**Review.** **Fable** (it touches the trap entry and return, the FP slow ways and the lifecycle's end: lock-path files, `lock-audit.md` rule 6).
**PR.** One PR into `epic/obj0-registry`, the epic's first.
