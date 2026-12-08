---
id: ORG5
kind: slice
title: "obj0-registry 0: census paths for the shared work every call can run: the FP slow save, the slow return, a thread's end and teardown, the cleanup and reaps; the burials' AIA and IOMMU on one path (OD337 quarantine)"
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
This slice gives that work census paths of its own, on two grounds, each stated for its paths (re-review minor 6):
- **trap paths of (g)**: amendment (g) names "the return to user mode" and "FP trap" as paths of their own. The slow return (`return_tail`, wherever it
  runs) and the FP and vector slow ways at a trap's entry and return (`fp_slow`, which save another thread's state from the unit and set up the
  thread's own claim) are that trap work, not the call's;
- **shared work under (j)** ("shared work that the code already does, moved to a census path of its own, keeps its rows on the new path"), as #913
  (`switch_reap`) and #914 (`call_tail_drain`) did: a thread's end and a teardown that a kill made (`thread_end`: work done to end the process, not the
  call the thread was in) and the cleanup and reaps of other calls' destructions (`object_cleanup`). **It changes no lock, no take and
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
| `object_cleanup` (new) | the shared cleanup and reaps: `notify_held` (`kernel/src/user/wake.rs:277`: `cleanup_dead`, the pager reap `reap_closed_channels`, the job-channel reap `reap_closed_job_channels`), `cleanup_dead_held` (`:309`) and every arm of `bury` (`wake.rs:342`); after ORG1, every call of `user::destroyed` and the counter-gated reaps | **the `bkl::ensure(...)` calls themselves**, so `OBJ0`'s acquisition is on the path too: `bkl::ensure(notify_held)` in `notify_with` (`wake.rs:256`) and `bkl::ensure(cleanup_dead_held)` in `cleanup_dead` (`:305`); and `bury`'s body for the burials reached inside other sections. ORG1 keeps the wrap on `user::destroyed` and the reaps when it moves them |

**What is not moved, and why** (re-review C (a)): every path above is work done for others (another thread's end, another call's destruction, the
saves and restores a switch made necessary). A wait a call makes for the page its own copy needs (a pager wait, a walk's fence, `fence_restart`,
`pager_after_call`) and the thread's own copy sync (`copy_sync`, LOCK-ALLOW's note on `call_tail_drain`: "the thread's own copies ... stays on the
call's path") are the call's own work, not shared work under (j), and stay on the call's path: ORG4 relabels the rows of the calls that can reach a
pager or fence wait `to go: OMM2`, and converts `copy_sync`'s section itself (ORG4 section 1).

## 2. Rows (`docs/reference/LOCK-ALLOW.md`, in this PR)

- **Added** (moved takes, (g) and (j) as section 1 says; each with the ticket that removes it or the exception that keeps it):
  - `OBJ0 fp_slow` (to go: OLF2), `OBJ0 thread_end` (to go: OLF3), `OBJ0 object_cleanup` (to go: OLF4: the last arm owner, the exception arm; ODV3,
    OMM1 and OLF3 take their arms' sections out before it).
  - **The quarantine (OD337 (2)):** `AIA object_cleanup` and `IOMMU object_cleanup`, labelled `exception 3, OD337` (the parser's form of OD337's
    "exception 3: quarantine (OD337)": `scripts/lock_census.py`'s `ALLOWED_BY` accepts `exception N, ODnnn`). They are the destroyer's 6.3 step 1 for a
    device domain (`iommu::closed`), a vector (`iommu::vector_closed`) and a wired interrupt (`aia::release`), run at once on the destroyer's path
    (IOMMU-SPEC 6.3 unchanged). **This ticket is the one owner of those rows**: no later ticket relabels them, and ODL3's audit keeps them.
  - A row of any other covered class the PR's gate census shows on the four paths, moved from the call paths where the work ran before (the memory
    classes' refills are in the refill column and need none; `TT` and `PI` are gone with thread-tables). The PR lists each with its source row.
- **Removed** (the take moved; the call takes none of its own):
  - `OBJ0 THREAD_YIELD` (the killed yielder's end, TTB2's analysis, now `thread_end`; the slow return, now `return_tail`);
  - `OBJ0 THREAD_INTERRUPT`, `THREAD_SUSPEND`, `THREAD_RESUME` (TTB3 took their own takes and relabelled them `to go: ORG5`);
  - the burial rows of `AIA` and of `IOMMU` (16 each, all `to go: OD326`): `CHANNEL_READ`, `HANDLE_CLOSE`, `HANDLE_DUPLICATE`, `JOB_KILL`,
    `OBJECT_GET_INFO`, `OBJECT_SIGNALS`, `PORT_CREATE`, `PORT_UNBIND`, `PORT_WAIT_MANY`, `PROCESS_EXIT`, `PROCESS_KILL`, `PROCESS_MAP`,
    `PROCESS_SELF`, `collector`, `page_fault_full`, `return_tail` (32 rows). Their takes are now on `object_cleanup`.
  - `FUTEX_WAKE`'s `OBJ0` row stays (its SHARED key's section is the call's own: to go: IPF3).
- **Sites:** no take site is added or removed (only `census::enter_off` calls).
- **Labels.** Amendment (j) labels a moved row with its exception (2 or 3). The `OBJ0` rows added here carry `to go:` the ticket that removes the take
  instead, because `OBJ0` is deleted, not allowed; that is the allow-list's existing rule for `OBJ0` (LOCK-ALLOW: "`OBJ0`, `JOBS` and `PI` are deleted,
  not narrowed"). The quarantine rows carry exception 3 (OD337 (2)).

## 3. A shared noise for the "takes no global lock" tests

New suite helper `census_noise()` (`init/src/bin/suite.rs`, beside `lock_census_counts_by_path`), run by every later `*_take_no_global_lock` test
inside its measured window: on another process, (a) kill a process whose thread loops `thread_yield`; (b) `thread_write_state` (GENERAL) on a suspended
thread, then resume it; (c) a first FP use and a first vector use on a thread that is then moved to another hart (as the FP migration tests do) and uses them again;
(d) close the last handle of a pager's channel end while a thread waits on one of its pages; (e) close a device domain and a granted vector
(skipped with a line on a machine with no IOMMU); (f) **a victim that blocks in a call and is suspended there** (re-review major 1): a thread of another
process blocked in `object_wait`, `port_wait_many` and `channel_call` in turn is `thread_suspend`ed, its wait's object signalled, and resumed, so its
`suspend_blocks` runs on those paths; (g) **a victim that copies into a shared VMO**: `channel_read`, `socket_read` and `port_wait_many` into a buffer
mapped in two processes, so its `copy_sync` runs on those paths. The noise's victims run on the paths a test measures (not only `thread_yield`), so the
test, not only the gate, sees a take that is still there. (f) takes no `OBJ0` once TTB3 made `suspend_blocks` lock-free (before this epic); (g) takes
it on the copying calls' paths until ORG4 converts `copy_sync`, and this ticket's own test measures no such path. TTB3's `thread_calls_take_no_global_lock` gains it in this PR; ORG4, ODV2, ODV3, OMM3, OLF1 to OLF4
use it when they write theirs.

## Acceptance, written first

- **Suite `incidental_work_has_its_own_paths`** (new): 200 rounds of `thread_yield`, `thread_suspend`/`thread_resume`/`thread_interrupt` on a thread
  of another process, and `object_signals`, with `census_noise()` running on another hart. `debug_stat` 351: `OBJ0` on `THREAD_YIELD`,
  `THREAD_SUSPEND`, `THREAD_RESUME`, `THREAD_INTERRUPT` does not rise; `AIA` and `IOMMU` on `OBJECT_SIGNALS` do not rise; entries of `thread_end`,
  `object_cleanup` and `fp_slow` rise (the noise ran). Fails today (`THREAD_YIELD` 0.0002 `OBJ0` per entry in the census).
  Negative control: a build feature `fault-census-no-thread-end` drops the `thread_end` wrap; the test fails on `THREAD_YIELD`.
- **Kernel test `census_paths_restore_the_tag`** (`smp_tests.rs`, beside `census_reap_has_its_own_path`): on `path_200`, call each wrapper of section 1
  that a kernel thread can reach (`object_cleanup`'s around a `notify_held` with nothing to do, `thread_end`'s around a closure that
  takes a test lock); after each, the hart's tag is `path_200` again and the test lock's take is counted on the wrapper's path.
- The epic gate's census passes with the rows of section 2.

**Review.** **Fable** (it touches the trap entry and return, the FP slow ways and the lifecycle's end: lock-path files, `lock-audit.md` rule 6).
**PR.** One PR into `epic/obj0-registry`, the epic's first.
