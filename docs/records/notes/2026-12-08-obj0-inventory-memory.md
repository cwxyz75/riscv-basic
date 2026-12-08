# OBJ0 inventory: memory (LA5)

Written 2026-12-08 by the engineer of LA5, from the code of `main` at `7945b689` (before the epic `lock-audit` lands: `irq::without` is still
the name of the helper that takes `OBJ0`, and the class `PROCS` still exists). A new note, documentation only, written by reading the code: no boot and
no test was run. It **describes and proposes; it chooses nothing**. The choice of each fix belongs to the fix plan, with the owner. Where the code
could not settle a question the record says **open** and asks it (section 6 gathers them).

Form: the five sections of LA0 ("What every inventory contains"): 1 the sections, 2 the state, 3 the two-step pairs, 4 the other locks taken
inside `OBJ0`, 5 the candidate homes. Sites are named `file:function`, never by line. Ids (`M`, `F`, `P`, `H`) are for cross-reference inside this
record only.

## 0. Scope, method and counts

**Scope** (LA5 in LA0): the calls `vmo_read`, `vmo_write`, `vmo_commit`, `vmo_decommit`, `vmo_set_size`, `vmo_create_child`, `process_map`,
`process_unmap`, `process_protect`, `process_sync_icache`, `process_map_info`, `process_clone_region`, `pager_create`, `pager_create_vmo`,
`pager_supply`, `pager_fail`, `pager_query_dirty`, `pager_writeback_done`, `pager_writeback_begin`, `resource_swap`, `swap_attach`, `swap_done`,
`job_set_nonpaged` (23 calls); every way `page_fault_quiet` hands a fault to the full path and what the full path does under `OBJ0`; the
copy-on-write log's sync (`calls::cow_sync`); the state the ticket names (the pagers' wait table and woken list, the swap areas, the room waits, the
walkers of a SNAPSHOT's fence).

**The grep** (the entry points of LA0, over the files where the area's code lives; comment lines excluded):

```
grep -nE 'bkl::(lock|try_lock|ensure|in_trap|in_trap_uncharged|reacquire)\b|irq::without|\bwith_state\(|\bany_state\(|\blocked_state\(|\bwith_caller(_opt)?\(' <file>
```

| File | Matches | In this record (section 1) | Cross-listed (LA3's sites that a memory call passes through; section 1, table X) | Other inventories (not listed) |
|---|---|---|---|---|
| `kernel/src/user/calls.rs` | 52 | 35 in 29 functions | 1 (`large_section_asking`) | 16 (LA6: `process_create`, `process_start`, `process_kill`, `process_stop`, `thread_spawn`, `thread_interrupt`, `exception_channel_call`, `act_on_resolution`, `exception_resume_call`, `thread_suspend_call`, `thread_resume_call`, `thread_state_call`, `thread_set_sched`, `job_set_sched`, `job_kill` (2)) |
| `kernel/src/user/fence.rs` | 5 | 5 in 3 functions | 0 | 0 |
| `kernel/src/user/waits.rs` | 37 | 11 in 3 functions | 1 (`call_reply`: the pager-need slot read of a `channel_call`) | 25 (LA3: `signals_now`, `port_obj_of`, `touch_port_obj`, `admit_caller`, `register_wait_kind`, `in_process*`, `object_wait`, `port_may_wait`, `port_block`, `channel_call`, `call_reply` (4 more); LA6: `futex_*`) |
| `kernel/src/user/trap.rs` | 33 | 9 in 6 functions | 8 (`dispatch` 1, `object_call` 6, `retain_dtb` 1) | 16 (LA3: `finish_read` 2, `debug_stat_call` 2, `last_windows_call`, `watch_call`, `lock_stat_call`, `debug_phys_of`, `tally_verdicts`, `debug_write_check`, `debug_write_call`; LA6: `apply_pending_regs`, `activate_current_slow`, `activate_current_slow_held`, `hart_call`, `quiet_sleep`) |
| `kernel/src/user/wake.rs` | 20 | 2 in 2 functions | 7 (`notify_with` 1, `cleanup_dead` 1, `cleanup_dead_held` 5) | 11 (`collect_wakes`, `wakes_owed`, `bury`'s other three arms, `run_deferred_teardowns` 3, `wake_threads_of`, `request_kill_held` 2: LA3 and LA6) |
| `kernel/src/ledger.rs` | 1 | 1 (`read`) | 0 | 0 |
| `kernel/src/arch/riscv64/trap.rs` | 1 | 1 (`trap_handler_inner`, the page-fault arm of its last branch) | shared with LA6 (the same bracket serves every other trap from user mode) | 0 |
| `kernel/src/user/mod.rs` | the helpers' own bodies, and 2 sites | 2 (`pager_leftovers`, `job_ledger`: leak counters read by tests) | 0 | the rest: LA3, LA6, boot, tests |
| `kernel/src/user/kobjects.rs` | 2 sites of interest | 0 | 2 (`write_with_vmo`, `ktable_readonly_vmo`: boot-time kernel-made VMO objects) | the rest: LA3 |

**Total: 66 takes of `OBJ0` in 47 functions are in this record's scope** (35 + 5 + 11 + 9 + 2 + 1 + 1 + 2). Another 19 takes are cross-listed in table X
(owned by LA3 or boot, and passed through by a memory call). Every one of the 66 appears as a row in section 1 (table M, ids `M01` to `M48`; a row may
cover several takes of one function: the "Takes" column says how many), and every function of the first column's list is in a row. The
census of LA1 will give the same list as `scripts/lock_census.py sites --list`; this record's list is to be diffed against it when it exists (that diff
is not part of this ticket).

**Not entry points but reached by the same holds** (no row of their own): `bkl::released` (a release and a `reacquire` of the whole depth), used by
`trap.rs:resolve_user_fault` (twice), `waits.rs:pager_wait` and `calls.rs:copy_sync_point`; `bkl::flush_wakes` (a release and a take of the whole depth
when a wake is owed), used by `pager_wait`, `fence`'s and `raise_fault`'s callers; `bkl::holds`/`bkl::held` (tests only).

**How to read the "reached by" column.** *Call* is a system call by name; *fault* is a user page fault the quiet path did not resolve; *idle* is the
idle loop of a hart (`thread.rs:idle_main`, background); *trap tail* is the tail of a call or fault in the trap handler. "Per call" means once for each
entry of that call; "per batch" and "per visit" are loops inside one call.

## 1. The sections

### 1.0 What a "take" is in this code

Every row but the exceptions takes `OBJ0` through `locked_state` or `any_state` or `with_state` (all end in `irq::without` or run inside one that is open).
`with_state` takes none itself: it asserts the lock is held; a row that lists it is reached only inside an open hold. `any_state` runs `with_state`
if this hart holds `OBJ0`, else `locked_state`. The state is `UserState` (`USER`), a single `&mut` in debug builds guarded by `STATE_OPEN`.

The memory calls are organised as **a sequence of short holds with nothing held between them**, joined by `irq::window()` (a preemption point) or by a
switch point. The ticket's pairs (section 3) are mostly at these joins. Beneath each hold the call takes `HT`, `AS` and the memory locks (section 4); the
copies of `vmo_read`, `vmo_write`, `vmo_commit`, the walks' visits and the page faults' resolves already take **no** `OBJ0`.

### 1.1 Table M: the sections of the area

Columns: **Id**; **site** (`file:function`); **takes** (how many entry-point calls the function has, and the form); **reached by**; **reads / writes** (state
under `OBJ0`; the memory state is under its own locks and is listed in section 2 only where correctness leans on `OBJ0`); **frequency** of the take.

#### Data calls: `vmo_read`, `vmo_write`, `vmo_commit`

| Id | Site | Takes | Reached by | Reads / writes | Freq |
|---|---|---|---|---|---|
| M01 | `kernel/src/user/trap.rs:vmo_resolve` | 1, `locked_state` | call `vmo_read`, `vmo_write` (`direct_call` -> `vmo_rw_call`) | reads the caller's pid (the hart's published pid, else `threads[tid].pid`), `procs[pid].handles` (the handle's object `KObj::Vmo(id)` and rights), `procs[pid].aspace`; writes the reference count of the address-space cell (an `Arc` clone) | per call |
| M02 | `kernel/src/user/trap.rs:vmo_resolve_rights` | 1, `locked_state` | call `vmo_commit` | as M01 without the cell: the VMO id and the handle's rights (`ksys::vmo_and_rights`) | per call |

The copy (`vmo_rw_locked`, under the caller's `AS` and the memory locks) and the zeroing (`vmo_commit_locked`) take no `OBJ0`. `put_need_back` (the
pager need a copy met, put in the store's slot) takes `VMOSTORE` only.

#### Mapping and VMO-object calls

| Id | Site | Takes | Reached by | Reads / writes | Freq |
|---|---|---|---|---|---|
| M03 | `kernel/src/user/calls.rs:process_table_call` | 1, `locked_state(process_table_locked)` | call `vmo_create_child`, `process_sync_icache`, `resource_swap`; and a small `process_map` / `process_clone_region` (`Attempt::Small`). Its other callers belong elsewhere (`process_self`, `process_clone_handles`: LA6; `memory_pressure_create`, `object_get_info`, `object_set_name`: LA3) | reads the caller's record (`handles`, `job`) and, for `process_sync_icache`, the target's (`exit_code`, `killed`, `aspace`); resolves handles in `objs`; **writes** `objs` (the child VMO object, the swap object), the caller's handle table (a new handle), `walkers` (room for 2 and a record for a SNAPSHOT's source and child), the machine's deferred snapshot. After the section: `snapshot_run` (M12) for a SNAPSHOT | per call (and a second take after `map_plan`'s for a small mapping, see M06) |
| M04 | `kernel/src/user/calls.rs:process_replace_call` | 1, `locked_state(map_plan)` | call `process_map` with `REPLACE` | as M06's plan | per call |
| M05 | `kernel/src/user/calls.rs:replace_section` | 1 per section, `locked_state` | call `process_map` with `REPLACE`: the begin, each clearing step, the end, the abort | begin and end resolve the handles (`procs[caller].handles`, `procs[target].job`, `exit_code`, `killed`); steps and the abort use the target named by the begin (`call.tpid`) | begin 1, steps 1 per batch of translations, end >= 1 (it repeats when a page came back), abort 0..1 |
| M06 | `kernel/src/user/calls.rs:map_attempt` | 2, `locked_state` (`map_plan`, `map_final`) | call `process_map`, `process_clone_region` | plan: resolves the handles, `ksys::tables_prepare` (a mapping above `TABLE_CHUNK_PAGES`, 512*64 pages, needs slices); final: `fence::reserve(walkers, 2)`, `tables_current` (re-resolves the handles), `proc_call_prebuilt` (the mapping itself: caller's table `handles` for a second handle of the process, `procs[target].job`); **writes** `walkers` (`fence::register`) for a SNAPSHOT clone; afterwards `snapshot_run` (M12) | a small mapping: plan, then M03: **two takes per call**; a large one: plan + M07 slices + final (+ M08 on failure) |
| M07 | `kernel/src/user/calls.rs:map_build` | 1 per slice, `locked_state(map_slice)` | as M06, large mappings | `caller_pid`; the target `plan.tpid` (taken from the plan, not looked up again); writes the target's space (page tables, charged to the job) | 1 per `TABLE_CHUNK_PAGES` |
| M08 | `kernel/src/user/calls.rs:map_undo` | 1 per slice, `locked_state(map_slice)` | as M06, on a stale or failed plan | as M07 | per slice, rare |
| M09 | `kernel/src/user/calls.rs:process_unmap_call` | 2 forms, `locked_state` (the begin; the `part` closure for each step and each end step) | call `process_unmap` | begin: handles -> `tpid`, `procs[tpid].job` (region limit), `exit_code`, `killed`; steps: `caller_pid`, `procs[tpid].exit_code`, `killed` | begin 1; steps 1 per `UNMAP_STEP_PTES` batch; end steps 1 per `TABLE_CHUNK_PAGES`: **at least 3 per call** |
| M10 | `kernel/src/user/calls.rs:process_protect_call` | 2 forms, `locked_state` (begin; `part` for steps and the end) | call `process_protect` | as M09 | begin 1, steps 1 per batch, end 1: at least 3 per call |
| M11 | `kernel/src/user/calls.rs:map_info_call` (inner `section`) | 1 form, `locked_state`, three phases | call `process_map_info` | begin: handles -> target, region at or after `vaddr`; count: no `UserState` field (the VMO's index only); finish: `procs.contains_key(me)`, then a copy to the caller's buffer | at least 3 per call (1 per `MAP_INFO_SLICE_LEAVES` leaves of the count) |

#### Range calls and the walks that follow a call's first section

| Id | Site | Takes | Reached by | Reads / writes | Freq |
|---|---|---|---|---|---|
| M12 | `kernel/src/user/calls.rs:range_section` | 1 form, `locked_state` | call `vmo_decommit`, `vmo_set_size` (`vmo_range_begin`; per batch A `vmo_range_take`, `vmo_range_next_owner`, C `vmo_range_finish`); `walk_run` (a SNAPSHOT's, a supply's, a writeback's walk: `walk_next_in` per owner, `walk_end_in`); `snapshot_run` (`snapshot_walk_begin`) | **begin** reads the caller's handle and rights, runs the stranger look over `procs[o].job` of every mapping process (a callback inside the family's lock), writes nothing of `UserState`. **Every other closure of this function** (take, next-owner, finish, walk next/end, snapshot begin) reads and writes **only the memory session** (`c.mem`): `ksys::walks` and `ksys::proc`'s steps use no `objs`, `procs`, `spaces` or `me` | begin 1 per call; per batch of `RANGE_STEP` frames: A 1, B 1 per owner step and per `NotYet`, C 1; per walk: 1 per owner step, 1 at the end |
| M13 | `kernel/src/user/calls.rs:range_finish_call` | 1, `locked_state` | the end of `vmo_decommit`, `vmo_set_size` (always run) | the family (`range_end`); `pagers` (`pager_shrunk` fails the waits for pages past a shrink: **writes** F2, F4); then `wake_pager_waiters` (M26) | per call |
| M14 | `kernel/src/user/calls.rs:copy_section` | 1 form, `any_state` | `cow_sync` -> `copy_sync` (see M31, M39 to M42) | the memory session only (`copy_next_in`, `walk_next_in`, `walk_end_in`); `caller_pid(s).unwrap_or(0)` is read and unused | per section of the sync (one per `COPY_SCAN_BUDGET` entries, one per owner step, one per walk end) |

#### Pager and swap calls

| Id | Site | Takes | Reached by | Reads / writes | Freq |
|---|---|---|---|---|---|
| M15 | `kernel/src/user/calls.rs:pager_create_call` | 1, `locked_state` | call `pager_create` | the caller's job and handle room; **writes** `next_pager` (F12), `pagers.pagers` (F1, `create`), `ktable` (both channel ends, F11), `objs` (the channel pair and the pager object), the caller's table (2 handles), the job's charge | per call (lifecycle) |
| M16 | `kernel/src/user/calls.rs:pager_supply_call` | 2, `locked_state` (`pager_supply_first`; `pager_supply_finish`) | call `pager_supply` | first: caller's handles (pager, VMO, source), `walkers` (reserve 1, **register**), the source's mark in its family; finish: **writes** `pagers.supply` (F2, F4: ends the waits for the pages that moved); between them `walk_run` (M12) and, after, `fence::ended` (M22 to M24) and `wake_pager_waiters` (M26) | 2 per call, plus the walk's |
| M17 | `kernel/src/user/calls.rs:pager_query_dirty_call` | 1, `locked_state` | call `pager_query_dirty` | the caller's handles; the VMO's dirty runs (family); **a copy to the caller's buffer inside the hold** (up to 256 runs, 4 KiB, under the caller's `AS`; the buffer is verified first, and the copy may still take a family's locks inside `OBJ0`) | per call |
| M18 | `kernel/src/user/calls.rs:pager_writeback_begin_call` | 1, `locked_state`, then the walk | call `pager_writeback_begin` | handles; the family's `writeback_begin`, `protect_begin`; `walkers` (reserve 1, **register**); then `walk_run` (M12) | per call, plus the walk's |
| M19 | `kernel/src/user/calls.rs:pager_writeback_done_call` | 1, `locked_state` | call `pager_writeback_done` | handles; the family's `writeback_done` | per call |
| M20 | `kernel/src/user/calls.rs:pager_fail_call` | 1, `locked_state` | call `pager_fail` | handles; the family's pager check; **writes** `pagers.fail` (F2, F4); then `wake_pager_waiters` (M26) | per call |
| M21 | `kernel/src/user/calls.rs:swap_attach_call` | 1, `locked_state` | call `swap_attach` | handles (swap, pager, VMO, job); `pagers.exists`; **writes** `swap` (F5: `attach`, the area count); pins the window's frames; the ledger's area. Afterwards `vmofam::swap_mark_all_due` (no `OBJ0`) | per call (admin) |
| M22 | `kernel/src/user/calls.rs:swap_done_call` | 1, `locked_state` | call `swap_done` | handles; `swap.io`, `is_area`; **writes** `swap` (`out_done`, `in_done`), `pagers.supply` / `pagers.fail` (a page brought in or failed), `pagers.supply(area, ROOM_VMO)` for every area (`wake_room`: a write ended); `pager_flush` (**writes** the request channel, F11, F3); then `wake_pager_waiters` (M26) | per swap I/O answered (per page written or read) |
| (via `dispatch`, table X) | `pager_create_vmo`, `job_set_nonpaged`, and `resource_swap` (M03) | | | see X2 | |

#### Fences and pager waits

| Id | Site | Takes | Reached by | Reads / writes | Freq |
|---|---|---|---|---|---|
| M23 | `kernel/src/user/fence.rs:wait` | 2 (`with_state` in the sleep's predicate; `any_state` after the wake) | fault (`user_page_fault`, `Fenced`), call (`fence_restart`, a kernel copy that met the fence: `pager_wait` with `FENCE_PAGER`) | reads `threads[me]` (`fence`, `fence_woken`), `killed_in`; **writes** `threads[me]` (leave: `fence`, `fence_woken`, `fence_prev`, `fence_next`, `fence_lent`), the donation graph (`PI`) | per fenced access, once per wake of the sleeper |
| M24 | `kernel/src/user/fence.rs:enter` | 1, `any_state` | as M23 | reads `WALKS_ENDED` (atomic), `killed_in`; **writes** `walkers[vmo].head`, `threads[me].fence*` (join the list), the donation graph (lend to the walker) | per fenced access |
| M25 | `kernel/src/user/fence.rs:ended` | 2 forms, `any_state` (the wake pass, 16 sleepers a batch; then `unregister`) | the end of a SNAPSHOT clone's walk (`walk_run`), of `pager_supply`, of `pager_writeback_begin` | **writes** `walkers` (take the sleepers off, remove the record), `threads[sleeper].fence*`, the donation graph (revoke each lend); wakes the sleepers by id after the hold | per walk, plus 1 per 16 sleepers |
| M26 | `kernel/src/user/waits.rs:wake_pager_waiters` | 1 per batch of 16, `any_state` | after every pager step that ended waits: M13, M16, M20, M22, `pager_wait`'s loop, `notify_held`, `bury` (pager), `swap_step` | **writes** `pagers.woken` (F4: `take_woken` pops) | per step that ended a wait |
| M27 | `kernel/src/user/waits.rs:pager_wait` | 9 (`any_state` x8, `bkl::ensure` x1) | fault (`user_page_fault`, with `OBJ0` held), call (`pager_after_call`, `swap_make_room`), `fence::wait` | begin: **writes** `pagers.waits` (F2), `pagers.unsent` (F3), the request channel (F11, via `pager_flush`), `swap` (a read of a page out on swap begins: `in_begin`); loop: reads `pagers.waits`, `unsent`, `swap.has_unsent`, `swap.is_area`; the wake predicate (`pager_wait_done`, `killed_now`, `interrupted_now`) runs under `OBJ0` inside the sleep (`wait_deadline_private`: "`ready` runs with interrupts off with the big lock held"); end: **writes** `pagers.waits` (`cancel`), `interrupt` flag (`take_interrupt`) | per page miss of a pager-backed VMO: begin 1 + (1 predicate look + 1 look after each wake) |
| M28 | `kernel/src/user/waits.rs:pager_after_call` | 1, `irq::without(take_need)` | the tail of every call that answered RETRY for a pager page (`user_syscall`) | the pager-need slot of the store (`VMOSTORE`); no `UserState` field | per RETRY call; one load of `PAGER_NEED_PENDING` otherwise |
| M29 | `kernel/src/user/trap.rs:fence_restart` | 3 (`irq::without(take_need)`, `irq::without(killed_now)`, `irq::without(put_need)`) | the tail of `syscall` after a RETRY (every call that a fence or a bounded look held off) | the need slot (`VMOSTORE`); `killed_now` reads `threads[me].pid`, `procs[pid].killed` | per held-off call, and once per round |

#### Faults

| Id | Site | Takes | Reached by | Reads / writes | Freq |
|---|---|---|---|---|---|
| M30 | `kernel/src/arch/riscv64/trap.rs:trap_handler_inner` (the last `else`: `bkl::lock()` ... `bkl::unlock()`) | 1 per trap, the lock itself | fault whenever `page_fault_quiet` did not return true (see 1.2), and every other trap from user mode the earlier arms did not take (LA6) | holds `OBJ0` for the **whole of the handling**: `fp::trap_entry`, `user_trap` -> `user_page_fault` (`resolve_user_fault_once` (no `OBJ0` state: process by `own_pid()`, space by `proc_space`), `bkl::released` around a reclaim pass and around `swap_make_room`, `fence::wait`, `pager_wait`, `cow_sync`, `raise_fault`, `fault_or_exit` -> `exit_process`), `activate_current`, `flush_wakes`, `heap::service`. Wakes made inside are made as the lock is let go | per fault that reaches it |
| M31 | `kernel/src/user/trap.rs:page_fault_quiet` | 1, `bkl::in_trap(cow_sync)` | fault: the quiet path **resolved** the page, and a copy it logged (or a dirty notice) is owed | the thread's own owed record, `NOTICE_PENDING`; `cow_sync` (drain, `iommu::drain`, `send_notices` M39, `copy_sync` M14, M40 to M42) | per fault that logged a copy (**a first write to a page of a VMO that has children: per page**) or sees `NOTICE_PENDING` |
| M32 | `kernel/src/user/trap.rs:raise_fault` | 1, `any_state` (inside M30's hold) | fault that no handler resolves: `fault_or_exit`, a PAGER fault | exception delivery (`ksys::exception::deliver`, `stop_thread`): LA6's; listed because it is the exit of the full fault path | per unresolved fault |

#### Passes (reclaim, swap-out, make-room)

| Id | Site | Takes | Reached by | Reads / writes | Freq |
|---|---|---|---|---|---|
| M33 | `kernel/src/user/calls.rs:reclaim_section` | 1 form, `locked_state(reclaim_in)` | `reclaim_pass` (`reclaim_step`) and `swap_pass` (`swap_step`, `swap_out_page`): *idle* (`thread.rs:idle_main`, while the pressure level is Low or worse), *call* (`retry_after_reclaim` after NO_MEMORY from `vmo_create`, `vmo_commit`, `vmo_create_child`, `vmo_set_size`, and `vmo_read` / `vmo_write` with swap on), *fault* (`resolve_user_fault` after NO_MEMORY), `pager_wait` for a swap area | the memory session only for `reclaim_pick`, `reclaim_age_next`, `reclaim_settle`, `swap_pick`, `swap_settle`, `swap_out_begin`, `swap_unmap_next`, `reclaim_begin`, `reclaim_end`; `swap_pick`'s closure reads the ledger (`is_nonpaged`, `swap_any_covers`) | per step: pick 1, age-next 1 per owner step, settle 1 |
| M34 | `kernel/src/user/calls.rs:reclaim_drop` | 1 per hold, `locked_state(HeldSections)` | as M33 | within **one hold of up to `DROP_HOLD_VISITS` = 16 owner visits**: begin, take, next-owner, **the owners' visits (`AsLocks::one(s, owner)`: each takes the owner's `AS`, clears translations and shoots the harts down)**, finish, end; reads `procs.get(owner)` (presence) | per run of up to one batch (64 pages) per hold |
| M35 | `kernel/src/user/calls.rs:swap_step` | 1, `locked_state(swap_flush_all)` | as M33 | **writes** the request channel (F11), `swap` (`mark_sent`, `in_begin`), `pagers` (`sent`, `supply`, `fail`) | per step that staged a write |
| M36 | `kernel/src/user/calls.rs:swap_out_page` | 1, `locked_state(swap_out_stage)` | as M33 | **writes** `swap` (the area chosen from `swap.area_ids()` by the ledger's cover and room tests; `out_stage`) | per page staged |
| M37 | `kernel/src/user/calls.rs:point` (`Between::point`, the `Switch` arm) | 1, `irq::without(\|\| {})` | the page-fault pass's switch point (`resolve_user_fault`), `reclaim_pass`, `swap_pass`, `copy_sync_point` | **no state**: an empty section whose end is the preemption point | per step of a fault's pass |
| M38 | `kernel/src/user/calls.rs:swap_make_room` | 3 (`irq::without(killed_now)`, `any_state` x2) | call (`retry_after_reclaim`), fault (`resolve_user_fault`) | `procs[pid].job`, the job's NONPAGED flag (`JOBS`), `swap.area_ids`, `alive`; `killed_now` | per refusal (rare) |

#### Copy-on-write sync and notices

| Id | Site | Takes | Reached by | Reads / writes | Freq |
|---|---|---|---|---|---|
| M39 | `kernel/src/user/calls.rs:send_notices` | 1, `any_state` | `cow_sync` while `NOTICE_PENDING` (a store to a clean page of a pager's VMO) | **writes** the pager's request channel (F11); reads `pagers` (`pager_end`) | per dirty notice owed |
| M40 | `kernel/src/user/calls.rs:copy_sync_point` | 1, `irq::without(\|\| {})` after `bkl::released` (when this hart holds `OBJ0`); `irq::window` otherwise | between two sections of the copy sync | no state | per section of the sync under a held lock |
| M41 | `kernel/src/user/calls.rs:look_abandon` | 1, `any_state` | `fence_restart` for a killed thread (a bounded look it kept in the family goes) | the family only | rare |
| M42 | (M14 `copy_section` again) the copy sync's own-space part and the visits | no take of their own | `copy_sync` runs `visit_section` (owner's `AS` + family, **no `OBJ0` of its own**) and the own-space flush; **when it runs inside `page_fault_quiet`'s `in_trap` or the full fault's hold, they run with `OBJ0` held** | | |

#### Room waits

| Id | Site | Takes | Reached by | Reads / writes | Freq |
|---|---|---|---|---|---|
| M43 | `kernel/src/user/trap.rs:room_restart` | 2 (`locked_state`; `irq::without(killed_now)`) | the tail of a creating call refused with QUOTA or NO_MEMORY (`is_creating`: `channel_create`, `event_create`, `socket_create`, `port_create`, `interrupt_create`, `timer_create`; **none of the memory calls**: the ticket's "room waits" are the registry's) | **writes** `room_waits[tid]` (F6: clears `wait`, or removes the record) | per refused creating call |

#### Destruction and administration

| Id | Site | Takes | Reached by | Reads / writes | Freq |
|---|---|---|---|---|---|
| M44 | `kernel/src/user/wake.rs:notify_held` | 1, `any_state` | `notify` after a call that left `CLEANUP_HINT` set, under `bkl::ensure` | **writes** `pagers` and `swap` (`reap_closed_channels`: the registry's log of destroyed request-channel peers `CLOSE_PAGER`, then `pager_gone` for each: `pagers.destroy`, `swap_died`, F1 to F5); then `wake_pager_waiters` | per call whose hint is set |
| M45 | `kernel/src/user/wake.rs:bury` (the `KObj::Pager` arm) | 1, `any_state` | `cleanup_dead_held` (every call that destroyed objects) | **writes** `pagers.destroy`, `swap` (dead area's I/O undone), `ktable.close(p.end)` | per pager destroyed |
| (reach of `bury`) | `bury`'s `KObj::Vmo(id)` arm: `vmofam::release_vmo` | no take of its own: runs under `cleanup_dead`'s hold (`bkl::ensure`) | the last handle to a VMO closed (`handle_close`, `channel_read`'s moved handles, a process teardown's table) | the VMO's last reference drops: the family, the ledger, the frames | per VMO object destroyed |
| M46 | `kernel/src/ledger.rs:read` | 1, `any_state(read_books)` | `debug_stat` 230 (the frame ledger's audit), boot, the debug build's audit asked for by every sixteenth teardown (idle loop) | reads `procs` (`read_processes`: every live process's page-table frames), under `JOBS`, `KPT`, `FRAME`, `HEAP` | admin / background |
| M47 | `kernel/src/user/mod.rs:pager_leftovers` | 1, `locked_state` | tests | reads `objs.live_ids()`, `pagers.waits()`, `pagers.count()` | test |
| M48 | `kernel/src/user/mod.rs:job_ledger` | 1, `any_state` | tests | `ipc::settle(objs)`; `vmofam::each_family` | test |

(The ids are not reused: M42 is a note on a reach, not a function with a take. The **47 functions** are the rows with a take of their own: M01 to M41 and M43 to M48.)

#### Table X: cross-listed sites (owned by LA3 or boot; a memory call passes through them)

| Id | Site | What passes through | Memory content |
|---|---|---|---|
| X1 | `kernel/src/user/calls.rs:large_section_asking` (1 take) | call `vmo_create` with `LARGE` (the hot call's fall-back: LA3's by the table of LA0) | one section per 2 MiB block: `caller_pid`, `HT` of the caller, memory session (`vmo_create_large_begin`, `_step`, `_finish`), `collector::refused_in_section` |
| X2 | `kernel/src/user/trap.rs:dispatch` (1 `with_state`) and `object_call` (6: `irq::without(dispatch)`, the `HANDLE_CLOSE` settlement, `release_step` x3 ...) | call `pager_create_vmo`, `job_set_nonpaged` (routed `wide_sections` -> `ksys_section` and `narrow_sections` -> `ledger_section`); also the retry of any call after `retry_after_reclaim` and `fence_restart` | `pager_create_vmo`: `HT` of the caller, caller's `AS` at reach, family (`create_pager_in`), `JOBS`, `OBJ` (the VMO object); `job_set_nonpaged`: `HT`, `JOBS` only. `dispatch` also clears and takes the registry's shortage note (`clear_short`, `take_short`: P11) and `room_decide` writes F6 |
| X3 | `kernel/src/user/wake.rs:notify_with`, `cleanup_dead`, `cleanup_dead_held` (7 takes) | every call that destroyed an object, including a VMO (`bury`) | reads and writes `objs` (the dead list), `deferred_teardowns`; the VMO arm drops the last reference of a VMO |
| X4 | `kernel/src/user/waits.rs:call_reply` (the `take_need` take) | `channel_call` that met a pager page | `irq::without(vmofam::take_need)`: the store's need slot |
| X5 | `kernel/src/user/kobjects.rs:write_with_vmo`, `ktable_readonly_vmo`; `kernel/src/user/trap.rs:retain_dtb` (3) | boot: kernel-made VMO objects (`vmo_with_bytes`, the device tree copy) | the family and the ledger at boot; `dtb_vmo` is LA4's |

### 1.2 How a fault gets to the full path

`page_fault_quiet` is tried only if the trap is a user instruction, load or store page fault (cause 12, 13, 15), `fp::light_save` succeeded and
`user_return_is_quiet()` holds. Inside it, the fault is resolved under the process's `AS` and a memory session of kind `fault` (`handle_fault_mapped_in`).
It returns **false** (and `trap_handler_inner` falls through to M30, `bkl::lock()` and the whole of `user_trap`), by these ways, from the code:

1. the trap is not a decodable user page fault, or `fault.address >= TOP`, or the hart has no `cur_as` (a thread that never returned to user mode);
2. `handle_fault_mapped_in` returns any `FaultError`: `NoRegion`, `Denied`, `VmoGone`, `Uncommitted`, `MapFailed` (-> `fault_or_exit` -> the exception chain, LA6),
   `NoMemory` and `Quota` (-> `resolve_user_fault`: one reclaim pass and one retry, then `swap_make_room` and retries, each with `OBJ0` let go and taken again),
   `NeedPager(need)` (-> `pager_wait`), `Fenced` (-> `fence::wait`);
3. before the quiet attempt: `fp::light_save` failed (dirty FP or vector state, LA6) or the process's attention word moved (`user_return_is_quiet` false: a kill, a
   stop, a suspend, an interrupt recorded, LA6).

It returns **true after taking `OBJ0`** (M31) when the fault succeeded but left a copy logged for this thread or `NOTICE_PENDING` is up: `bkl::in_trap(cow_sync)`.
The two that matter for per-page cost are `NeedPager` (every page miss of a pager-backed VMO) and the first write to a page of a VMO that has children
(a logged copy). A plain demand-zero or read-only fault takes no `OBJ0` (the steady state).

`resolve_user_fault_once` in the full path **repeats the quiet path's work** (own space by `own_pid()` and `proc_space`, `AS`, a fault session), now with
`OBJ0` held for nothing it needs: it touches no `UserState` field.

## 2. The state

The per-process page tables, the VMO families and the memory locks are under their own locks and are not listed as fields; they appear in section 4. What
follows is every field of `UserState`, `Kobjs` and the process and thread records that a row of table M touches. For each: type; owner; readers and
writers (`file:function`, path); frequency class; whether mostly read.

Frequency classes: **call** (per system call), **event** (per fault, wake, notice, I/O), **page** (per page of a VMO), **lifecycle** (creation and
destruction of the owner), **admin**, **background** (idle loop, collector), **boot**.

| Id | Field | Type | Owner | Readers | Writers | Frequency | Mostly read |
|---|---|---|---|---|---|---|---|
| F1 | `UserState::pagers.pagers` | `FMap<u64, ObjId>`: pager id -> its object | the pager object (one entry per pager) | `pager_end` (`pager_flush`, `pager_wait_begin`, `send_notices`, `swap_flush`), `pagers.exists` (`swap_attach`), `closed_pagers_*`, `pager_leftovers`: per request send, per notice | `pager_make` (M15, `create`), `pager_gone` (M44, M45, `pager_wait_begin`, `pager_flush`, `swap_begin_read`: `destroy`) | event for readers, lifecycle for writers | yes |
| F2 | `UserState::pagers.waits` | `ChunkVec<(Tid, Wait{pager, vmo, page, result})>`, one entry per waiting thread, in no order | the waiting thread (one entry each); looked up by (pager, vmo, page range) by the suppliers | `pager_wait` (`waiting`, `pager_wait_done` in the sleep's predicate), `pending_requests`, `has_unsent` | `pager_wait_begin` (`wait`), `pager_supply_finish` (`supply`), `pager_fail`, `pager_shrunk`, `answer` (`swap_done`), `pager_gone` (`destroy`), `pager_wait_end` (`cancel`) | event (per page miss, per supply, per I/O) | no: written on every wait, read at every wake |
| F3 | `UserState::pagers.unsent` | `ChunkVec<Request{pager, vmo, page}>`: requests not yet written to their channel, oldest first, at most one per page waited for ("requested" is derived: a wait without a result names the page) | the pager | `pager_flush`, `has_unsent` (a waiter polls it every 10 ms when it is set), `swap_begin_read` | `pager_wait_begin` (push through `wait`), `pager_flush` (`sent`), `supply`, `fail`, `destroy`, `cancel` | event | no |
| F4 | `UserState::pagers.woken` | `ChunkVec<Tid>`: the threads whose wait just ended, until the caller wakes them | the section that ended the waits (a transient list handed to the caller's waker) | `wake_pager_waiters` (`take_woken`), `wake.rs:cleanup_due` (`has_woken`, read at **the end of every outermost section** to store `CLEANUP_HINT`), `notify_held` | `supply`, `fail`, `destroy`, `cancel` | event; the `has_woken` read is **per section** | no |
| F5 | `UserState::swap` | `kcore::swap::Swap`: `areas: Vec<Area{pager, window_vmo, window: Vec<Pfn>, io: Vec<Option<Io{kind, vmo, page, slot, pfn, sent}>>, alive}>`, at most `AREAS_MAX` = 8 | the swap area (one pager registered by `swap_attach`) | `is_area` (`pager_wait_begin`, `pager_wait`, `pager_flush`, `swap_make_room`, `swap_done`), `alive`, `room_area`, `room_check`, `free_index`, `find_read`, `busy`, `unsent`, `has_unsent`, `writes_all`, `io` | `swap_attach` (`attach`), `swap_died` (`die`), `swap_out_stage` (`out_stage`), `answer` (`out_done`, `in_done`), `swap_begin_read` (`in_begin`), `swap_write_request` (`mark_sent`) | event (per swapped page) for I/O; the `is_area` reads are per pager wait | the area table, yes; the `io` slots, no |
| F6 | `UserState::room_waits` | `FMap<Tid, RoomWait{covered_by, unfinished_seen, passes, started, wait}>`; filled only by a refusal | the calling thread (only it writes its own record; `unregister_thread`, LA6, removes it) | `room_restart` | `room_decide` (in `dispatch`), `room_restart`, `unregister_thread` | event (per refused creating call) | no |
| F7 | `UserState::walkers` | `fence::Walkers = FMap<u64, WalkRec{walker: Tid, head: Option<Tid>}>`: by the fenced VMO's id; the head of an intrusive list of sleepers through their thread records | the fenced VMO (a record is made in the section that puts the fence up and removed after its end's wake pass; a second walk of the same VMO takes the record over with its list) | `fence_enter` (`enter`), `fence_wake` | `fence::reserve` (room), `fence::register` (`snapshot_call_in`, `map_final_in`, `pager_supply_first`, `pager_writeback_begin_call`), `fence_enter`, `fence_leave`, `fence_wake`, `unregister` | event (per fence put up, per fenced access) | no |
| F8 | `UThread::{fence, fence_woken, fence_prev, fence_next, fence_lent}` (in `UserState::threads`) | `Option<u64>`, `bool`, `Option<Tid>` x2, `bool` | the sleeping thread; **written by the walker too** (the wake pass sets `fence_woken` and relinks the neighbours) | `ksys::fence::is_fenced` (in the sleep's predicate, per check), `fence_leave` | `fence_enter`, `fence_leave`, `fence_wake` | event | no |
| F9 | `UserState::procs[pid]` (a `Process`): `aspace`, `handles`, `job`, `exit_code`, `killed` (and `vmos`) | `Arc<AsCell>`, `FBox<HtCell>`, `JobId`, `Option<i32>` x2, `Vec<u64>` | the process | `aspace`: M01, `AsLocks::of_call`, `process_sync_icache`; `handles`: every resolve (M01, M02, M03, M05 to M12, M15 to M22); `job`: payer and region limits (`ready_target`, `map_commit_target`, `resource_swap`, `child_source`), **the stranger look's callback** (`stranger_verdict`, once per mapping process of the window, inside a family's lock); `exit_code` and `killed`: `ready_target`, `process_unmap_step`, `process_protect_step`, `process_sync_icache`, `killed_in` (the pager and fence waits); `vmos`: loader and teardown only | `aspace`, `handles`, `job`: set at `process_create`, never written after (`job` is also in the process's `ProcHead`, readable under an epoch); `exit_code`, `killed`: LA6 (kill, exit) | call (`aspace`, `handles`), event (`job` in the look), per step (`exit_code`, `killed`) | yes: all are written once at a lifecycle event |
| F10 | `UserState::objs` (`Kobjs`): the memory kinds | `KObj::Vmo(u64)` (a VMO's id, immutable), `KObj::Pager(PagerObj{id, end: Handle})`, `KObj::Swap`; creation: `vmo_object_make`, `vmo_object_create_with`, `pager_object_create_in`, `swap_object_create_in`, `object_publish`; the registry's own fields (`short`, the closed-peer log `CLOSE_PAGER` with its overflow flag, `closed_take`, `release_step`, `owed`, `has_dead`, `drain_dead`) | the object's slot (`OBJ`, per object, OSP4); the registry's fields: LA3 | every handle resolve of M01 to M22; `closed_pending`, `closed_take`, `closed_overflow_take` (M44) | creates in M03, M15, X2; destroys in `bury`; `clear_short` / `take_short` / `room_step` in `dispatch` (X2) | call (resolve and create) | yes, for the kinds; the registry's fields are LA3's |
| F11 | `UserState::ktable` | `HandleTable`: the kernel's own handles; here the **kernel end of each pager's request channel** (`PagerObj::end` names a handle in it) | the kernel | `pager_end` (-> `ipc::pager_end`), `channel_peer_closed`, `channel_write_in` (per request, per notice, per swap request) | `pager_make`, `pager_user_end` (`remove_for_transfer`), `pager_destroyed` (`close`) | event (per request sent); lifecycle for the writes | yes |
| F12 | `UserState::next_pager` | `u64` | the pager id allocator | `pager_make` | `pager_make` | lifecycle | no |

**Checked and not touched by any row of table M** (grep over `ksys` and `kernel/src/user`): `as_pool`, `asids`, `next_call`, `next_token`, `next_exc`,
`first_handle_gen`, `root_scan_next`, `root_cursor`, `sweep_grace`, `backstops` (`process_create` and thread creation only), `irq_owners`, `dtb_vmo` (LA4),
`off_path_slices`, `clocks` (`object_get_info`'s CPU times, LA3), `starts`, `kernel_cleaning`, `deferred_teardowns`, `deferred_runners`, `n_suspended`,
`n_interrupts`, `n_pending_regs`, `line`, `pass`, `fail`.

**State outside `UserState` whose correctness leans on `OBJ0` (found while reading; not fields of the area, but the fix plan must see them):**

- **G1** the VMO store and the families (`vmofam.rs`: `STORE`, `FamCell`, the pin counts, the queues of families owed a drain, a notice, a reclaim, a swap pass,
  the per-thread pager-need slots): under `VMOSTORE` and `VMO` already. `Session::open_cell` reads `DMA_TOTAL` and sets the family's DMA share on the comment
  "only calls, which the object lock serializes, make DMA pages, so the others cannot grow meanwhile" (P12).
- **G2** `kcore::aspace::{DRAIN_PENDING, NOTICE_PENDING, PAGER_NEED_PENDING, WALKS_ENDED}`, `kcore::reclaim::RECLAIM_PENDING`, `kcore::swap::{SWAP_PENDING, on(), staging()}`:
  atomics written with a family's lock, read with none.
- **G3** `percpu::owed` (`kcore::cowsync::Owed`): the running thread's own record of the copies it logged and the drains it owes (no lock: the thread's own).
- **G4** `wake.rs:CLEANUP_HINT`: one atomic bool, stored at the end of every outermost `OBJ0` section from `cleanup_due(s)` (reads F4, `objs`, `deferred_teardowns`), read by every call's `notify`.
- **G5** the process table's index (`PROCS_SHARED`, `klock::ptab`) next to `UserState::procs` (P13).

## 3. The two-step pairs

Each pair: the two (or more) sections; the state; what goes wrong if another hart changes it between them (**as the code stands without `OBJ0`**: with `OBJ0`
the hold prevents it, or the code already guards it, and the entry says which); the candidate fixes: **(a)** both steps in one hold of the owner's lock,
**(b)** a generation or state word checked again at the second step, **(c)** the second step tolerates the change. Fields that one invariant ties are named together.

**P1. A VMO handle resolved, then the copy or the commit (M01 or M02, then `vmo_rw_locked` or `vmo_commit_locked`).** State: the handle's entry (`procs[me].handles`:
object, rights) and `procs[me].aspace`, resolved under `OBJ0` into a VMO id and an `Arc` of the cell; the copy then runs under `AS` and the family with no `OBJ0`. Today's code already
has this pair (T215) and survives it: another thread of the process closing the last handle (the object dies, `bury` releases the VMO), replacing the handle with fewer rights, or the VMO being decommitted
makes the call act on a VMO the handle no longer names. A VMO id is never valid again once the VMO is gone (`pages(id)` -> `None` -> BAD_HANDLE), the cell is kept by the `Arc`, and the rights were
checked at the resolve, so the call linearises at the resolve. Candidates: (c) as it is (and it stays when the resolve itself leaves `OBJ0`: handle lookups are lock-free, OD276). Nothing to add.
**Open** (O8): whether the contract wants a `vmo_write` after the last handle's close to be refused or to succeed; the code makes it succeed if the VMO is still held by a region.

**P2. The mapping's plan, its table slices, its final section (M06, M07, M08).** State: the handles' resolution (caller's table: the target process and the VMO), `procs[target]` membership
and `job`, the target space's `prune_gen`, the region (for `process_clone_region`), the large-page geometry of the VMO. `tables_prepare` resolves and plans; `tables_step` builds
slices from the target in the plan (`plan.tpid`), not looked up again; `tables_current` re-resolves the handles and compares the process, the `prune_gen` and (for a clone) the region and geometry,
and the call starts again on a mismatch (at most `MAP_ATTEMPTS` = 8, then RETRY). The pair is **already guarded by a generation (b)**; the guard reads `procs` and `objs` (the handle) under `OBJ0`.
What goes wrong without `OBJ0`: nothing in the guard, provided the handle resolve and `procs.contains_key` can be done without `OBJ0` (F9, F10); a target that ends between the final section's check and its use is the
teardown's by the `AS` share (PT2). Candidates: (b) as it is; (a) not available (the sections hold different spaces).

**P3. Unmap and protect: the begin, the steps, the end (M09, M10).** State: the target's regions (marked dying or protected: in the space, under `AS`), `procs[tpid].exit_code` and `killed`, the caller's presence.
Each step re-reads `exit_code` and `killed` of the target and refuses a target that is ending (BAD_STATE, "a target that is gone or ending leaves its dying regions to its teardown"); the end runs on every
path (also after a refusal); the caller's own presence is read at each step (`caller_pid(s)?`: a caller that is being killed stops the steps, the end still runs). Without `OBJ0` the check
`killed` (a field of the process record, F9) and the use of the space (under the `AS` share) are two steps: a teardown that begins after the check cannot take the space while the share is held (PT2), so the step is safe;
the teardown then finds the dying regions (its own job). Candidates: (c) as it is; the check itself needs a readable `killed` (H9).

**P4. The range calls: begin, A, B, C, end (M12, M13).** State: the VMO's busy mark, its batch cursor and the walk (all in the family, under its lock); `RangeBatch` on the caller's stack; the caller's presence
(`must` is true for begin and A and next-owner, false for C). The pair is not a pair of `OBJ0` state: **every section after the begin reads no `UserState` field** (section 1, M12). Candidate (a)/(c): run the
begin under `OBJ0` (or its replacement, for the handle and the stranger look: P5), and every later section under the family's lock alone, as `visit_section` already does for the visits. What the sections keep that is
not in the family: nothing.

**P5. The stranger look (a callback into `procs` from inside a family's lock).** `stranger_verdict` runs `Vmos::strangers_check` with a closure `|o| procs.get(&o).map(|p| p.job)`: for each process that maps the window,
the process table is read **while the family's lock is held**, under `OBJ0`; the look is bounded (`RETRY` when its budget ends) and **its cursor is kept in the family across calls** (the call is made again and goes on from it). Callers:
`vmo_range_begin` (M12), `supply_sides` (M16), `child_source` for a SNAPSHOT (M03). Two things: (1) the table read is a read of F9 `job` under a lock that comes after `OBJ0`; if the table gets its own lock or an
epoch read, the callback must not take a lock that comes before the family's. (2) The cursor survives a process leaving the table meanwhile; `procs.get(&o)` then gives `None`
and the process is skipped (it maps nothing now: PT2). Candidates: (b) read `job` from the process's header (`ProcHead::job` is immutable and readable under an epoch with no lock: `proc_head(pid, &pin)`); a process not found is skipped.

**P6. The request is queued, written, marked sent (M27, M35, M22: `pager_wait_begin` -> `pager_flush`, `swap_flush`, `swap_write_request`).** State: F3 `unsent` (the oldest request), the request channel's state (F11, the channel's own `OBJ`),
and the wait's `result` in F2. `pager_flush` reads `unsent(pager)`, writes the message (`channel_write_in`), then marks `sent(pager)`: three steps in one hold. The invariant is "the request goes to the pager **once per page**
however many threads wait" (`Pagers` module comment) and a swap request is written once per slot. Two harts flushing the same pager (a waiter's 10 ms retry, a supplier's `swap_done` flush, a second fault) would both read the same
`unsent`, both write, both mark: two messages, and the second `sent` pops a different request (the oldest is removed by position), so a request is lost. Candidates: (a) one hold of the pager's lock around the three steps (the channel
write takes the channel's `OBJ`: that is *after* a pager lock in any order that puts the pager's lock before `OBJ`, a new edge); (b) claim the request first (a state word on the request: unsent -> sending, written, -> sent; a
failed write puts it back); (c) not available.

**P7. A page's presence and a waiter's registration against a supply: the lost wake-up (M27 `pager_wait`/`pager_wait_begin` against M16 `pager_supply_finish`, M20, M22, M13).** State, tied together: the page's presence in the VMO's family
(`still_needed`, `swap_still_needed`: under the family's lock), F2 `waits` (the registration) and F4 `woken`, F1 (the pager exists), F5 (the swap area's I/O for a swap page), and, for a swap room wait, `room_check` (F5
`writes_all`). Today `pager_wait_begin` checks "the page came in since the call found it missing" and registers the wait in **one hold of `OBJ0`**; `pager_supply_finish` moves the frames and ends the waits in **one hold of `OBJ0`**. Without
`OBJ0`: a waiter checks (page absent), a supplier moves the page (family) and scans `waits` (none yet), the waiter registers and sleeps: nothing wakes it (until a later supply of that page, a 10 ms poll only if `unsent`
is set, or its kill). The same shape with `swap_done` (`in_done`/`out_done` then `pagers.supply`) and the room wait (`wake_room`). The sleep itself relies on the lock too: `wait_deadline_private` runs `ready()` "with interrupts
off with the big lock held, so checking and sleeping are one step against any waker" (the futex wait, which has no `OBJ0`, prepares first and then looks: `wait_deadline_futex`). Candidates: (a) the registry of waits in the
page's family (or under one lock that the supplier also takes around "frames moved and waiters collected"); (b) register first, then check the page again and cancel the wait if it is there (and the supplier moves the
frame first and scans after), with the sleep in the prepare-then-look form; (c) not available. The lost wake-up is the same for F3: a request must be queued once and a waiter registered before the supplier scans.

**P8. A fenced access joins a walk's sleepers, the walk ends and wakes them (M24 `enter`, M23 `wait`, M25 `ended`; the fence is up in the family, the record in F7, the count in `WALKS_ENDED`).** State, tied together: F7 `walkers[vmo]`,
F8 on each sleeper (`fence`, `fence_woken`, the list links), `WALKS_ENDED`, the family's mark (`protect_begin`, `supply_hold`, `snapshot_fence`: down at the walk's last section, which bumps `WALKS_ENDED` under the family's lock), the donation graph.
`enter` checks `ended()` (the counter moved), checks `killed`, and joins the list, in one hold; `ended` takes the sleepers off in batches in later holds and then `unregister`s. Without `OBJ0`: the check (not ended), the bump (the walk ends),
the wake pass (finds no sleeper), the join: a sleeper on a record nobody will wake (it leaves only on a kill). A record taken over by a second walk with its list is the existing guard against the earlier end's wake pass missing the sleepers
(`ksys::fence::register`): it, too, is a state under `OBJ0`. Also P8 includes the **lend**: `fence_enter` calls the donation graph (`PI`) to lend to `walker`; the lend must be revoked by whichever end comes first (`fence_lent`).
Candidates: (a) the record and the list under the family's lock (the same lock that bumps `WALKS_ENDED` and holds the mark), so that "check the mark, join" and "mark down, collect" are ordered; (b) join, then check `WALKS_ENDED` again and leave if it moved (the walk's end bumps before it collects).

**P9. A reclaim or swap step: pick, age, settle, drop; swap_out begin, unmap, stage (M33 to M36).** State: in the family (the pick, the pins, the accessed flags, the page "in transit" with its frame pinned), `swap` (the area chosen at
stage: `area_ids().find(cover && free_index && has_room)`), the ledger (cover, room). Each part is a section "with nothing held between them (K5)". Without `OBJ0` the family state is already under its lock; the **area** chosen at the
stage reads F5 and the ledger and writes F5 (`out_stage`) in one hold, and an area that died meanwhile (`swap_died`) or a slot taken makes the stage fail (`Stage::GivenUp` / `Full`), which the caller tolerates (c) (the page stays in
transit until abandoned: `out_abandon`). **M34 is different**: the drop's single hold exists so that "no switch point parks the thread with the VMO busy and its frames detached" (`reclaim_drop`'s comment): `OBJ0`'s hold is what
is non-preemptible there (interrupts are off, the lock is held, `DROP_HOLD_VISITS` visits and their shootdowns). **Open** (O2): what takes its place.

**P10. The quiet fault, then the full path's repetition (M31/M30).** The quiet attempt changes nothing when it fails ("nothing was changed that the full path would not do again": the code), then the full path runs the same
`resolve_user_fault_once` under `OBJ0`. Between them another hart may map or unmap: the full path finds the new answer (c). Not a pair that needs the lock; it is the reason the full path holds `OBJ0` that is worth a record: nothing in
`resolve_user_fault_once` reads F1 to F12 (see 1.2).

**P11. The registry's shortage note and a creating call's room decision (X2 `dispatch`, M43 `room_restart`).** State: `Registry::short` (**one** `AtomicBool` for the machine), `room_waits[tid]` (F6), the registry's pass counts and events
(`room_step`). `dispatch` clears the note before a creating call, the call may set it (a refusal for want of room), `room_decide` takes it and decides in the same hold; `room_restart` acts in a later hold. The first part relies on `OBJ0` held
across the whole call: with two harts making creating calls, one's `clear_short` erases the other's note, and one's `take_short` takes the other's refusal (a call is made to wait for a pass it did not need, or not to wait for one it did).
The second part is safe: F6 is the thread's own. Candidates: (a) not available (the call is not one hold of one lock); (b) the note carried in the refusal itself (the `Status` and a field of the call's result), or a per-hart / per-thread
note written by the refusing section; (c) as the second part. The registry's fields are LA3's; the note's two readers are in `trap.rs`.

**P12. The DMA share (G1).** `Session::open_cell` sets the family's DMA share from `DMA_TOTAL - the family's own` "and only calls, which the object lock serializes, make DMA pages, so the others cannot grow meanwhile". It is a
read of an atomic and a use in the same section; the claim that the others cannot grow is `OBJ0`'s. Not a site of this area: the calls that make DMA pages (`vmo_create_dma_in`, `iodomain_*`) are LA4's. **Open** (O5): LA4 to take it in its pairs.

**P13. The process table and its index (G5, F9).** `AsLocks::of(pid)` finds the space by `proc_space(pid)` (an epoch read of `PROCS_SHARED`), and the code that then reads `procs.get(&pid)` (`exit_code`, `killed`, `job`) reads the table.
`aslocks.rs` says "a caller that holds the big lock finds what the table holds (the index and the records change together under it)". Without `OBJ0` they can disagree for the instant between the index's change and the table's. Also
`htlocks.rs:hold` takes `p.handles.hold()` on a `SAFETY` comment: "a record leaves the process table only in the teardown and in `undo_publish`, both under the object lock, which the call that takes these holds keeps". Both are LA6's state (the
process table) but every memory call that takes `HT` (`TableLocks::of_call*`: M03, X1, X2, M15, `commit_deferred`) leans on it. Candidates: (b) take the table's cell through the epoch header as the space is taken (`proc_head(pid)` then a share
of the cell, PT2's pattern); the table is then walked with no `procs` lookup. Owner: LA6's inventory.

**P14. The map-info record (M11).** begin records the region's VMO, page range and `at`; the count slices go on by the family; a mapping unmapped between slices ends the count with what it has (the code says "the answer is a statistic"). (c).

**P15. A pager's death and its pager id (M44, M45, F1, F11).** `bury` of a pager object (one hold takes it off the dead list; a later hold runs `pager_destroyed`: `pagers.destroy`, `swap_died`, `ktable.close(end)`). Meanwhile
`pagers.pagers[id]` still names the dead object; a flush or a wait in that window reads `pager_end` of the dead object. `ObjId` carries a generation, so the dead object does not resolve to a reused slot (`ipc::pager_end` returns `None`).
(c) as it is; the wait registered in that window is failed by `destroy`. Fields together: F1, F2, F3, F5, F11.

**P16. `cleanup_due` and `CLEANUP_HINT` (G4, F4).** The hint is computed from `pagers.has_woken()` (F4) and the registry's logs at every outermost section end, and tells each call's `notify` whether to take the lock. A step
that ended a wait **always** calls `wake_pager_waiters` itself afterwards (every caller in table M does), so the hint is the safety net for waits ended by a pager's death in another thread's `notify`. If F4 leaves `OBJ0`, the hint's
input leaves with it. (c) with an equivalent per-hart or per-pager flag; fields together: F4, `objs.closed_pending(CLOSE_PAGER)`, `CLEANUP_HINT`.

**P17. The swap pass's area at stage, the room wait, and `wake_room` (M36, M38, M22).** `swap_make_room` runs `swap_pass`, then reads `room_area` and registers a wait on that area for `ROOM_VMO`; `room_check` refuses the wait
(NO_MEMORY) when no write is in flight; `wake_room` (an answer to a write) ends the room waits of **every** area. The check, the registration and the answer are the same shape as P7. Fields together: F5 (`writes_all`, `alive`), F2, F4.

## 4. Other locks taken inside `OBJ0`

For each row of section 1: the locks the section takes inside `OBJ0`, from the code of the sessions and helpers it uses. Notation: **T** taken on every run of the section, **m** may be taken (a branch: a
charge, a frame, a channel write). The classes are those of `klock::Class`; a family's `VMO` is one instance at a time, `VMOSTORE` is taken by every `fam(id)` (lookup and pin) and by the end of a family section
(unpin, and `tell_store` when a drain, a notice, a reclaim or swap queue, a need or "empty" is to be told). The bundles:

- **Session** (`vmofam::Session::call/local/fault`): per family reached, `VMOSTORE` T (lookup, pin; unpin at the end) and `VMO` T; `JOBS` at the first charge or credit and held to the section's end (m); `FRAME` per frame operation, or
  held whole by `mem()`/`jobs_mm()` (m); `PALLOC` under `FRAME` when a frame is allocated or freed (m); `HEAP` for an index node (m). `Session::kernel_as` (with `KASPACE`) is not used by any row.
- **HT** (`TableLocks`): 0, 1 or 2 caller/target tables, ascending pid, before `AS`. **AS** (`AsLocks`): 0, 1 or 2 spaces, ascending pid, after `HT` and before the session.
- **OBJ**: an object's slot lock, on object create or destroy and on a channel write; a handle lookup takes none (OD276).
- **PI**, then **RQ** through its sink: the donation graph (`thread::pi_op`).

| Row | HT | AS | OBJ | VMOSTORE, VMO | JOBS | FRAME, PALLOC | HEAP | Other |
|---|---|---|---|---|---|---|---|---|
| M01, M02 | | | | | | | | none (the lookup is lock-free) |
| M03 | T (1; 2 for a clone) | m (`SpaceNeed::None` for the three memory calls) | T (new object slot(s)) | T | T (charge) | m | m | `walkers` reserve allocates (HEAP) |
| M04, M06 (plan), M05 (begin) | | T (target, or 2 for a clone) | | T (`fam_large_geo`, `region` reads) | T (`region_limit`) | | | |
| M06 (final) | | T (1 or 2) | | T | T | m | m | `fence::register` allocates nothing (room reserved) |
| M07, M08 | | T (target) | | | T (`jobs_mm()`) | T (held whole: table frames) | m | |
| M05 (steps), M09 (steps) | | T (target) | | T (one family per region cleared) | m (credit when a region record goes) | T (frames freed when the last reference goes) | | shootdown (an IPI wait, no lock class) |
| M09 (begin, end), M10 (begin) | | T (target) | | m | T (`reserve_regions`, `settle_regions`, `region_limit`) | m (table frames freed at the end) | | |
| M10 (steps) | | T (target) | | T | | m | | shootdown of the harts that ran the space |
| M11 | | T (target at begin, caller at finish) | | T (count: no `AS`) | | m (finish: the copy-out's page) | | |
| M12 (begin) | | | | T | T (`range_begin`) | | | the stranger look reads `procs` inside the family's lock |
| M12 (take, next-owner, finish, walk begin/next/end) | | | | T | m (finish credits) | T for take and finish (`pins`, frames freed) | | |
| M13 | | | | T | T | T (`range_end` may free) | | |
| M14, M41, M42 | | | | T | | | | |
| M15 | T (caller) | | T (a channel pair and a pager object: 3 slots) | | T (`payer_admit`, quota) | | m | `ktable` (the kernel table's own lock: **open** O4) |
| M16 | | | | T (pager window, source: two families, one at a time) | T (finish: the charge follows the frames) | T (frames moved) | | |
| M17 | | T (caller) | m (a faulting buffer page: family) | T | m | m | | a copy to user inside `OBJ0` |
| M18, M19, M20 | | | | T | | | | |
| M21 | | | | T (pin: `pin_window`, `hold_swap_window`) | T (`swap_attach`) | T (pin: `f.mm.db`) | T (the window's `Vec`) | |
| M22 | | | m (`pager_flush`: the request channel) | T | T (out_done credits the slot; the message's charge) | T (a frame freed or kept after a write) | | **open** (O6): whether a bound port makes `PORTQ` m |
| M23, M24, M25 | | | | | | | | **PI** T (`pi_op`), **RQ** T (the sink applies the change); `irq::off` brackets |
| M26 | | | | | | | | none (then `wake_ids`, outside) |
| M27 | | | m (`pager_flush`: the request channel; a read of a swap page) | T (`still_needed`) | m (the message's charge) | m (`in_begin`: a window page and a frame) | | **open** (O6) |
| M28, M29 | | | | T (`VMOSTORE` only: the need slot) | | | | |
| M30 (the full fault) | | T (own space, per resolve try) | m | T (per resolve try) | m (`Session::fault`: the first charge or credit) | m (a frame for the page, per hart cache or `PALLOC`) | m | plus everything of its callees (M26, M27, M23 to M25, M31, M32); `thread::reschedule` releases and takes `OBJ0` at each sleep |
| M31 | | T (own space, copy sync's first block, and each visit) | | T | m (`Session::local`) | m | | `cow_sync` runs the visits **with `OBJ0` held** (see M42): `copy_sync_point` releases it between two sections |
| M32 | | | T (`exception::deliver`: the channel) | | m (`lazy_jobs`) | | | LA6 |
| M33 | | | | T (`reclaimable()`/`swappable()`: `VMOSTORE`) | T (`swap_pick`'s closure; `reclaim_keep`) | m | | |
| M34 | | T (each visit: the owner) | | T | T | T (frames freed in finish) | | **shootdown inside the hold**, up to 16 visits |
| M35 | | | T (channel writes) | T (`in_begin`) | T | T (window page, frame) | | |
| M36 | | | | T | T (`swap_covers`, `swap_has_room`) | m (the frame's pin) | | |
| M37 | | | | | | | | none |
| M38 | | | | | T (`is_nonpaged`) | | | |
| M39 | | | T (the channel write) | T (`notices()`) | T (message charge) | | | |
| M40 | | | | | | | | none (the release and the take of `OBJ0` itself) |
| M43 | | | | | | | | `collector::help` (class `Collector`, then `OBJ0` again): LA3's |
| M44, M45 | | | T (`ktable.close`; the channel's peer test) | T (`pager_gone` -> `swap_died` -> `die`) | T (frames of a dead area credited) | m | | |
| `bury` (VMO arm) | | | | T (`release_vmo`: `lookup`, family, pin) | T (credit) | T (frames freed) | | |
| M46 | | | | T (`audit`) | T | T | T | `KPT` T |
| X2 (`pager_create_vmo`) | T (caller) | T (caller, at reach) | T (the VMO object) | T | T | | m | |
| X2 (`job_set_nonpaged`) | T (caller) | | | | T | | | |

The per-site "m" entries could not all be settled by reading: each is a branch of a helper (a charge may or may not be needed, a frame may or may not be taken from the hart's cache). The fix plan
(`ledger-scale`, `mem-locks`) should treat "m" as taken for the cost estimate. **Open** (O4, O6) are the two cells the code did not answer.

## 5. Candidate homes

All candidates obey SCHED-SMP-SPEC amendment 2026-12-06 (e): none is a single-instance lock on a path that steady-state work reaches (system calls, page faults, wakes, switches, timer and device interrupts), unless
one of the four exceptions applies (a per-hart cache's batched refill or drain, a background kernel thread's own state, a lock per hardware unit, administrative calls). For each field, one or two candidates; the paths that
take it, how often, and the pairs it closes (C) or leaves (L). **A candidate is not a choice.**

**F1 `pagers.pagers` (id -> object).**
- H1a: no table: a pager's id **is** its `ObjId` (the id the programs see is the handle's, the kernel's `PagerNeed.pager` and the VMO's pager key carry the object id; `pager_end` is the object's own `PagerObj.end`). Readers (per request, per notice) take the object's `OBJ`; no writer lock. C: P15 (the object's generation). L: the id's width and the user-visible id (a ~1<<20 bound is checked in `swap_attach`: **open** O7).
- H1b: an epoch-read table (the process table's pattern: epoch read, a writer lock). Readers lock-free (per request, per notice, per fault wait); the writer lock is taken at pager create and destroy (lifecycle: exception 4, admin; rare). C: P15. L: the lookup's cost per request.

**F2 `pagers.waits`, F3 `unsent`.** One home, since "requested" is derived from `waits`.
- H2a: **in the page's family**, under `VMO`: a list of waiters by (VMO, page range) next to the family's pager state (`pager_of`, `still_needed`), with the waiter's record in its own thread (an intrusive list like F8, no allocation at the wait). The fault path already takes the family; no new lock on the path. Paths: a pager page miss (per page: register), a supply, a fail, a shrink (per call: collect), `pager_gone` (every family of the pager: a walk). C: P7 (the check and the registration are one hold of the family), P6 if the `unsent` marker is in the family too. L: P17 (a swap room wait has no VMO: the area's own record); the supplier's family hold must not call the wake (the woken list is taken, the wake is made after).
- H2b: a **per-pager lock** (instance = pager; before `VMO`, after `OBJ`): the waits and unsent of that pager, taken per page miss and per supply. Whether this counts as "a fixed handful" under (e) when the system has one file server or one swap pager is **open** (O1). C: P6, P7 (a: both steps in one hold). L: P8 (different state); the lock sits on every pager page miss of that pager.
- H2c: **per-thread wait** (the wait record is the thread's: a state word and the pager/vmo/page it waits for, with the waiter list per (pager) as an epoch-read hash) and the sleep in the prepare-then-look form. C: P7 (b). L: P6 needs the claim word.

**F4 `pagers.woken`.**
- H4a: a **per-hart list** (the hart that ended the waits collects the threads, as `PerHart::irq_ans` collects a device interrupt's wakes; the wake is made when the section ends), with a per-hart "wakes owed" flag replacing `has_woken()` in `cleanup_due`. No shared lock; written per supply or fail, read once at the end. C: P16 (the hint reads the hart's flag). L: nothing else.
- H4b: with F2's home (a per-pager or per-family list). C: P7. L: P16 needs a hint source.

**F5 `swap` (areas, windows, I/O slots).**
- H5a: a **per-area lock** (instance = area = pager; at most `AREAS_MAX` = 8): `io`, `window`, `alive`; paths: staging (per page written), answers (per I/O), `in_begin` (per page read), `swap_flush`; readers `is_area` in `pager_wait_begin` and `pager_flush` made lock-free through an epoch-read area table (the area set changes at attach and death only: admin and lifecycle). One instance in the usual configuration (one swap area): swap I/O is per page of paging traffic, which is a page-fault-class path when a fault reads a page back: whether this counts as hot is **open** (O1).
- H5b: **no area lock on the I/O path**: the `io` slots claimed by compare-and-swap (`free_index`, `mark_sent`, `in_done`), `alive` an atomic, the area table epoch-read. C: P17 (a claim is atomic), P9. L: `window_pfn` pinning and `out_stage`'s cover test against the ledger (LGS owns the ledger).

**F6 `room_waits`.**
- H6: the **thread's own record** (the percpu `Owed` pattern: the running thread, no lock, and a thread's own `UThread`), because only the thread writes it; `unregister_thread` clears it. Paths: per refused creating call. C: the second half of P11. L: the registry's `short` note (below).
- H6b (for `Registry::short`): a per-hart or per-thread note written by the refusing section and read by the same thread's `room_decide`. C: P11. LA3's field.

**F7 `walkers`, F8 `UThread::fence*`.**
- H7a: **in the fenced VMO's family**, under `VMO`, next to the mark and the bump of `WALKS_ENDED` (the family's lock already orders them): the walker, the head of the sleepers; the sleepers' links stay in their thread records, written under the family's lock (`fence_woken` an atomic read by the sleeper's predicate). Paths: put up (per SNAPSHOT clone, supply, writeback: lifecycle-class calls), join (per fenced access), wake (per walk end). C: P8. L: the donation graph's `PI` taken under a family's lock: `PI` is after `VMO`? (**open** O9: the order of `PI` against `VMO`).
- H7b: record on the walker's own stack (`VmoWalk` already carries the VMO) with an epoch-read map by VMO id and a per-bucket lock: a handful of instances, which (e) does not allow on the fenced-access path (rare, but a page fault). L: P8.

**F9 `procs[pid]`'s `aspace`, `handles`, `job`, `exit_code`, `killed`.**
- H9a: the process's **header** (`ProcHead`: pid, job, aspace and handle-table cell pointers), read under an epoch with no lock (`proc_head`, `proc_space`); `job` is there already. Paths: every call (resolve), the stranger look (per mapping process). C: P5, P13. L: `exit_code`, `killed`.
- H9b: `exit_code`/`killed` as an **atomic state word of the process** (or read through the process's attention word, `AsCell::attention()`, which a kill moves after it marks the state: KSC2). Paths: M05, M09, M10, `process_sync_icache`, `killed_in` (pager and fence waits, per wake). C: P3 (the check without `OBJ0`). L: **open** (O3): whether the attention word's encoding says "ending" apart from "stopped" and "suspended".

**F10 `objs`: the memory kinds.** `KObj::Vmo(id)` and `KObj::Pager` are immutable per object and read through the handle lookup (lock-free, OD276); creation and destruction are the registry's (LA3's per-hart slot caches). Candidate: nothing memory-specific, except that **`pager_destroyed` is run by the closer** (H1a) instead of through the `CLOSE_PAGER` log, which closes P15/P16 for pagers and removes `closed_pending`/`closed_overflow` from `cleanup_due`.

**F11 `ktable`: the pager channels' kernel ends.** H11: the pager object holds the **channel's object id** directly (no handle in a kernel table): `pager_end` becomes a field read of the pager object; `pager_make` and `pager_destroyed` need no `ktable`. Paths: per request, per notice, per swap request. C: none; removes a use of the kernel table (its lock class is **open**, O4). L: the transfer of the user end into the caller's table (`remove_for_transfer`) is needed at create only.

**F12 `next_pager`.** An atomic `fetch_add`, or nothing (H1a). Paths: pager create (lifecycle).

**Sections with no field to move** (M12's take/next-owner/finish/walk begin/next/end; M13's `range_end`; M14; M33's closures; M41; M42): they read and write only the memory session. Candidate: **no `OBJ0`**, run as `visit_section` already runs the visits (interrupts off, the owner's `AS` and the family's lock). They take `OBJ0` only to build a `PCtx` and to read `caller_pid` (unused for `must == false`; used by `vmo_range_begin` alone). `M34` is the exception (P9, **open** O2).

**Copy-on-write sync's `OBJ0` in `page_fault_quiet` (M31).** The take exists to reach `copy_sync` on a path that may then wait; M14 and M40 to M42 need none of F1 to F12. Candidate: `cow_sync` with no `OBJ0` at all (its sections already run with none when called from a call's tail); on the quiet fault the point between sections would be `irq::window`-like or a switch point that takes no lock (`irq::off`, LA1), as `copy_sync_point` is for a held lock. C: P10. L: the preemption point's rules for a fault's path (KW1, X7: "a page fault's path takes no window").

## 6. Open questions

- **O1** SCHED-SMP-SPEC (e): is a lock per pager (or per swap area) acceptable when a system has exactly one file-server pager and one swap area, so that every pager page miss and every swap I/O takes the same instance? (H2b, H5a.) The amendment names pagers as "under their own objects' locks"; it does not say whether the miss is a "path that a program's steady-state work reaches".
- **O2** `calls.rs:reclaim_drop` holds `OBJ0` across up to 16 owner visits **so that the thread is not preempted with a VMO busy and its frames detached**. Without the lock the same non-preemption has to come from elsewhere (interrupts off for up to 16 visits and their shootdowns; a priority lent to the thread; a shorter hold with the VMO's busy mark surviving a preemption, as `vmo_range_call` does with its windows). Which?
- **O3** Can `exit_code` and `killed` of a process be read without `OBJ0` (the process attention word, or a new atomic in the header)? `AsCell::attention()`'s encoding was not read.
- **O4** The lock class of `UserState::ktable` (the kernel's own handle table). It holds the kernel end of every pager request channel; `pager_make`, `pager_destroyed`, `pager_end`, `channel_write_in` use it.
- **O5** `vmofam.rs:Session::open_cell` assumes `OBJ0` serialises the calls that make DMA pages (P12): LA4's calls. Does LA4's record cover it?
- **O6** Does `channel_write_in` to a pager's request channel take `PORTQ` (a bound port on the pager's end) or other locks inside the channel's `OBJ`, and `pager_flush` runs it under the holds M22, M27, M35, M39? Not read.
- **O7** `swap_attach` bounds the pager id (`pager == 0 || pager >= 1 << 20`): the swap slot numbers carry the area id in their high bits (`SWAP_AREA_SHIFT`). H1a would change the id the kernel keeps; the user-visible id is the handle.
- **O8** P1: is a `vmo_write` through a handle whose last copy was closed meanwhile, to a VMO a region still holds, to succeed (as the code does) or be refused?
- **O9** The order of `PI` (the donation graph) against `VMO`: the candidate H7a lends under a family's lock.
- **O10** `trap_handler_inner`'s last branch serves every user trap not taken earlier, so its `OBJ0` bracket is LA6's as well as this record's; this record describes only the page-fault arm. Does LA6's record cover the rest?
- **O11** `vmo_create` with `LARGE` (X1) is a fall-back owned by LA3 by the table of LA0 and is code in `calls.rs`'s memory group: confirm it is in LA3's record.

## 7. Findings outside the five sections

- The **full page-fault path takes `OBJ0` for its whole length and uses none of the state** (1.2): everything it reads is `own_pid()`, the process-table index and the memory locks; what it writes in `UserState` is the pager and fence waits (F2, F7, F8), `raise_fault`'s delivery (LA6) and nothing else.
- **`page_fault_quiet` takes `OBJ0` once per fault that logged a copy** (the first write to a page of a VMO that has children): that is per page for a SNAPSHOT's or a fork-like workload, a hot path under (e) even though the plain fault takes none.
- **Every `process_map` takes `OBJ0` twice** (`map_plan`, then `process_table_call`) and every `process_unmap` and `process_protect` at least three times.
- **`pager_query_dirty` copies to user memory with `OBJ0` held** (M17): the buffer is verified first, but the copy may still take a family's locks inside the hold.
- **`CLEANUP_HINT` couples F4 to every section's end** (P16).
- The sleep's `ready()` predicate for pager and fence waits is run with the big lock held by `wait_deadline_private`: **the lost-wake protection of these waits is `OBJ0`** (P7, P8).
- Heap headroom (`heap.rs:top_up_headroom`, `init_frames`) takes `OBJ0` with `irq::without` for the self-test and boot only; `heap::service` takes `JOBS` and `HEAP` and no `OBJ0`. Not a site of this area.
