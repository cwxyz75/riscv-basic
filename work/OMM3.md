---
id: OMM3
kind: slice
title: "obj0-memory 3: the memory calls and the user page-fault path with no OBJ0: handles resolved under an epoch, processes by their headers and end words, memory-only sections, a fault branch of the trap with no lock"
area: kernel
horizon: long
complexity: H
change_risk: H
epic: obj0-memory
blocked_by: [OMM2]
refs: [OMM0, ORG4, ORG5, MLK3, OD326, OD276, OD337, OD316, OD283, OD284, OD285, OD290, OD291, T215, T335, PT2, KW1, X7, Q-b12, SCHED-SMP-SPEC, KERNEL-V1-SPEC, docs/records/notes/2026-12-08-obj0-inventory-memory.md]
---

**What.** Every `OBJ0` take of LA5's rows M01 to M22, M28, M29, M30 (the page-fault arm), M31, M37, M40 to M42, and X2's
`pager_create_vmo` and `job_set_nonpaged`; the pairs P1 to P5, P10, P13, P14. After OMM1 and OMM2 no state these calls touch is
`UserState`'s except the handle tables, the objects and the process table; this slice reads those with no lock (OD276, PT2) and
deletes the sections. **No new lock.** It is the epic's riskiest slice (the trap path): the hand-started smoke follows it (OMM0).

**It uses from the registry epic** (on `main` before this epic, OD337 (1)): lock-free handle lookups over the registry's shared slot cells, the
object-creation pattern of `kcore::ipc_hot` with no `OBJ0`, the kernel table as `HtCell` 0 (LA3 O8), `notify` with no cleanup, **ORG4's `CallCx`,
`dispatch_view` and `free_of_obj0`** (X2: the dispatcher's take), and `AsCell::killed`/`exit_code`/`ending()` with the lock-free `killed_now`. And
from MLK3 the `reclaim_pass` census path: the reclaim and swap passes a refused call runs are not on the call's path, so this ticket deletes every
memory call's row (the five `VMO_*` rows included).

## 1. The caller, handles, processes

- **The caller is ORG4's `CallCx`** (review M8: the plan's one caller with no `OBJ0`; no `user::Caller` is written): its `pid` (`own_pid()`, TTB1, no
  lock), its `AsCell` and `HtCell` (the own record's binding, no lookup) and its job (`proc_head(pid, &pin).job()`, `kernel/src/user/mod.rs:116`). It is
  valid for the call: the process outlives its running thread (`hot.rs`'s module comment). The memory calls keep their routes (`syscall_special` to
  `process_call`, `direct_call` for `vmo_read`, `vmo_write`, `vmo_commit`; re-review minor 3) and use the `CallCx` `dispatch_call` passes them; only
  `pager_create_vmo` and `job_set_nonpaged`, which reach `object_call`, join `free_of_obj0`. `caller_pid(s)` (`calls.rs:1701`) and the `procs.get(&me)` of every memory function go. Below, "the caller" is `CallCx`'s.
- **Handles.** The typed resolvers `ipc::vmo_of`, `vmo_and_rights` (`ksys`), `process_of`, `pager_of`, `swap_of`, `job_of`,
  `resource_of`, `payer_of` take `(&dyn SlotCells<KObj>, &dyn Lookup, ...)` instead of `(&Kobjs, &dyn Lookup, ...)`, as
  `channel_write_checks` already does (`kcore/src/ipc.rs:1949`), and are called inside one `klock::kdomain::pin()` with
  `obj_shared()?.cells()` and the caller's `HtCell` as the lookup. A lookup takes no `HT` (OD276).
- **A target process.** `process_of` gives its pid (immutable in the object); its space is a walker's share `proc_space(tpid)`
  (`mod.rs:128`, PT2); its job is `proc_head(tpid).job()`; "is it ending" is `AsCell::ending()` (ORG4). `procs.get`,
  `procs.contains_key`, `Process::exit_code` and `killed` are not read by any memory path after this slice.
- **Locks.** `HT`: the caller's table only, and only where a handle is inserted (`vmo_create_child`, `pager_create`,
  `pager_create_vmo`, `resource_swap`, a second process handle of `process_clone_region`), through `TableLocks::of_cell(cx.ht)`.
  `AS`: `AsLocks::of_cells(&[cx.aspace, target share])`, ascending pid, at most two (amendment 2026-12-04 (a)). Then the memory
  session. No `procs` borrow remains in `TableLocks` or `AsLocks` (`kernel/src/user/htlocks.rs`, `aslocks.rs`): P13's "the index and
  the records change together under the big lock" stops being relied on, because nothing reads a record.
- **Object creation** (the child VMO, the swap object, the pager's channel pair and object, `pager_create_vmo`'s VMO): with
  `kcore::ipc_hot`'s creates under the caller's `HT` and one pin, `payer_take` / `payer_give` around them (`ipc_hot.rs:1457`, `:1489`,
  `vmo_object_create` `:1646`, `channel_create` `:1547`), plus two new creates in the same file, `pager_object_create` and
  `swap_object_create`, written as `vmo_object_create` is. `pager_create`'s kernel end goes into `ktable` through the registry
  epic's kernel-table accessor; OMM1's `end_obj` is read from it.

## 2. The sections

- **Memory-only sections** (M12's take, next-owner, finish, walk next and end, snapshot begin; M13; M14; M41): a new
  `mem_section(f)` in `calls.rs`: interrupts off, no space (`AsLocks::none()`), `vmofam::Session::call()` (or `local()` for the
  copy sync and `look_abandon`), and a new `ksys::MemCtx { spaces, me, mem, machine }` with no `objs` and no `procs`.
  `ksys::vmo_range_take`, `vmo_range_next_owner`, `vmo_range_finish` (`ksys/src/proc.rs:680`, `:701`, `:821`),
  `walks::walk_next_in`, `walk_end_in`, `snapshot_walk_begin`, `copy_next_in` (`ksys/src/walks.rs:212`, `:227`, `:243`, `:265`)
  take a `MemCtx`. `range_section` and `copy_section` are deleted (their names leave the `OBJ0` entry-point list). `me` comes from
  `CallCx` where `must` is true; `must == false` sections use none.
- **`process_map`'s small path** (`calls.rs:982`, `Attempt::Small` -> `process_table_call`; ORG4 names it this ticket's): it runs as the other
  begin sections below, with no `process_table_call` section.
- **The begin sections** (M01, M02, M03's three memory calls, M04 to M11, M15 to M22, X2) become: `CallCx`, the pinned resolve, the
  `HT`/`AS` locks named above, the session. The memory calls' `ksys` functions that resolve take a new `ksys::CallCtx { cells: &dyn
  SlotCells<KObj>, pid, job, spaces, mem, machine }` (the `ksys` side of `CallCx`, built from it by `dispatch_view`) in place of `ksys::PCtx`
  (`ksys/src/proc.rs:131`); `PCtx` stays, unchanged, for LA6's calls until the lifecycle epic.
- **A LARGE `vmo_create`** (`syscall_special`, `vmo_create_large_call`, `large_section_asking`, `calls.rs:884-960`; review M1: ORG4 relabelled its row
  `to go: OMM3`): each 2 MiB block's section becomes a memory-only section (`mem_section`, section 2) over `CallCx`, with the object made by
  `vmo_object_create` under the caller's `HT`; the block's `PALLOC` take is in the refill column (MLK2, amendment (k)). `large_section_asking` leaves the
  `OBJ0` Sites list. The call keeps its `syscall_special` route and uses the `CallCx` it is passed.
- **The checks of a target (P3).** `ready_target`, `process_unmap_step`, `process_protect_step`, `process_sync_icache`
  (`ksys/src/proc.rs:912` and its callers) read `target.ending() != 0` (BAD_STATE, as today); a caller whose own `ending()` has bit 0
  stops the steps and the end still runs (as `caller_pid(s)?` did).
- **P5, the stranger look** (`ksys/src/proc.rs:614`, called from `vmo_range_begin`, `supply_sides`, `child_source`): the callback
  becomes `|o| { let pin = kdomain::pin(); proc_head(o, &pin).map(|h| h.job()) }`, run inside the family's lock. A pin is not a lock
  and is in no order; interrupts are off already. A process gone meanwhile is skipped (it maps nothing now, PT2), as today.
- **M17** `pager_query_dirty`: the runs are written into a kernel `Vec` reserved before the family section (at most 256 runs of 16
  bytes), and copied to the caller after the section, under the caller's `AS` alone.
- **M28, M29, X4's need slot.** `vmofam::take_need` and `put_need` (`kernel/src/vmofam.rs:1070`, `:1080`) are called directly (MLK3:
  the per-thread need slots need no store lock), and `fence_restart`'s `killed_now` (`trap.rs:2025`) is ORG4's lock-free read: OMM2 made both so
  as OMM1 did for `pager_after_call`.

## 3. The fault path (M30, M31, M37, M40, M42)

- **A branch of its own in the trap.** In `kernel/src/arch/riscv64/trap.rs:trap_handler_inner`, before the last `else` (`:678`): a
  page fault (cause 12, 13, 15) **from user mode** that the quiet path refused, with the scheduler `ready`, runs as the system call
  branch does (`:654`): `census::enter(FAULT_FULL)`, `fp::entry_save(frame)`, `trap_body(frame)` (to `user_trap` and
  `user_page_fault`), then `user::return_tail(frame)` only when `thread::need_resched_pending()`, `heap::needs_service()` or
  `!user::return_to_user_is_quiet(None)`. **No `bkl::lock`.** The last `else` keeps every other trap (LA6's F4).
- **Inside.** `resolve_user_fault` (`trap.rs:1722`) drops its two `bkl::released` wrappers (nothing is held); `pager_wait` and
  `fence::wait` are OMM1's and OMM2's; `user_page_fault`'s `cow_sync` runs with nothing held; `raise_fault` (`:1919`, M32) keeps its own
  `any_state` (exception delivery, LA6's state; per unresolved fault): the lifecycle epic's.
- **The quiet fault's copy sync (M31).** `page_fault_quiet` (`trap.rs:1294`) calls `cow_sync_fault()` instead of
  `bkl::in_trap(cow_sync)`; `NOTICE_PENDING` leaves its trigger in OMM4 (notices go to the deferred thread).
- **Switch points on a fault's path (M37, M40).** `Between::Switch` (`calls.rs:point`) becomes `thread::preempt_point()` (interrupts are
  off on a fault's path: a switch at a defined point, X7, with no lock held; a debug assertion says the held stack is empty), and
  `copy_sync_point` takes the `Between` of its caller: `Switch` on a fault, `Window` on a call's tail. X7 ("a page fault's path takes no
  window") holds. `bkl::released` loses its last memory callers.
- **P10.** Nothing in `resolve_user_fault_once` reads `UserState`, so the full path's repetition needs no lock.

## 4. The pairs

- **P1 (Q-b12, owner answer 12).** A `vmo_write` (and `vmo_read`, `vmo_commit`) is linearised at the handle lookup: the resolve in one
  pin gives the VMO id; a close that completed before the lookup gives BAD_HANDLE; one that completes after does not stop the call. A
  VMO's id is never reused (`pages(id)` is `None` for a dead VMO: BAD_HANDLE). SYSCALLS.md's `vmo_read`, `vmo_write` and `vmo_commit`
  say so (reference, changed with the code).
- **P2.** `tables_current`'s generation check (`map_final`) re-resolves with the pinned lookup and reads the target's presence as
  `proc_present(tpid)` and `ending() == 0`: fix (b) as today, with no lock under it.
- **P3, P5, P13** as above. **P4**: every section after the begin is a memory-only section (fix (a)/(c) of the inventory).
  **P14**: unchanged (the count is a statistic).

## 5. Allow-list rows removed

`OBJ0` rows (26): `VMO_READ`, `VMO_WRITE`, `VMO_COMMIT`, `VMO_DECOMMIT`, `VMO_SET_SIZE`, `VMO_CREATE_CHILD`, `VMO_CREATE` (LARGE), `PROCESS_MAP`,
`PROCESS_UNMAP`, `PROCESS_PROTECT`, `PROCESS_MAP_INFO`, `PROCESS_CLONE_REGION`, `PROCESS_SYNC_ICACHE`, `PAGER_CREATE`, `PAGER_CREATE_VMO`,
`PAGER_SUPPLY`, `PAGER_FAIL`, `PAGER_QUERY_DIRTY`, `PAGER_WRITEBACK_BEGIN`, `PAGER_WRITEBACK_DONE`, `SWAP_ATTACH`, `SWAP_DONE`, `RESOURCE_SWAP`,
`JOB_SET_NONPAGED`, `page_fault_quiet`. The NO_MEMORY retries' reclaim and swap passes are on MLK3's `reclaim_pass` path (`OBJ0 reclaim_pass`: to go:
OMM4) and the pager and fence waits take no `OBJ0` since OMM1 and OMM2, so none of these rows keeps a take. `OBJ0 page_fault_full` is relabelled
`to go: OLF2`: its one remaining take is `trap.rs:raise_fault`'s exception delivery (M32). A row of the 26 that the checkpoint smoke still shows means
this PR is not done (no relabel). Sites: the entry points `range_section`, `copy_section`, `large_section_asking` leave the `OBJ0` list; the count
drops by every `locked_state`/`any_state` of M01 to M22, M28, M29, M41, the LARGE create's sections and the trap's `bkl::lock` for faults (the PR
states the number).

## Acceptance, written first

- **Suite** `memory_calls_take_no_obj0` (census, `debug_stat` 351; ORG5's `census_noise()` in the window): on two harts, 500 each of `process_map`
  then `process_unmap`, `process_protect`, `process_map_info`, `process_clone_region`, `vmo_decommit`, `vmo_read`, `vmo_write`, `vmo_commit` (with a
  forced NO_MEMORY retry: the pass's takes land on `reclaim_pass`), a LARGE `vmo_create` of 4 MiB, `pager_supply` and `pager_fail` from a user pager,
  `swap_done` from a user swap server; the `OBJ0` cell of each path does not move. Skipped with a line when the census is off.
  Negative control: a kernel built with the feature `fault-omm3-resolve-locked` (the pinned resolve of `map_plan` wrapped in
  `bkl::section`) must fail the test on `PROCESS_MAP`.
- **Suite** `pager_faults_take_no_obj0`: 512 faults on absent pages of a user pager's VMO on two harts, the pager on a third; the
  census cell (`OBJ0`, `page_fault_full`) does not move. And `snapshot_faults_take_no_obj0`: 512 first writes to pages of a VMO with a
  SNAPSHOT child (the logged-copy quiet faults, M31): (`OBJ0`, `page_fault_quiet`) does not move.
- **Suite** `vmo_write_after_close_is_linearised_at_lookup` (Q-b12): a writer loops `vmo_write` while another thread closes the last
  handle; every write either succeeds or answers BAD_HANDLE, and none succeeds after the close's return was observed by the writer
  (it reads a flag the closer sets after its close).
- The existing memory, pager, swap, SNAPSHOT, map, unmap, protect and map-info suites stay green; `map_fixed_replace_is_atomic`
  in particular (the replace's sections, M05).

**Review.** **Fable**, in this PR (the trap path, the order of `HT` and `AS` with no lock above them, the epoch reads).
**Smoke.** The epic's one hand-started smoke follows this PR (`gh workflow run ci.yml --ref epic/obj0-memory`).
**PR.** One PR into `epic/obj0-memory`.
