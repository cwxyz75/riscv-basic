# The OBJ0 inventory: the registry and handles (LA3)

Written 2026-12-08 by the engineer of LA3 (OD326 (2); umbrella `work/LA0.md`; rules in `docs/prompts/lock-audit.md`), by reading the code of `main` at
`7945b689` (`kernel/`, `ksys/`, `kcore/`, `klock/`). No boot and no test was run. The record **describes and proposes; it chooses nothing**: each fix
belongs to the fix plan, with the owner. Anything the code did not settle is marked **open**, with the question, and collected in section 6.

**What is described.** The code on `main`. Another engineer is renaming `irq::without` to `bkl::section` on the epic branch (LA1); sites are named by
function, so the record stays valid. Below, "a section" is a hold of `OBJ0` made by `irq::without` (through `locked_state`, `any_state` when the lock is not
held, or `bkl::ensure`) or by hand (`bkl::in_trap`, `in_trap_uncharged`, `lock`, `reacquire`). `UserState` is only reached inside one.

## 0. How to read this

**The entry primitives** (`kernel/src/user/mod.rs`, `kernel/src/bkl.rs`, `kernel/src/arch/riscv64/irq.rs`). These are the definitions, not sites; the sites are
their calls.

| Primitive | What it does |
|---|---|
| `irq::without(f)` | interrupts off, `bkl::lock`, `f`, `bkl::unlock`, then (outermost only) `thread::preempt_point`. Not reentrant on one hart as a *take* (`lock` asserts); nested use goes through `ensure` or `with_state`. |
| `user::locked_state(f)` | `irq::without` around `with_state`'s body: opens `&mut UserState`. |
| `user::with_state(f)` | `f` on `&mut UserState` with the lock already held (debug builds: `STATE_OPEN`, one flag for the machine, panics on a nested open); ends with `epoch_safe_point`. |
| `user::any_state(f)` | `with_state` if `bkl::holds()`, else `locked_state`. |
| `bkl::ensure(f)` | `f` as it is if the hart holds the lock, else `irq::without(f)`. |
| `bkl::in_trap(f)`, `in_trap_uncharged(f)` | lock by hand when not held, no preemption point at the end (trap context); `_uncharged` is the work of no thread. |
| `bkl::lock`, `try_lock`, `reacquire` | the raw take; `reacquire(depth)` takes it back to a depth after `release_all`. |
| `with_caller`, `with_caller_opt` | `locked_state` plus the caller's table and job (device-domain calls: LA4's). |
| `bkl::unlock` (outermost) | **`user::collect_wakes`** (site C1) runs under the lock on every outermost end, then `deliver_wakes` after it. |

**Paths.** A system call from user mode reaches `trap::user_syscall` -> `syscall` -> `dispatch_call`, which tries `syscall_special`, then `direct_call`, then
`object_call`. The hot calls (`user/hot.rs`) are tried first, from the trap handler's quiet path (`arch::trap::lock_free_syscall` -> `hot::hot_syscall`),
with no `OBJ0`; a fall-back returns `false` with nothing changed and the call then takes the path above from its start. Every full-path call ends
with `notify()` (cleanup, section C3-C8) except where noted, and `settle_handle_table` (A8) when a handle table grew.

**Frequency classes** (section 2): *per call* (every system call, or every outermost section end), *per event* (a handle removed, an object destroyed, a
wake), *per page* (a fault; none here), *per lifecycle* (an object, thread or process made or ended), *admin* (rare calls, diagnostics), *background*
(collector, tick, evacuate), *boot*. These are classes read from the code, not measurements: the census (LA1, LA7) gives the numbers.

**Names.** Sites `A1`.. to `G12` (section 1); registry fields `K1`.. and `UserState` or other fields `U1`.. (section 2); pairs `P1`.. (section 3).
Fields of `Registry<KObj>` (`Kobjs`) are in `kcore/src/object.rs`; `UserState` is `ksys/src/state.rs`; `Process` is `ksys/src/proc.rs`.

**Counts.** 109 sites in scope (A 22, B 24, C 17, D 4, E 18, F 12, G 12), listed in section 1 with the check that they all appear (1.9). 26 registry
fields (K1-K26; K23 and K24 are not guarded by `OBJ0`), 19 `UserState` fields (U1-U19) and six other structures in section 2. 26 two-step pairs
in section 3 (P1-P26). Section 4 gives the other classes under each site, section 5 the candidate homes.

## 1. The sections

### 1.1 The fourteen calls LA3 owns, and what they share (group A, 22 sites)

Every call below takes the path it is listed under; the state each section touches is in section 2 (field ids). `HT` is the caller's handle-table lock.

| Call | Path to its section | Sections (site) | State touched |
|---|---|---|---|
| `handle_duplicate` | `object_call` -> `irq::without` -> `dispatch` (A1) -> `dispatch_in` -> `HT` -> `narrow_sections` -> `obj_section` -> `ksys::obj_call` -> `ipc_handle_duplicate` -> `HandleTable::duplicate` | A1, then A8 | `threads` (`pid_of`) U3, `procs` U2 (caller's record, its `handles` and `job`), cells K24 (rights mask, `retain`), `mark_work` K11 (`insert` -> `shade`), (`short`: creating calls only; none here) |
| `handle_replace` | as above; in `object_call`'s notify list | A1, A2 (notify), A8 | as above, plus `gone` K7 and the observers K22 (`handle_gone`: `obs_through` wakes the old handle's observers; a note is pushed only if the object has bindings), `obs.ans` K22 (wakes) |
| `object_signals` | as above, but `reads_handles_only` (no `HT`) -> `ipc_simple` -> `signals_of` | A1 | U3, U2, K24 |
| `timer_cancel` | as above (no `HT`) -> `ipc::timer_cancel_in`; notify list | A1, A2 | U3, U2, K24 (the timer's cell: `cancel`), `timers` K19 (`cpu_sync`: the CPU list), the per-hart queues under `TIMERQ` |
| `timer_take` | as above (no `HT`) -> `ipc::timer_take_in`; notify list; `dispatch` then `thread::timer_call_done` (a re-armed hart timer) | A1, A2 | as `timer_cancel`, plus `thread::timer_env` (the scheduler's clock) |
| `socket_create` | `object_call` -> `dispatch` (creating: `clear_short`, `room_decide`, `collector::triggers`) -> `ledger_section` (`JOBS` lazily) -> `ipc_create` -> `socket_create_in`; notify list; `room_restart` | A1, A2, A3, A8 | U3, U2, K1 (`reserve_for` stash), K5 (`settle`, `charge_objects`), K25, U5 `room_waits`, K2, K21, K26 (`triggers`), K24 (two new cells, `with_pair_settled`), `mark_work` K11 (two `insert`s), K22 |
| `port_bind` | as `socket_create` minus the creation steps; `ledger_section` -> `ipc_port` -> `port_bind_flags_in` | A1, A2, A8 | U3, U2, K5 (`settle`), K24 (`bind_checks`, `with_port`, `bound_reserve`, `bound_add`, `with_port_settled`), K22, the meter/`port_units` in `Shared` |
| `port_unbind` | as above -> `port_unbind_in` | A1, A2 | U3, U2, K5, K24, K22 |
| `port_rearm` | as above -> `port_rearm_in` | A1, A2 | U3, U2, K5, K24, K22 |
| `memory_pressure_create` | `syscall_special` -> `process_call` -> `process_table_call` (A5) -> `process_table_locked` -> `TableLocks::of_call` -> `table_call_machine` -> `ksys::proc_call_in` -> `memory_pressure_create`; `notify` | A5, A8 | U2, K24 (`resource_of`, `payer_admit`), K1, K5, K18 `tracked` (`reserve_tracked`, `create_charged`), K11, the ledger's `pressure_shown` (under `JOBS`) |
| `object_set_name` | `syscall_special` -> `process_call` -> `process_table_call` (A5) -> ... -> `ksys::info::object_set_name`; `give_label` after the section for a thread; `notify` | A5 | U2, U3, K24 (`set_display_name`), the VMO store (`Named::Vmo`, under `VMOSTORE`/family), the scheduler's thread record (`TT`, after the section) |
| `object_get_info` | as `object_set_name`; first `thread::charge_running` for THREAD/PROCESS/JOB topics; `read_cpu` before the memory lock; `snapshot_run` is for other calls | A5 | U2, U3 (`live_tids`), K24, K5 (JOB topic: `ipc::settle` drains the credits), the ledger (JOB topic, under `JOBS`), the VMO store (VMO topic), the scheduler (`cpu_ns`, `thread_sched`, names: `TT`) |
| `debug_write` | `direct_call` -> `debug_write_call` | A7 (two sections, one `reacquire`) | U2, K24 (`debug_of`: the debug resource with WRITE), `pass` U18, `fail` U19 |
| `debug_stat` | `direct_call` -> `debug_stat_call` | A6 (up to two sections per call) | U2, K24 (`debug_of`), then one counter by selector: `collector::stat` (K-fields: `live`, `sweep_active`, `pass_wanted`, `owed`, `slices_paid`; U16 `off_path_slices`), `backstops` U14, `swap` U12, `pagers` U11 (`dump_state`, test builds), `procs` U2 (`process_stat`), others read atomics |

**What happens after the section of every full-path call (sites C3-C8):** `notify()` -> `notify_with` -> if `OBJ0` is not held and `CLEANUP_HINT` is clear: no
lock; else `bkl::ensure(notify_held)`. See group C.

| ID | `file:function` | Primitive(s) | Reached by | State read / written |
|---|---|---|---|---|
| A1 | `kernel/src/user/trap.rs:dispatch` (with `dispatch_in`, `narrow_sections`, `obj_section`, `ledger_section`, `wide_sections`, `room_decide`, `collector::triggers`) | `with_state` x1 (inside `object_call`'s `irq::without`) | every call that is not hot, not special and not direct: the 14 calls above that go through `object_call`, **and every hot call's fall-back** that takes the object path (`channel_write`, `channel_read`, `channel_read_txid`, `socket_write`, `socket_read`, `socket_shutdown`, `event_signal`, `port_queue`, `handle_close`, `channel_create`, `event_create`, `port_create`, `timer_create`, `vmo_create` (non-LARGE), `timer_set`), the `ksys` and `ipc` calls under it | reads U3 (`pid_of`), U2 (`procs.get_mut`), U6 `dtb_vmo`, U15 `irq_owners`; reads/writes K1-K26 as each call does (section 2); K25 (`clear_short`, creating calls only), U5 (`room_decide`), K2, K21, K26 and the pass state (`triggers`: `collect_due`, `overdue`, `on_pressure`, `ask_on_refusal`, `lift_in_section`); writes K22 `obs.ans`, K7 `gone` |
| A2 | `kernel/src/user/trap.rs:object_call` | `irq::without` x2 (the `dispatch` loop; the `HANDLE_CLOSE` settle block), `any_state` x1 (inside the settle block), `locked_state` x3 (a close's `release_step` loop; the reap of job exception channels; the second `release_step` loop) | the notify-list calls (`channel_write`, `channel_read*`, `handle_close`, `handle_replace`, `event_signal`, creating calls, `socket_*`, `port_*`, `timer_*`) | reads K8 `work` (`owed`), K20 `closed[CLOSE_JOB_EXC]`, U7-style job records (`reap_closed_job_channels`); writes K8, K5, K9 `slices_paid`, K10, K3 `graveyard` (destructions in `release_step`), U1 `ktable` (closes the kernel end) |
| A3 | `kernel/src/user/trap.rs:room_restart` | `locked_state` x1, `irq::without` x1 (`killed_now`, whose `with_state` is LA6's) | a creating call refused QUOTA or NO_MEMORY: `socket_create`, and the hot creators' fall-backs (`channel_create`, `event_create`, `port_create`, `timer_create`) | reads/writes U5 `room_waits` (this thread's entry), K20 via `room_step` is in A1 (`room_decide`); then `collector::help` (D3) |
| A4 | `kernel/src/user/trap.rs:finish_read` | `locked_state` x2 (`deferred_abort`; `commit_deferred`) | the fall-back of hot `channel_read`, `channel_read_txid`, `socket_read` for a big read (>= `OUTSIDE_COPY_MIN`) or a failed hot copy, and `channel_call`'s reply (`finish_reply`) | reads U3, U2 (caller's table, `killed`); K24 (the held message, the end, the handle moves: `deferred_commit`), K11 (`insert` of moved handles), K22 |
| A5 | `kernel/src/user/calls.rs:process_table_call` | `locked_state` x1 | `object_get_info`, `object_set_name`, `memory_pressure_create` (and LA5's/LA6's `process_self`, `process_clone_handles`, `process_sync_icache`, `vmo_create_child`, `resource_swap`) | see the table above |
| A6 | `kernel/src/user/trap.rs:debug_stat_call`, `last_windows_call`, `watch_call`, `lock_stat_call`, `debug_phys_of` | `locked_state` x2, x1, x1, x1, x1 | `debug_stat` (selectors 300, 310-318, 347-350 check the handle in a section of their own, then read their value; 230, 164 likewise; every other selector in one section: `debug_stat_locked`) | U3, U2, K24; per selector, as above |
| A7 | `kernel/src/user/trap.rs:debug_write_check`, `tally_verdicts`, `debug_write_call` | `locked_state` x1, `locked_state` x1, `bkl::reacquire` x1 (after `release_all`, which on this path releases nothing: the call holds no lock between its sections, so the depth is 0) | `debug_write` | `debug_write_check`: U3, U2 (`aspace` clone), K24; `tally_verdicts`: writes U18, U19 |
| A8 | `kernel/src/user/lifecycle.rs:settle_handle_table` | `locked_state` x1 | the tail of every full-path and hot call that grew its table (`handle_duplicate`, `handle_replace`, `socket_create`, other creations, reads that move handles, `process_*`; not `port_*`, which grow no table); when the table's growth record says unsettled | reads U3, U2 (`handles`, `job`); writes the table's growth settle (charged to `JOBS`: `settle_growth`) |

### 1.2 The hot calls' fall-backs (group B, 24 sites)

`user/hot.rs` and `kcore::ipc::hot`. A hot call falls back, with nothing changed, when: the return is not quiet at entry (attention word moved, a suspend or
interrupt pending anywhere, a copy-on-write sync owed, a pager notice pending); a 32-bit argument is too wide; a size is over its limit; the thread is not
admitted to the observers (a wait: the full path admits it once, `admit_caller`, B4); a staging failure (a bad pointer, a page a pager owes, no memory); a
copy out that failed or a read whose process was marked or whose thread was interrupted; `HotError::Full` (an allocation under a lock, a credit owed
(`Shared::credits_owed`, mirror of K5), a port to prune, a table, quota or policy refusal, the registry's or its lists' room (`list_room`, mirror of
K1/K3/K4/K5/K8/K11 capacity), a creation past the collector's trigger (`hint_threshold`, `hint_wanted`: mirrors of K2, K21)); a creation under memory-pressure
level other than NORMAL; a LARGE or physical `vmo_create`; a `handle_close` at a pressure level other than NORMAL, or of an object the hot path does not
destroy; a wait that ended for an interrupt or a move of the attention word. A `channel_call` whose request was queued ends on the full path's reply half
(`Out::CallCold` -> `waits::call_reply`).

| Hot call | Fall-back lands in |
|---|---|
| `channel_write`, `socket_write`, `port_queue` (a charge refused, a credit owed, a port to prune) | A1 (staged writes go through `ledger_section`; unstaged through `ksys_section`), A2 notify, A4 for the copy-out half of big reads |
| `channel_read`, `channel_read_txid`, `socket_read` | A1 (`ksys_section`, `ipc_channel_read`) then A4 `finish_read` (deferred copy, commit), A2 |
| `socket_shutdown`, `event_signal` | A1 (`obj_section`) |
| `channel_create`, `event_create`, `port_create`, `timer_create`, `vmo_create` | A1 (`ledger_section` or `ksys_section`) with A3 `room_restart`; collector triggers `D` |
| `handle_close` | A1 (`ipc_handle_close`: `close_bounded`) then A2's settle block and release loops; the hot half's handed-over release ends in B1 `finish_full` |
| `timer_set` (non-monotonic or with a subject) | A1 -> `wide_sections` -> `timer_set_call` (two sections: the record read under memory locks, then `timer_set_apply`) |
| `object_wait` | B2 `waits::object_wait` |
| `port_wait_many` | B2 `waits::port_wait_many` (and B4's helpers) |
| `channel_call` | `waits::channel_call` (B4), `call_reply` (B4) |

| ID | `file:function` | Primitive(s) | Reached by | State read / written |
|---|---|---|---|---|
| B1 | `kernel/src/user/hot.rs:finish_full` | `locked_state` x4 (absorb and release; each `release_step` loop; the reap; its loop) | any hot call that left `Answer::gone` or `Answer::release` (a moved handle whose object has bindings; a failed copy whose end was destroyed; a close the hot path does not destroy: `Answer::needs_full_after`) | writes K7 (`absorb_gone`), K8 (`release_bounded`, `release_step`), K9, K10, K3, K5, K20; reads K8 `owed`; U7 job exception channels (`reap_closed_job_channels`) |
| B2 | `kernel/src/user/waits.rs:object_wait` | `locked_state` x1 (`obs_forget`), `irq::without` x1 (`signals_now`), and the `in_process` section (B3) for `object_wait_check` | `object_wait` (no deadline, `deadline` 0, or a hot fall-back) | K22 observers (`obs_forget`), U3, U2, K24 |
| B3 | `kernel/src/user/waits.rs:in_process`, `in_process_mem`, `in_process_mem_no_table` | `locked_state` x1 each | `object_wait` (`in_process`), `channel_call` (`in_process_mem`), `port_wait_many`'s poll (`in_process_mem_no_table`) | U3 (`caller_pid`), U2, `HT` and `AS` of the caller, K24, K22; `port_poll_many` writes the port's list, K5 (credit) |
| B4 | `kernel/src/user/waits.rs:signals_now` (`with_state` x1), `register_wait_kind` (`with_state` x1), `admit_caller` (`locked_state` x1), `port_obj_of` (`locked_state` x1), `touch_port_obj` (`locked_state` x1), `port_block` (`locked_state` x1), `port_may_wait` (`irq::without` x2), `channel_call` (`locked_state` x1), `call_reply` (`with_state` x1, `locked_state` x3, `irq::without` x1) | as listed | `object_wait`, `port_wait_many`, `channel_call` (and their hot fall-backs) | K22 (`obs_admit`, `obs_register`, `obs_forget`, `obs_retire`), `thread::set_obs_rec` (the thread's own record), U3, U2, K24 (signals, the port, `settle_port`), `UThread::call` (U4, in `channel_call`, `call_reply`), `killed_now`/`interrupted_now` (LA6's sites, `with_state` over U2/U4) |
| B5 | `kernel/src/thread.rs:wait_deadline_registered` | `bkl::ensure` x1 | `object_wait`, `port_block`, `call_reply`, `KernelEnd::wait_readable` (E); also `lifecycle.rs` (LA6) and the collector's `wait_deadline_private` (D2) | runs `ready` and `register` (the closures above) and `sched().prepare_block_on`, `sleep_until_on`, `reschedule`, in one hold |

(`wait_deadline_private` is `wait_deadline_registered` with no registration; its other callers are `collector.rs:main` (D2), `fence.rs:wait` (LA5), `waits.rs:pager_wait` (LA5) and `lifecycle.rs` (LA6).)

### 1.3 The section end and the cleanup (group C, 17 sites)

| ID | `file:function` | Primitive(s) | Reached by | State read / written |
|---|---|---|---|---|
| C1 | `kernel/src/user/wake.rs:collect_wakes` | `with_state` x1 | **every outermost end of a section** (`bkl::unlock`), whatever called it: every full-path call, fault, teardown, kernel thread, boot | reads/writes K22 (`take_notify`, `recycle_notify`, `notify_pending`), K7 (`gone_pending`, `take_gone`), K18 (`sync_pressure_signals` when the level moved), K5/K6 through `end_bindings_made_through` (credits for ended bindings), K24; reads K3, K4 (`has_dead`), U8 (`deferred_teardowns`), K20 (`closed_pending`, `closed_overflow` for `CLOSE_PAGER`), U11 (`pagers.has_woken`) in `cleanup_due`; writes `CLEANUP_HINT`, the hart's `wakes` cell, `wake_sync`, `wake_kick`; `collector::level_moved_objs` (K21, K26) |
| C2 | `kernel/src/user/wake.rs:wakes_owed` | `with_state` x1 | `bkl::flush_wakes` (a page fault's wait, `reschedule`, `debug_write` none) | reads K22 `notify_pending`, K7 `gone_pending` |
| C3 | `kernel/src/user/wake.rs:notify_with` | `bkl::ensure` x1 (`notify_held`) | every call's `notify`/`notify_sync` when `CLEANUP_HINT` is set or the lock is held | reads `CLEANUP_HINT` |
| C4 | `kernel/src/user/wake.rs:cleanup_dead` | `bkl::ensure` x1 (`cleanup_dead_held`) | `notify_held`, teardown paths (LA6), the collector | as C6 |
| C5 | `kernel/src/user/wake.rs:notify_held` | `any_state` x1 | `notify_with` | reads/writes K20 (`reap_closed_channels`: `closed_overflow_take`, `closed_take`), U11 (`pager_gone`), K24, the VMO store (T324); then `wake_pager_waiters` (LA5's `any_state`) and `heap::service` (`JOBS`, `HEAP`; no `OBJ0`) |
| C6 | `kernel/src/user/wake.rs:cleanup_dead_held` | `any_state` x5 (the "nothing to do" look; `begin_cleaning`; `drain_dead`; `recycle` + `end_cleaning`; the final `recycle`) | `cleanup_dead` | reads K3, K4, U8 (`deferred_teardowns`); writes K3/K4 (`drain_dead` swaps them, `recycle` returns them), U9 `kernel_cleaning` (`begin_cleaning`, `end_cleaning`), U4 `UThread::cleaning` |
| C7 | `kernel/src/user/wake.rs:bury` | `any_state` x4 (an `Exception` object: `exception_gone`; a `Pager`: `pager_destroyed`; an `Interrupt` with a vector: `iommu::vector_closed`; an `Interrupt` with a wired source: `release_unless_owned`, `aia::release`) | `cleanup_dead_held`, for each destroyed object that `needs_cleanup` | K24 (the exception, pager, interrupt objects), U11 pagers (LA5), U15 `irq_owners`, U1 `ktable` (closes the kernel end), U7 job exception channels; **the other arms of `bury` take no `OBJ0` themselves but run under the caller's section**: `vmofam::release_vmo` (VMO store, LA5), `request_kill` (C8's neighbour, LA6), `kmem::jobs().jobs().release` (`JOBS`), `iommu::closed` (`IOMMU`, LA4) |
| C8 | `kernel/src/user/wake.rs:run_deferred_teardowns` | `any_state` x3 (`deferred_runners` look and insert; `take(deferred_teardowns)`; `remove`) | `cleanup_dead_held` at its end; a teardown (LA6) runs inside | writes U8 `deferred_teardowns`, U10 `deferred_runners` (shared with LA6) |
| C9 | `kernel/src/user/wake.rs:wake_threads_of`, `request_kill_held` | `any_state` x1, x2 | LA6 (`process_kill`, `request_kill`, teardown), reached from `bury` | listed so the grep count of `wake.rs` (20) is whole: 3 of the 20 are LA6's |

(`bkl::flush_wakes`, `release_all`, `released` are not sites: they call C2 and `unlock`.) The sites C1-C8 are 17 with C9's 3 excluded.

### 1.4 The collector (group D, 4 sites)

| ID | `file:function` | Primitive(s) | Reached by | State read / written |
|---|---|---|---|---|
| D1 | `kernel/src/user/collector.rs:busy` | `locked_state` x1 | the suite's waits, end-of-suite checks (test/boot) | reads K21 `wanted`, K8 `owed`, K23 `leaks`, `sweep_active` (the phase atomic) |
| D2 | `kernel/src/user/collector.rs:main` | `with_state` x1 (the sleep predicate, inside `wait_deadline_private` -> `bkl::ensure`), `locked_state` x1 (one unit) | the collector thread, forever | predicate: `sweep_active` (phase, atomic in `Shared`), K21 `wanted`, K8 `owed`; the unit: `UserState::collect_unit` (reads/writes U17 `root_scan_next`, `root_cursor`, `sweep_grace`, U16 `off_path_slices`; U2 `procs` (`handles.with_table` for the shading), U1 `ktable` roots; K11-K17 mark state, K8, K9, K10, K21, K26; the pass `kcore::collect::Pass` (own lock `COLLECTOR`); frees through `release` -> K3, K5, K7(`handle_gone` none), K20 `peer_gone`), `lift_wanted` and `BOOSTED`; then `notify()` (C3) and `irq::window` |
| D3 | `kernel/src/user/collector.rs:help` | `locked_state` x1 | a creating call short of room (`room_restart`, A3) | as D2's unit via `UserState::help_unit` |

`collector::triggers`, `lift_in_section`, `refused_in_section`, `level_moved_objs` run inside A1, C1 and the LA6 sections (`process_create`, `thread_spawn`, a LARGE `vmo_create` block): they take no primitive of their own.

### 1.5 The kernel's own handle table and who uses it (group E, 18 sites)

`UserState::ktable` (U1) holds handles the kernel itself keeps: the creators' ends of bootstrap channels (`process.kernel_end`), the exception channels' kernel ends
(`p.exc_channel`, a job's record), pagers' request channel ends (`ipc::PagerObj`), the thread-object handles of exception rooms (`ksys::exception`), the root
authority handles (`Roots`), the interactive serial bridge's socket, and boot-time test objects. Every user of it is inside a section; its slots are
guarded by `OBJ0` (it is not an `HtCell`, so it has no `HT`).

| ID | `file:function` | Primitive(s) | Reached by | State |
|---|---|---|---|---|
| E1 | `kernel/src/user/kobjects.rs:KernelEnd::drop` | `locked_state` x1 | dropping a `KernelEnd` (a kernel-side test or the launcher) | U1 `ktable.close`, K8/K3 (cascade) |
| E2 | `kernel/src/user/kobjects.rs:take_bootstrap` | `locked_state` x1 | `start_with_roots`, `interactive::boot`, boot tests | `procs[pid].kernel_end` (U2) taken |
| E3 | `kernel/src/user/kobjects.rs:KernelEnd::write` | `locked_state` x1 | kernel threads, boot | U1, K24 (`channel_write_in`), K22 |
| E4 | `kernel/src/user/kobjects.rs:KernelEnd::read` | `locked_state` x1 | same | U1, K24, K22, closes the handles read |
| E5 | `kernel/src/user/kobjects.rs:KernelEnd::write_with_vmo` | `locked_state` x1 | `interactive::boot` path | U1, K24, K1, K5 (quota), the VMO store |
| E6 | `kernel/src/user/kobjects.rs:KernelEnd::write_handles` | `locked_state` x1 | `send_roots` | U1, K24 |
| E7 | `kernel/src/user/kobjects.rs:KernelEnd::wait_readable` | `locked_state` x2 (`obs_admit`; `obs_forget` + `obs_retire`), `with_state` x2 (the predicate; the registration) inside `wait_deadline_registered` | kernel threads waiting on a bootstrap channel | K22, U1, K24 |
| E8 | `kernel/src/user/kobjects.rs:KernelSocket::drop` | `any_state` x1 | dropping the serial bridge | U1 |
| E9 | `kernel/src/user/kobjects.rs:KernelSocket::read` | `any_state` x1 | the serial bridge thread (`interactive`) | U1, K24 |
| E10 | `kernel/src/user/kobjects.rs:KernelSocket::write` | `any_state` x1 | same | U1, K24 |
| E11 | `kernel/src/user/kobjects.rs:KernelSocket::signals` | `any_state` x1 | same | U1, K24 |
| E12 | `kernel/src/user/kobjects.rs:kernel_socket_pair` | `any_state` x1 | `interactive::boot` | U1, K1, K5, K24, K11 |
| E13 | `kernel/src/user/kobjects.rs:ktable_close` | `any_state` x1 | `interactive`, `timers::probe::close`, `Roots::discard` | U1, K8 |
| E14 | `kernel/src/user/kobjects.rs:ktable_readonly_vmo` | `locked_state` x1 | `interactive::boot` | U1, K24, the VMO store |
| E15 | `kernel/src/user/kobjects.rs:Roots::make` | `locked_state` x1 | `start_with_roots`, `interactive::boot`, boot tests | U1, K1, K5, K18 (a job object: `reserve_tracked`) |

The seven functions named in `KernelEnd`'s and `KernelSocket`'s impls give 18 call expressions in the file (counted by the grep of 1.9: `drop` x2 (E1, E8), `take_bootstrap`, `write` x2 (E3, E10), `read` x2 (E4, E9), `write_with_vmo`, `write_handles`, `wait_readable` x4, `kernel_socket_pair`, `ktable_close`, `ktable_readonly_vmo`, `signals`, `make`). The table has 15 rows for 18 expressions (E7 has 4).

**Other users of `ktable`, inside sections that LA3 does not own** (listed so the fix plan sees them; each is another inventory's site): `ksys::exception` (room handles, the exception channels: `us.ktable` in `ksys/src/exception.rs`), `ksys::pager` (the pagers' request channel ends), `lifecycle::teardown_objects` (closes `kernel_end`, `exc_channel`), `loader::start_locked` (`channel_create_in` into `ktable`), `timers.rs` probes, `UserState::sweep_slice` and `roots` (shade, D2), `UserState::room_release`.

### 1.6 The registry's timers (group F, 12 sites)

`Registry::timers` (K19) is a `TimerSet`: the share of the per-hart queues (each under its `TIMERQ`) and the **CPU list**, which is the registry's and changed under `OBJ0`.

| ID | `file:function` | Primitive(s) | Reached by | State |
|---|---|---|---|---|
| F1 | `kernel/src/user/timers.rs:tick` | `bkl::in_trap` x1, `with_state` x1 (the fallback only: no interrupt answer for the hart; a defect a debug build asserts) | the timer interrupt, never in a correct kernel | K19, K24, K22 |
| F2 | `kernel/src/user/timers.rs:cpu_tick` | `bkl::in_trap_uncharged` x1, `with_state` x1 | the hart's charge finding a thread's or process's CPU clock at its alarm (a tick path) | reads K19 CPU list (`expire_cpu`), writes the timers' cells (K24), `cpu_sync`, K22 |
| F3 | `kernel/src/user/timers.rs:evacuate` | `bkl::ensure` x1, `with_state` x1 | `hart_idle_step` of a hart going offline (LA6's call `hart_set_online`; background) | reads K19 (the queues' homed count), K24 (`carry`: each timer under its `OBJ`) |
| F4-F9 | `kernel/src/user/timers.rs:probe::make`, `arm_every`, `arm_cpu`, `take`, `homed_on`, `signalled` | `locked_state` x1 each | boot self-tests only (`cfg(not(feature = "release"))`) | U1, K24, K19 |

The timer calls themselves (`timer_create`, `timer_set`) take the registry's `timers` through A1 and `timer_set_call`; `timer_cancel`, `timer_take` are A1.

### 1.7 Boot, test and diagnostic sites (group G, 12 sites)

Not on a program's steady-state path; every one reads `Kobjs` or `procs`. No inventory in LA0's table owns them: **open (O1)**.

| ID | `file:function` | Primitive | Reached by |
|---|---|---|---|
| G1 | `kernel/src/user/mod.rs:init_state` | `locked_state` | `kmain` (boot) |
| G2 | `kernel/src/user/mod.rs:backstops` | `any_state` | test hook (`debug_stat` 120-124 reads the same) |
| G3 | `kernel/src/user/mod.rs:reported` | `locked_state` | the end-of-suite verdict |
| G4 | `kernel/src/user/mod.rs:job_ledger` | `any_state` (+ `ipc::settle`: drains K5) | leak oracle |
| G5 | `kernel/src/user/mod.rs:process_count` | `any_state` | leak counter; `wait_for_teardowns` |
| G6 | `kernel/src/user/mod.rs:sweep_epoch` | `locked_state` | leak report (`cfg` test) |
| G7 | `kernel/src/user/mod.rs:report_processes` | `locked_state` | leak report |
| G8 | `kernel/src/user/mod.rs:report_stall` | `locked_state` | stall diagnostics |
| G9 | `kernel/src/user/mod.rs:try_process_name` | `bkl::try_lock` x1 then `locked_state` x1 | panic report |
| G10 | `kernel/src/user/mod.rs:pager_leftovers` | `locked_state` | leak check |
| G11 | `kernel/src/user/mod.rs:live_objects` | `locked_state` | leak check |
| G12 | `kernel/src/user/mod.rs:with_objs` | `with_state` | the IOMMU's fault interrupt (LA4's path; the function is the shared door) |

G1-G11 are 12 expressions (`try_process_name` has two). G12, `with_objs`, is a door like the primitives of table 0 (`any_state`, `locked_state`, `with_caller`, `with_caller_opt`) and is not counted; the IOMMU's fault interrupt (LA4) is its caller. **Kernel boot self-tests** (`smp_tests.rs` 14, `user_tests.rs` 6, `selftest.rs` 5, `sched_tests.rs` 1 expressions)
are test code, run before or beside the suite: counted here, not analysed.

### 1.8 Reached from these sections, owned by another inventory (not counted in the 109)

`lifecycle.rs`: `teardown_objects` (five `locked_state`), `teardown_take`, `teardown_end`, `finish`, `leave`, `killed_now`, `interrupted_now`, `suspend_blocks`,
`park_while_stopped`, `forget_hart`, `take_interrupt`, `job_of_thread` (LA6); `loader.rs:start_locked` (LA6); `wake.rs:wake_threads_of`, `request_kill_held`
(LA6); `waits.rs:futex_*`, `pi_*` (LA6); `waits.rs:pager_wait`, `wake_pager_waiters`, `pager_after_call`, `fence.rs:*`, `calls.rs` map, unmap, protect, pager,
swap and reclaim sections, `trap.rs:vmo_resolve`, `vmo_resolve_rights`, `fence_restart` (LA5); `iommu.rs:with_caller*`, `aia.rs` kernel and vector notices
(`in_trap_uncharged`), `trap.rs:retain_dtb`, `device_domain_call` (LA4); `trap.rs:activate_current_slow*`, `page_fault_quiet`, `raise_fault`,
`apply_pending_regs`, `hart_call`, `fp.rs` slow paths, `thread.rs:reschedule` (`reacquire`), `smp.rs` probes (LA6); `ledger.rs:read` (`any_state`, LA5).

### 1.9 The check

Entry points: `bkl::lock`, `try_lock`, `ensure`, `in_trap`, `in_trap_uncharged`, `reacquire`, `irq::without`, `with_state`, `any_state`, `locked_state`,
`with_caller`, `with_caller_opt`. The grep (`grep -nE 'bkl::(lock|try_lock|ensure|in_trap|in_trap_uncharged|reacquire)\(|irq::without|with_state|any_state|locked_state|with_caller'`
over `kernel/src ksys/src kcore/src klock/src`) finds 332 lines. Of those lines, the in-scope files give, counting code expressions only (not comments or the definitions of the primitives):

| File | Expressions in scope | Where in this record |
|---|---|---|
| `user/kobjects.rs` | 18 | E1-E15 |
| `user/collector.rs` | 4 | D1-D3 |
| `user/wake.rs` | 20 (17 here, 3 LA6's) | C1-C9 |
| `user/hot.rs` | 4 | B1 |
| `user/timers.rs` | 12 | F1-F9 |
| `user/mod.rs` | 12 (excluding the primitives' own definitions and `with_objs`) | G1-G11 (`with_caller` and `with_caller_opt`: LA4) |
| `user/trap.rs` | 20: `dispatch` 1, `object_call` 6, `room_restart` 2, `finish_read` 2, `debug_stat_call` 2, `last_windows_call` 1, `watch_call` 1, `lock_stat_call` 1, `debug_phys_of` 1, `debug_write_check` 1, `tally_verdicts` 1, `debug_write_call` 1 | A1-A4, A6, A7 |
| `user/calls.rs` | 1 (`process_table_call`) | A5 |
| `user/lifecycle.rs` | 1 (`settle_handle_table`) | A8 |
| `user/waits.rs` | 19 in LA3's functions (the other 18 are futex and pager sites: LA6, LA5) | B2-B4 |
| `thread.rs` | 1 (`wait_deadline_registered`) | B5 |

Sum: A 22 + B 24 (B1 4 + B2-B4 19 + B5 1) + C 17 + D 4 + E 18 + F 12 + G 12 = **109**. **They all appear.** After LA1 the same list is
`scripts/lock_census.py sites --list`; the rename `irq::without` -> `bkl::section` changes the primitive's name, not these functions.

## 2. The state

The registry `Kobjs` is `Registry<KObj>` (`kcore/src/object.rs`). Its **object cells** (K24) are under their own per-slot locks (`OBJ`, `klock::objcells`)
and need no `OBJ0` for their contents: an object's state, its stored signal word, its observers' list, its bindings list (`binds`), and a port's second lock
(`PORTQ`). The hot calls reach them through `Shared` (K23, atomics, no `OBJ0`). What `OBJ0` guards is every **other** field of `Registry`, which is reached only
by `&mut Registry` (or `&Registry`) in a section, and the `UserState` fields.

"Mostly read": R = read far more than written, W = written about as much as read or more, B = both, by different paths.

### 2.1 `Registry` fields (K)

| ID | Field (type) | Owner | Readers (`file:function`, path) | Writers | Frequency | Mostly read |
|---|---|---|---|---|---|---|
| K1 | `stash: ChunkVec<u32>` vacant slots taken ahead of creations | registry | `create_charged` (every creation on the full path), `stashed` (tests) | `reserve_for` -> `stash_slots` (via `Quota::objects_with`: every full-path creation: A1 `socket_create`, `memory_pressure_create` (A5), LA6's creations, E5, E12, E15), `create_charged` pops | per lifecycle (full-path creations) | W |
| K2 | `threshold: usize` (mirror `Shared::hint_threshold`) | collector trigger | `needs_sweep`, `overdue`, `collect_due` (A1 `triggers`, per call), hot `Shared::trigger_due` (the mirror) | `set_threshold`: `set_caps` (boot, `debug_stat` 327), `reset_threshold` (pass end, D2) | per call (read), background (write) | R |
| K3 | `graveyard: ChunkVec<KObj>` destroyed objects that `needs_cleanup` | registry | `has_dead` (C1 via `cleanup_due`, every section end; C6), `drain_dead` | `bury` (from `release_step`: every destruction of a VMO, process, job, io-domain, exception, pager, interrupt object: A2, B1, D2, E, LA6 teardowns), `drain_dead` (C6), `recycle` (C6), `reserve_tables` (room), `prealloc` | per event (write), per call (read) | R (the read) |
| K4 | `spare: ChunkVec<KObj>` the graveyard's twin | registry | `drain_dead`, `recycle`, `note_list_room` | `drain_dead`, `recycle`, `reserve_tables` | per event | W |
| K5 | `credits: ChunkVec<(JobId, usize, u64)>` credits owed for destroyed charged objects (mirror `Shared::credits_owed`) | registry | `owed_credits` (`settle`, every charging call on the full path: `Quota::objects`, `port_bind`, channel writes with a quota, `job_ledger`, `object_get_info` JOB topic, `ksys/job.rs`, `exception.rs` (LA6)), hot `Shared::credits_owed` (mirror: a charge refused while owed falls back) | `push_credit` (a destroyed charged object: `release_step`), `drain_credits` (`settle`, `settle_then`) | per event (write), per call (read of the count) | B |
| K6 | `short_binds: u32` | registry | `bound_short_inserts` (tests) | `bound_add` (a defect counter) | boot/never | R |
| K7 | `gone: ChunkVec<(ObjId, u64, u64)>` handles removed whose object has bindings (L21c) | registry | `gone_pending` (C1, C2: **every section end**), `take_gone` (C1) | `handle_gone` (HandleTable `close`, `close_bounded`, `replace`, `remove_for_transfer`: `handle_close` full path A2, `handle_replace` A1, channel writes with handles (A1), teardown closes (LA6), `ktable` closes (E)), `absorb_gone` (B1, `take_gone`) | per event (write), per call (read) | R |
| K8 | `work: ChunkVec<ObjId>` owed references (the release list) | registry | `owed` (`object_call` settle, A2; `finish_full`, B1; `collector::busy`, D1; D2's predicate; `lifecycle` teardown (LA6); `debug_stat` 326 (A6)) | `release_bounded`, `release_step` (takes the vec out and puts it back), `leave_queues`, `pass` frees (D2); pushes on a leaked failure (`leaks`) | per event | W |
| K9 | `slices_paid: u64`, K10 `last_units: usize` | registry | `slices_paid` (`debug_stat` 333, 334; `collect_unit`, `help_unit`), `last_units` (tests) | `release_step` | per event | W |
| K11 | `mark_work: ChunkVec<ObjId>`, K12 `cursor`, K13 `grey_cursor`, K14 `scan`, K15 `swept`, K16 `roots_pending`, K17 `mark_incomplete`: **the whole-graph sweep's state** | collector | `sweep_step`, `mark_some`, `free_some`, `next_grey`, `roots_are_pending` | `shade` (**every `HandleTable::insert`** when a sweep is in `Marking` or `Freeing`: A1 `handle_duplicate`/`handle_replace`/creations, E, hot fall-backs: written per call during a sweep), `sweep_begin`, `sweep_roots_done`, `sweep_step` (D2, D3) | background; per call only while a whole-graph sweep runs (it runs only for leaked references: `leaks_unswept`, `debug_stat` 205) | R |
| K18 | `tracked: FMap<(u64, ObjId), ()>` the live job objects (key: job index) and pressure objects (key `PRESSURE_KEY`) | registry | `tracked_next` (`sync_job_signals`: LA6's `process_create`, teardown's last credit, `loader`; `sync_pressure_signals`: **C1 whenever the pressure level moved**), `tracked()` (audits) | `create_charged` (a `job_object_create` (LA6) or `pressure_object_create_in` (A5, `memory_pressure_create`)), `untrack` (`release_step`) | per lifecycle (write), per event (the level moving) | R |
| K19 | `timers: TimerSet` (the share of the per-hart queues, the CPU list `cpu`, `reserve`/`unreserve`) | registry (queues: per hart, `TIMERQ`) | `clock_time`, `queues`, `expire_cpu`, `homed` (F1-F3, A1, `object_get_info` TIMER topic A5) | `timer_create_in` (`reserve`, `queues()`), `cpu_sync` (`timer_cancel`, `timer_take`, `timer_set` on a CPU clock), `subject_gone` (LA6), `destroy` (`untrack`), `set_queues` (boot) | per call (timer calls), background (tick) | B |
| K20 | `closed: [CloseLog; 2]` (`log: Vec<(ObjId, u64)>`, `armed: usize`, `overflow: bool`) peers of watched objects destroyed: `CLOSE_PAGER` (a pager's request channel kernel end, tagged with the pager), `CLOSE_JOB_EXC` (a job's exception channel, tagged with the job) | the pager (LA5) and the job (LA6) | `closed_pending`, `closed_overflow` (C1 `cleanup_due`: every section end, for `CLOSE_PAGER`), `closed_take`, `closed_overflow_take` (C5 `reap_closed_channels`; A2, B1 `reap_closed_job_channels`; LA6 teardowns) | `close_watch_reserve` (`pager_create`; `job_exception_channel`: LA5, LA6), `close_watch_unreserve`, `peer_gone` (**`release_step`: any destruction of a channel end whose peer is watched**), `watch_ended` (`release_step`) | per lifecycle (write), per call (read) | R |
| K21 | `wanted: bool` (mirror `Shared::hint_wanted`) | collector | `pass_wanted` (D1, D2's predicate, `debug_stat` 326), `ask_and_lift` | `want_pass` (A1 `triggers`, `request_pass_after` from LA6's teardown, `room_step`), `sweep_begin` (clears it), `set_wanted` | per call (A1 reads and may set it) | B |
| K22 | `obs: Box<Observers>`: `used`, `free: ChunkVec<u32>`, `idx: FMap<Tid, u32>`, **`ans: Answer`** (the registry's own answer: `notify` threads and ports, `baton`, `gone`, `owed`, `call`, `call_registered`, `release`), `spares: ChunkVec<Notify>` | registry (admitted threads' records are in `Shared::recs`, K23) | `obs_rec_of` (B4), `notify_pending` (C1, C2), `obs_registrations` (stall report G8) | **`obs_admit`**, `obs_retire` (B4 `admit_caller`, E7; LA6 thread end), `take_notify`, `recycle_notify` (C1), **every `&mut Registry` mutation that settles writes `ans`** (via `view()`: channel, socket, event, port, timer, handle calls on the full path: A1, A4, E, LA5/LA6 sections), `absorb_gone` | per call (the answer written and taken at every section end), per lifecycle (admit/retire) | W |
| K25 | `short: AtomicBool` (set where a creation was refused for room that garbage may hold) | the creating call | `take_short` (`room_decide`, A1), `clear_short` (A1) | `note_short` (`create_room`, `Quota::objects_with`: on the full path; also hot? **open (O2)**: the hot creates fall back, so it is a full-path flag) | per call (creating calls) | W |
| K26 | the pass protocol's words: `leaks`, `leaks_swept`, `leaks_sweeping`, `lift_for`, `unproductive`, `ended_at`, `began_at`, `last_freed`, `unfinished`, `slices` | collector | A1 `triggers` (`garbage_possible` reads `began_at`; `lift_wanted`, `overdue`), D2, `room_step` (`unfinished`, `ended_at`, `last_freed`) | `release_bounded`, `release_step` (`leaks`), `pass_ended`, `pass_unfinished`, `note_leak`, `sweep_begin`, `ask_and_lift`, `sweep_step` | per call (read), background (write) | R |

(K23 is `Shared` and K24 the cells: `shared` and `cells` are `Arc` fields set at boot, not guarded by `OBJ0`, and K23 holds
`meter`, `ipc_cap`, `events`, `port_units`, `phase`, `epoch`, `greys`, `recs`, `obs: ObsCounters`, `credits_owed`, `live`, `promised`, `cap`, `next_koid`,
`list_room`, `hint_threshold`, `hint_wanted`, `first_gen`, `inflight`, `ihead`, `ghead`, `pending`, all atomics, read and written with no `OBJ0` by the hot calls
and the full path alike. They are the **mirrors** that let the hot path decide without the registry: K2, K5, K21 and the lists' capacity (`list_room`) are
copied into them by the full path under `OBJ0`.)

K1-K22, K25 and K26 are guarded by `OBJ0`; K23 and K24 are listed because they bound what can stay.

### 2.2 `UserState` and other structures the sections reach (U)

| ID | Field | Type | Owner | Readers | Writers | Frequency | Mostly read |
|---|---|---|---|---|---|---|---|
| U1 | `ktable` | `HandleTable` (the kernel's own) | nothing (kernel) | E, A2 (`reap_closed_job_channels`), C7 (`bury` Exception), D2 (`sweep_slice` roots) | E, `ksys::exception`, `ksys::pager`, `loader`, `lifecycle::teardown_objects` | per lifecycle | B |
| U2 | `procs` | `ProcTable` (sharded; index `PROCS_SHARED` readable with no lock via `proc_head`) of `Process` (`handles: HtCell`, `job`, `aspace`, `kernel_end`, `exc_channel`, `killed`, `live_tids`, `obj`...) | the process | A1 (`procs.get_mut(&pid)`), A5, A7, B3, C1 (none), D2 (`sweep_slice`), G, `TableLocks` | LA6 (create, start, teardown), E2 (`kernel_end.take()`) | per call (read) | R |
| U3 | `threads` | `FMap<Tid, UThread>` | the thread | `pid_of` (A1, A5, A7, `caller_pid`: used by **every** section) | LA6 (spawn, exit), `channel_call` (`call`) | per call (read) | R |
| U4 | `UThread` fields: `call`, `cleaning`, `interrupt`, `suspend`, `parked` | per thread | the thread | `call_reply` (B4), `lend_to_reader` (LA6/A), C6 `cleaning` | `channel_call`, `call_reply`, `cleanup_dead_held` (`cleaning`), LA6 | per call | B |
| U5 | `room_waits` | `FMap<Tid, RoomWait>` | the thread | A3 `room_restart` | A1 `room_decide` (creating calls only); `unregister_thread` | per event (a refusal) | B |
| U6 | `dtb_vmo` | `Option<(u64,u64)>` | boot | A1 (destructured by `dispatch_in`; read by `resource_dtb_call`) | `retain_dtb` (boot) | boot | R |
| U7 | the job records' exception channel (`Jobs::set_exc_channel`, `exc_channel`) | `JOBS`-guarded, not `OBJ0` | the job | A2, B1 (`reap_closed_job_channels`), LA6 | LA6 | per lifecycle | R |
| U8 | `deferred_teardowns` | `Vec<u64>` | the cleaner | C1 `cleanup_due` (**every section end**), C6, C8 | `request_kill_held` (LA6), C8 | per lifecycle | R |
| U9 | `kernel_cleaning` | `FSet<Tid>` | the thread | C6 | C6 (`begin_cleaning`, `end_cleaning`) | per event | W |
| U10 | `deferred_runners` | `FSet<Tid>` | the thread | C8 | C8 | per lifecycle | W |
| U11 | `pagers` | `kcore::pager::Pagers` | the pager (LA5) | C1 (`has_woken`), C5 (`pager_gone`), C7 (`pager_destroyed`) | LA5 | per call (the `has_woken` read) | R |
| U12 | `swap` | `kcore::swap::Swap` | the area (LA5) | A6 (`debug_stat` 298, 299) | LA5 | admin | R |
| U13 | `as_pool`, `asids`, `next_call`, `next_token`, `next_pager`, `next_exc`, `first_handle_gen` | the slot allocator | nothing | `next_call` (A4, B4 `channel_call`) | `ksys::channel_call_send` (`next_call`), LA6 | per call (`next_call`) | W |
| U14 | `backstops` | `Backstops` | boot | A6, G2, LA6 (`process_create`) | boot | boot | R |
| U15 | `irq_owners` | `Arc<IrqOwners>` | the source (LA4) | A1 (destructured), C7 (`release_unless_owned`) | LA4 | per lifecycle | R |
| U16 | `off_path_slices` | `u64` | collector | `debug_stat` 334 | `collect_unit`, `help_unit` | background | W |
| U17 | `root_scan_next`, `root_cursor`, `sweep_grace` | the sweep's root cursor | collector | D2 (`sweep_slice`) | D2 (`sweep_start`, `sweep_slice`) | background | W |
| U18 | `pass` | `u32` | nothing | G3, `report` | A7 `tally_verdicts` | per call (a program that prints a verdict) | W |
| U19 | `fail` | `u32` | nothing | G3 | A7 | same | W |

Other state the sections touch:

| What | Where | Owner / guard | Readers / writers | Frequency |
|---|---|---|---|---|
| `CLEANUP_HINT` | `wake.rs`, `AtomicBool` | stored at every outermost section end by C1 (under `OBJ0`), read by `notify_with` / `cleanup_dead` with no lock | C1 writes, C3/C4 read | per call |
| the hart's `wakes` cell, `wake_sync`, `wake_kick` | `percpu` | the hart (interrupts off) | C1, `deliver_wakes`, `ask_sync_wake` (LA6's `channel_call`) | per call |
| `PASS` (`kcore::collect::Pass`), `BOOSTED`, the collector's counters | `collector.rs` | the `Collector` lock; atomics | D2, D3, A6 (`stat`) | background |
| `USER` (the `UserState` itself), `STATE_OPEN`, `STATE_SITE`, `STATE_HART` (debug) | `mod.rs` | `OBJ0` | every section | per call |
| `HOT_TIMERS`, `OBJ_SHARED`, `PROCS_SHARED`, `IRQ_OWNERS` | `mod.rs`, `hot.rs` | set once at boot (pointers to `Arc`s leaked for good) | read with no lock | per call |
| the thread's own observer record (`thread::obs_rec`) | the scheduler's thread record (`TT`) | the thread | set in `admit_caller` (B4), read by hot waits; cleared at retire | per lifecycle |

## 3. The two-step pairs

For each: the two sections, the state, what goes wrong with `OBJ0` gone and another hart changing it between them, and the candidate fixes of LA0: **(a)** both steps in one hold of the owner's lock, **(b)** a generation or state word checked again at the second step, **(c)** the second step tolerates the change. What the code already does is stated; where it is already safe without `OBJ0`, the pair is marked **held by X** and is listed so that the fix plan keeps X.

**P1. A handle removed -> the bindings made through it end.** Step 1: `HandleTable::close` / `close_bounded` / `replace` / `remove_for_transfer` (A2, A1, B1, A4, LA6) removes the entry and `Registry::handle_gone` pushes `(obj, table, handle)` onto K7 **only if the object's `watchers` count (bindings) is non-zero** (the `obs_through` take). Step 2: the end of the outermost section, `collect_wakes` (C1), `take_gone` and `end_bindings_made_through` (credits K5, `bound_remove`, `settle_port`). State: K7, the object's `watchers` and `binds` (K24), the port's list. Between them (a) a **bind** through the same handle on another hart could add a binding after the count was read (`watchers == 0` -> no note) and the binding outlives its handle (the old T61 behaviour); **held today by `HT`**: a handle value belongs to one table, and `port_bind` and a close of it are serialised by that table's `HT`, which `dispatch` takes for every call that is not `reads_handles_only`. (b) A binding whose handle is gone stays live until the section end: the hot path's polls can deliver it in the window. Candidates: (a) note and cascade under the owner object's `OBJ` in the removal's take (the removal takes `obs_through` already: it can end the object's bindings made through this handle in the same take, one lock); (c) the window is tolerated as today for hot-path removals (`Answer::gone`, B1). The pair also names K7 with K5: the cascade credits.

**P2. A port's binding set: find then act, "changed only on the full path under `OBJ0`".** The code says so in `port_rearm_in` and `prune_port`. The pairs:
- *P2a* `port_bind_made`: `find_key(key).is_some()` and `p.room(true)` (one `with_port` take) -> `with_port_settled` `take_slot` and the binding (a later take). Another bind with the same key, or another bind taking the room, between them: a duplicate key (`InvalidArgs` expected) or a slot taken past the room. (a) one take of the port's `PORTQ` for check, charge, and `take_slot` (the code's own `with_port_settled` already holds the second lock for the charge and make; the check can move into it).
- *P2b* `bound_reserve(obj)` (room in the object's `binds`) -> `bound_add(obj, port, slot)` (insert into the list): room reserved in one take, used in another; another bind of the same object between them consumes the room: `short_binds` (K6) counts it, "a defect". (a) both in the object's `OBJ`; or (b) `bound_reserve` returns the room as a token.
- *P2c* `port_unbind_in`: `find_key` and `binding(at).obj` (one take) -> `remove_binding` (later takes). Another unbind or `end_bindings_made_through` between: the slot is gone or reused (`remove_binding` on a freed slot). (a) find and remove in one take of the port, taking the object's lock in the order (`OBJ` ascending `ObjId`); (b) the slot's generation.
- *P2d* `port_rearm_in`: `find_key` (take 1) -> `tell_bound` with a closure that checks `b.key == key && b.obj == obj` (take 2): the code already **rechecks the key and object** (b) and its comment says the binding "is still in its slot: bindings are made and ended only on the full path, under `OBJ0`"; the `debug_assert` that follows would fire under concurrency. Fix: delete the assertion, treat "not found" as the call that came before the end (c).
- *P2e* `prune_port`: head of the dead chain (take 1) -> `bound_remove` (take 2) -> `dead_unlink`, `list_remove`, `free_slot` (take 3): "the dead chain changes only at its head and by this full path". Two harts pruning the same port both see the same head; the loop's `debug_assert!(false, "prune_port: the dead binding it looked at left the chain")` fires. (a) one pruner per port (the port's lock); (b) the binding's `dead` flag and slot generation rechecked at take 3 (the code rechecks `dead && obj == obj` already).
- *P2f* `bind_add`: `prune_port` -> `meter_try_add(BINDING_COST)` (atomic) -> `port_bind_made` -> on refusal `meter_sub`: the meter is atomic and refunded on every refusal (**held by the atomic**).
- *P2g* `bind_checks`: `table.get(port)`, `table.get(object)`, `port_of`, `with_obj(oe.obj, is port)` -> `bind_add`: the object may be destroyed between (another hart closes its last handle on the hot path): `bound_add` "joins nothing" for a dead object, the port's `take_slot` already charged: the charge is a binding with no object, ended by the dead chain. (c) tolerated as today (the dead chain prunes it); the caller's `HT` keeps the *handle* alive (the table's entry holds a reference), so the object cannot be destroyed while `HT` is held and the handle in it.

**P3. The graveyard and its twin: `drain_dead` -> `recycle`.** `cleanup_dead_held` (C6): `drain_dead` swaps K3 and K4 and hands out the dead vector, leaving **K4 without capacity until `recycle`**; `bury` (C7) runs for each, then `recycle(dead)` returns the vector. State: K3, K4, and the capacity invariant behind KT9 (burying never allocates: "the graveyard holds at least one place per live object"). Between: a second cleaner on another hart (`cleanup_dead` is per thread, "every thread may clean") drains while the first holds the vector: it swaps in the empty twin as the graveyard; a later `bury` then finds no capacity, `try_reserve(1)` allocates under the lock (class R in a class-N place) or the cleanup of that object is lost (a leak: `bury` drops it when the reserve fails). Under `OBJ0` the two cleaners interleave only at section boundaries, and `recycle` repairs it by capacity; without `OBJ0` the swap and the push race. Candidates: (a) one take of a graveyard lock for push, swap and recycle (and then no hot lock if burying is not on the hot path: the hot path destroys only kinds that need no cleanup); (c) a per-hart graveyard (each hart drains its own, interrupts off), with the idle drain for a thread that migrated.

**P4. `CLEANUP_HINT`: computed at a section end -> read at `notify`.** C1 stores `cleanup_due(s)` (reads K3, U8, K20, U11) after its own changes; C3/C4 load it with no lock. Between: another hart's section buries an object and stores `true`, then this hart's earlier-computed `false` is stored after it (the two stores are ordered by `OBJ0` today). A cleanup is delayed until the next section end of any hart (there is no timeout). Candidates: (b) the hint is a count or a sequence that each burier increments and the cleaner decrements (no overwrite); (a) the hint becomes `K3.len() + ...` kept in an atomic updated where the list changes.

**P5. Credits: `settle` (drain) -> charge.** `Quota::objects_with` (every charging full-path call): `settle_then` (owed count check, `drain_credits` which sets `credits_owed` to 0, then applies the credits under one `JOBS` take) -> `reserve_for` -> `charge_objects` (a later `JOBS` take). Another hart's destruction (`push_credit`, `credits_owed.fetch_add`) between the drain and the charge makes the job look full (QUOTA) while room is owed; and **`drain_credits`'s `credits_owed.store(0)` then the drain race with a push** (a count lost). The hot path's rule "a charge refused while credits are owed goes to the full path" assumes the count is exact. Candidates: (a) credits applied by the destroyer to the job directly (`JOBS` atomic counters, SCHED-SMP-SPEC amendment 2026-12-06 (e): `JOBS` is deleted in the end state, "a job's usage is atomic counters charged along its ancestors with a per-hart stock"), then K5 disappears; (c) on QUOTA, re-settle once and retry; (b) the mirror becomes the length of a list whose pop and push are in one lock (a count is derived, never stored).

**P6. The destroyed-peer logs: the invariant `armed` / log capacity, and take -> check.** `close_watch_reserve` makes room for one more entry (`try_reserve(armed + 1)`, `armed += 1`) when a watch is armed; `peer_gone` pushes only `if log.len() < log.capacity()` else sets `overflow`; `watch_ended` decrements `armed`; `closed_take` pops. Step 1 (arm: reserve, then the caller arms the watch on its object in the same section) and step 2 (the peer destroyed, `release_step`) are on different harts and relied on `OBJ0` for `armed`/`capacity` to move together; and the owner's step: `closed_take` -> `closed_channel_of` / `is_alive` (the owner "checks": the watched object may itself be gone). Candidates: (a) log, `armed` and `overflow` under one lock of the owner (the pager table's, the job's) with `peer_gone` pushing under it (it already runs in the destroying take, under `OBJ` of the peer): a lock per owner, instances: one per pager table / job tree: needs care for (e): `peer_gone` runs on destruction of watched ends (per lifecycle, not hot); (b) the log is an intrusive list through the cell (`Aux`), no capacity, `overflow` unneeded; the owner's check stays (c).

**P7. The registry's notify answer: what a section collected -> what its end takes.** Every `&mut Registry` mutation writes `obs.ans` (K22) through `view()`; `collect_wakes` (C1) `take_notify`s it at the **outermost end of whichever hart's section ends next**, and the wakes are delivered after `unlock`. Under `OBJ0` the answer holds only the ending section's wakes. With no `OBJ0`, K22's `ans` shared by all harts' cold paths would carry another hart's section's wakes (delivered by the wrong hart: the hand-off flag `wake_sync` and `baton` are per answer), and `take_notify`/`recycle_notify`'s spare pool (`spares`, at most `SPARES` outstanding, `>= harts + 1`) is a shared pool. Also **P7b**: the spare taken at section N is recycled at the **same hart's section N+1**, `recycle_notify` refitting it for threads and ports admitted meanwhile. Candidates: (c) per-hart (per-section) answer, no lock: the hot calls and the interrupt path already bring their own `Answer` (`take_answer`, `irq_ans`); the cold path would bring one the same way, with `Answer::own` room made at the call's R point; (a) K22 under its own lock only if the answer is not per hart (then it is a lock with one instance on every cold section end: forbidden by (e)).

**P8. The release list: `release_step` takes `work` out, and `owed()` decides across sections.** `release_step` does `mem::take(&mut self.work)`, works on the local vec (destroying objects pushes more references onto it), and puts it back as `self.work = work`; `release_bounded` pushes onto `self.work` first. Between the take and the put-back another hart's `release_bounded` pushes onto the **empty** `self.work` (or allocates for it, `try_reserve`) and the put-back overwrites that push: **a reference is lost** (a leak: `leaks` K26 is not counted). The loops `while locked_state(|s| !s.objs.release_step(UNITS))` (A2, B1) and `owed() == 0` (A2's settle, D1, D2's predicate) read a **global** "anything owed" that another hart's close adds to, so a call may pay for another hart's chain or end its loop early. Candidates: (a) a lock of the list (instances: one: a per-event path; forbidden on a hot path: closes are hot: **but** the hot close hands over only what it cannot destroy (`Answer::release`), so the list is reached by the cold remainder, per event, not per call); (c) per-caller owed list (`Answer::release` is already per call): the caller pays its own references and a global list remains only for the collector's frees; the K8 push/pop moves into the caller's context.

**P9. The settle block of `handle_close`: `owed() == 0` -> reap -> `owed() == 0` -> `notify`, in one section; then, if not settled, loops of separate sections.** A2's `settled` block runs `any_state(owed()==0 && reap_closed_job_channels && owed()==0)` then `notify()`. The "nothing left owed" test is again K8's global state (P8) and the `reap` takes K20's `CLOSE_JOB_EXC` log (P6). Candidates: as P6 and P8.

**P10. A creating call's refusal: `note_short` -> `take_short` -> `room_step`, and the thread's `room_waits`.** `dispatch` (A1) does `clear_short` at the start of every creating call; `create_room` / `objects_with` `note_short` on a refusal; `room_decide` `take_short` and `room_step`, in the same section; `room_restart` (A3) reads `room_waits[tid].wait` in a **later** section. K25 `short` is one flag for the machine: with another hart's creating call between the first call's note and its take, the first call's refusal is cleared or consumed by the other (a spurious "wait for a pass" or a missed one). `room_waits` is keyed by thread (U5) and touched only by its own thread: (a) move it into the thread's record (U4), no lock. Candidate for K25: (c) a per-call context bit (the `Quota`'s own, passed through `objects_with`), not a registry flag. `room_step` also reads K26 (`ended_at`, `last_freed`, `unfinished`: the pass's results) in the deciding section: (b) a pass number read once.

**P11. The collector's trigger and its priority lift: read `overdue` -> `lift_in_section` -> the collector's own lowering.** `collector::triggers` (A1) decides `lift` from K2 and K26 (`lift_for`) and calls `lift_in_section`: `BOOSTED.swap(true)` then `thread::set_priority(tid, BOOST_PRIO)`. D2, in its own section, reads `lift_wanted` and, if false, `BOOSTED.swap(false)` then `set_priority(COLLECTOR_PRIO)`. The code's comment: "Called in the section that read it (the flag and the priority change are one step against the collector's own lowering, which is made in its sections)". Without `OBJ0`: swap(true), swap(false), set(base), set(boost) leaves `BOOSTED == false` with the boosted priority (the collector stays lifted, drift). Candidates: (a) both under the `Collector` lock (a creating call "short of room" takes it already, exception 2 of (e); a per-call lift is on every call that triggers: forbidden to take it on every call, so the lift must be asked for with an atomic and the priority set by the collector thread itself: (b) a desired-priority word the collector applies when it runs); (c) tolerate: the priority is a hint reset at the pass end.

**P12. The collector's sleep: the predicate (`wanted`, `sweep_active`, `owed`) -> the registration and sleep.** D2's `wait_deadline_private` -> `bkl::ensure` runs `ready` (reads K21, `phase`, K8) and the sleep in one `OBJ0` hold; every setter of `wanted` sets it under that lock and wakes after (`collector.rs` comment: "when the object domain leaves the big lock, `obj-split`, the thread moves to the prepare-first form"). Candidates: (b) the thread prepares to block first, then reads atomics (K21's mirror `hint_wanted`, `phase`, and an atomic mirror of `owed`, which does not exist yet): the pattern of `wait_deadline_futex_quiet` (the code has the form); (a) none needed.

**P13. A wait: the predicate -> the registration -> the sleep.** `wait_deadline_registered` (B5), under one `bkl::ensure` hold: `suspend_blocks`, `cow_sync`, `ready()` (e.g. `signals_now`), `prepare_block_on`, `register()` (`obs_register`: one take of the object's `OBJ` that rechecks the predicate and returns `Registered::Met`), `sleep_until_on`. The comment "under the big lock nothing can interleave". The registration's own recheck under the list's lock covers the object's predicate (b); what the lock still orders is the **thread's own state** (`killed_now`, `interrupted_now`, `U4` flags read by `ready`), and the admission (`obs_rec`). Candidates: (b) the futex form: prepare, then `ready` on atomics and the object under its own lock, with `Met` handling the race (the code has both parts); the checks of the thread's own flags become per-thread atomics read after `prepare_block_on`.

**P14. Observer admission: the check -> `obs_admit` -> `set_obs_rec`.** `admit_caller` (B4), one section: `obs_rec_of(me)` (K22 `idx`) -> `obs_admit` (reserves `idx`, `free`, the answers' room (`refit`: every spare), `baton`, takes a record `used`/`free`, `recs.set`) -> `thread::set_obs_rec(me, rec)` (the scheduler's record, `TT`). State: K22's `idx`, `free`, `used`, the registry's answer and spares, `Shared::recs`, the thread's cached record. `obs_retire` (thread end, E7, LA6) is the mirror. The structure is shared by every thread (`idx: FMap<Tid,u32>`, `free`, the spares refit for the number of admitted threads and ports). With no `OBJ0` two harts admit at once. Candidates: (a) a lock of admission (per lifecycle: the first blocking call of a thread; **not hot**: `admit_caller` is skipped when `obs_rec_of(me)` is cached, and hot waits read the cached record); (c) the record index kept only in the thread's own record (`thread::obs_rec`) and the table `recs` as a slot pool with the per-hart cache of `klock::slotpool`; the `refit` of spares (P7) disappears with per-hart answers.

**P15. Creation: `create_room`/`admit` -> `reserve_for` (`stash`) -> `charge_objects` -> `create_charged`.** `ipc::create_room` (`table.room()`, `reg.admit(n)`, `table.reserve(n)`), `Quota::objects_with` (`settle`, `reserve_for(n)`: `reserve_tables`, `stash_slots` = at least `promised + n` vacant slots in K1, `charge_objects`), then `create_charged` (`stash.pop()`, `live += 1`, koid, `tracked.insert_reserved`). The code states "the full path (this, then `create_charged`, under `OBJ0`, one call at a time) stays exact while lock-free creations run", by `CREATE_SLACK`: the full path is exact because it is one at a time. Two full-path creations at once (no `OBJ0`) both pass `admit` and `reserve_for` against `stash.len() >= promised + n` and then both pop: the second finds `stash` short and `create_charged`'s `expect("a slot for the object")` or an allocating `take_free`. K1 is a registry-wide vector. Candidates: (a) `stash` becomes per hart (per call) so each creating call owns its slots; the slot cells' per-hart caches (`klock::slotpool`, OSP5) are exactly this (the stash is a second layer in front of it); (b) the admission against `live`/`cap` is the atomic `admit_live` the hot path already uses, so the full path adopts it (`CREATE_SLACK` then protects nothing the full path needs).

**P16. `memory_pressure_create`: the level read -> the object made -> the level synced.** `pressure_shown()` (a `JOBS` take: the ledger's copy) -> `pressure_object_create_in` (`create_charged`, `tracked.insert`) in one section A5; `sync_pressure_signals` (C1) walks `tracked_next(PRESSURE_KEY, after)` one object per take when `PRESSURE.level() != PRESSURE.shown()` and sets `cell.set_shown(level)` **after** the walk. A pressure object made by another hart after the walk has passed its key but whose level was read before the level moved keeps a stale level until the next change; `sync_pressure_signals`'s cursor `after` skips an insert with a smaller key. And **two harts**: both see `level != shown`, both walk, both `set_shown`. Candidates: (a) object creation and the walk under the tracked list's lock (per lifecycle and per level change: not hot); (b) the object's `level` is stamped with the cell's level word at creation and re-synced if `shown` moved during the call.

**P17. `timer_cancel` / `timer_take` / CPU `timer_set`: the timer's body -> the CPU list.** `timer_with_settled`: one take of the timer's `OBJ` (the body: `cancel`/`take_on`, its signal and observers, returns `cpu_wait()`), then `reg.timers.cpu_sync(obj, w)` (K19's CPU list: **a second structure**, `OBJ0`-guarded). `cpu_tick` (F2) pops due entries from the CPU list then raises each under its `OBJ` and `cpu_sync`s. Between the body change and the list sync the list is stale; expiry then reaches a body whose arming generation moved: `raise_cpu(p.gen, ...)` "raises nothing" (TM1): **tolerated (c) by the generation**. `timers_audit` needs quiescence. Candidate home: K19's CPU list under its own lock `CPUTIMERS` (instances: one; reached by CPU-clock timers only: not hot; **A1's `timer_set` on a CPU clock is an admin-class call**, per SCHED-SMP-SPEC the list is "not a hot path").

**P18. `object_get_info`: `read_cpu` -> `build`.** A5, one section but two steps by design: `machine.read_cpu` (reads `procs`, `live_tids`, the threads' CPU times and the scheduler's state) "before the memory lock: AB6", then `build` (reads the object, `procs` again for `live`, the job's ledger readings, `thread_cpu_ns` from the list). For PROCESS the answer sums the ended-threads' time kept in the **object** (written when a thread ends) and the live threads' list: a thread that ends between the two steps is counted twice or not at all (its time moves from the live list to the object's total). The owner of the fields is LA6 (`live_tids`, the thread's CPU). Candidates: (b) the object's ended-time and a per-process generation read in both steps and the read repeated on change; (c) tolerated as a statistic (state this in `SYSCALLS.md`: **open (O3)**: is a torn CPU sum acceptable for `object_get_info`?).

**P19. Process record and `HT` validity.** `TableLocks::hold(procs, pid)` takes the `HtHold` through `unsafe { p.handles.hold() }` with the SAFETY comment "a record leaves the process table only in the teardown (`lifecycle`) and in `undo_publish`, both under the object lock, which the call that takes these holds keeps". A1 (every non-`reads_handles_only` call, A4's `commit_deferred`, A5, B3) rely on the record staying put while the call holds `OBJ0`. Without `OBJ0` the record must be pinned by the epoch (`proc_head`/`proc_space` exist: a read section and a share) or by a reference count. Owner: LA6 (the process table); listed here because every LA3 call is a user.

**P20. `handle_duplicate` / `handle_replace`: rights mask -> `retain` / `remove` -> `insert`.** `kind_rights_mask_of(entry.obj)` (one take), `retain(obj)` (a take), `insert` (`shade`: K11 and the cells). For `replace`: `kind_rights_mask_of(old.obj)`, `remove(slot)`, `handle_gone` (note, P1), `insert`. **Held by `HT`**: the entry in the table holds a reference, and closing, replacing or transferring the handle takes the same `HT`; the object cannot be destroyed between the steps (the code's `retain` returns false only "cannot happen"). The one live part is `shade` into K11 (`mark_work.push` when a sweep is `Marking` or `Freeing`): P21.

**P21. `shade` -> `mark_work` (the sweep's work list), and the barrier's mark word.** `Registry::shade` (every `HandleTable::insert` and `remove_for_transfer`): `phase()` read; for `Marking`/`Freeing` the mark word set (`set_mark`, an atomic in the cell) and `mark_work.push(id)` (K11, a registry-wide vector). The comment on `Shared`'s in-flight handles: "the kernel runs the take-out and the insert in one section with respect to the start of a pass (today: under `OBJ0`; with no `OBJ0`, inside an epoch pin that the pass's start waits out)". `sweep_start`'s `sweep_grace` already waits for the pins (D2). Candidate: the grey path (`Shared::shade`: `greys` counter and the cells' marks, atomics) for every barrier user, the collector scans for greys (it exists); `mark_work` then belongs to the marker alone (K11-K17 under the `Collector` lock). The pair is (b): the mark word is a compare-and-swap (`blacken`).

**P22. The sweep's roots: `sweep_slice` over `procs` across sections.** D2: `root_scan_next`/`root_cursor` kept between units; "a process made meanwhile is shaded too (its handles are shaded as made anyway), one that has gone is skipped": **(c) already** by design. The `procs.range(root_scan_next..)` read needs the process table's reader protocol (LA6), and `q.handles.with_table(|t| ... objects_in)` runs under the table's `HT` (K11-K17 are written under `OBJ0`).

**P23. `finish_full`: the hot step -> the full-path remainder.** B1: the hot call removed a handle (`HT`, a pin) and handed `Answer::gone` and `Answer::release` to the full path, which runs later in sections of its own (`absorb_gone` + `release_bounded`; a loop of `release_step`; the reap; `notify`; `cow_sync`). "The handle is already gone, so the close is never made twice." Between: the object lives with the reference the answer holds; its bindings stay until `end_bindings_made_through` (P1); a process kill between them is harmless. **(c) tolerated by construction.** The fix plan needs the answer's `release` list (K8's per-call form, P8) to stay per call.

**P24. `finish_read`: claim -> copy -> commit.** A4: the hot or full read takes the message (held: `HeldRead`, its bytes out, every other read skips it) or claims the stream bytes; the copy runs with no `OBJ0`; the commit (a section) takes what was copied (`Committed::Moved` when another read took the socket bytes: the read starts again). **Held by the object** (the held state is in the end's cell), not by `OBJ0`. Listed because K11's `insert` of moved handles and K7's `handle_gone` happen in the commit section.

**P25. `debug_write`: the handle check -> the copy -> the tally.** A7: `debug_write_check` (the debug resource with WRITE: a take of the handle and the object), the copy and the print with no lock, `tally_verdicts` (`U18`, `U19`: read-modify-write of plain `u32`s). The handle may be closed between: harmless (c). `pass`/`fail` need an atomic or a lock when `OBJ0` goes: (c) per-hart counters summed at the end-of-suite read (G3), or atomics (a single-instance lock on a path every printing program takes is forbidden by (e)).

**P26. `debug_stat`: the handle check -> the counter, and `327`.** A6: for selectors 230, 164, 300 and 347-350 the check and the read are in different sections (`lock_stat_call` reads before it checks, "so the reading does not count its own check's take"); harmless (c). **`327`** (test kernels, `collector_stat`): `a[2] >= live + promised` -> `set_caps(a[2], ipc)`: a check-then-act on atomics (another creation between leaves `cap < live`); (a) the cap set by a compare-and-swap on `live`; test kernels only (`cfg(not(release))`).

The fields that **depend on one another**, to be given homes together: K3 with K4 (the twin); K5 with `Shared::credits_owed` and the job's usage; K7 with the objects' `watchers` and the ports' lists (P1); K8 with `leaks` K26 and `Shared::list_room` (the room invariant: every list's capacity covers every live object); K20's `log` with `armed` and `overflow`; K21 with K26 (`began_at` and the rest) and `Shared::events` (the pass protocol: `garbage_possible`, `ask_and_lift`, `pass_ended`); K11-K17 with `Shared::phase`/`epoch`/`greys`; K22's `idx` with `free`, `used`, `Shared::recs` and `obs: ObsCounters`; K19's CPU list with every timer's `cpu_wait` (P17); K1 with `promised`, `live` and `cap` (P15).

## 4. Other locks under `OBJ0`

Classes are `klock::Class`. "none" means only `OBJ0` and the cells' `OBJ` (taken for one lookup, ascending). `HEAP`, the heap's magazine path and `UART` (console writes) are reachable from every site by an allocation or a log line and are not repeated.

| Site | Classes taken inside the section |
|---|---|
| A1 `dispatch` | `HT` (caller's table: not for `reads_handles_only`: `object_signals`, `timer_cancel`, `timer_take`; the lookups take none: an epoch pin); `OBJ` (cells, per take; `PORTQ` for ports); `JOBS` (`lazy_jobs`: each charge, credit, `settle` alone: `socket_create`, `port_*`, creates); `TIMERQ` (`timer_cancel`, `timer_take`, creates of timers); the scheduler (`timer_env`, `TT`/`RQ` for CPU-clock timers, `set_priority` in `lift_in_section` under the section); `AS` and `VMOSTORE`/`FRAME`/`VMO` for the `ksys_section` calls that copy (hot fall-backs of reads, writes, `timer_set`'s record read) |
| A2 `object_call` | the same as A1; `JOBS` (`kmem::lazy_jobs`, reap); `HT` is not held in the settle block |
| A3 `room_restart` | none beyond the cells; `collector::help` takes `Collector` (D3) |
| A4 `finish_read` | `HT` (`TableLocks::one`), `AS`, the memory locks (`Session::call`), `OBJ`, `JOBS` |
| A5 `process_table_call` | `HT` (`TableLocks::of_call`); `AS` (`AsLocks::of_call`: `object_get_info`, `object_set_name` take the caller's); `VMOSTORE`, family `VMO`, `JOBS`, `FRAME` (the VMO topic, VMO names, the JOB topic's ledger); `OBJ`; `TT` (thread names, CPU, scheduling: `thread::cpu_ns`, `user_name`, `set_thread_name` after the section) |
| A6 `debug_stat_call` | `OBJ`; per selector: `JOBS`, `FRAME`, `PALLOC`, `HEAP`, `KPT`, `VMOSTORE` (the memory stats; 230's frame ledger audit takes `VMOSTORE`, `JOBS`, `KPT`, `FRAME`, `HEAP`), `AS` (164), the scheduler's locks (wake stats) |
| A7 `debug_write_*` | `OBJ`; then none (the copy takes `AS` and the memory locks **after** `OBJ0` is let go; the print takes `UART`) |
| A8 `settle_handle_table` | `HT` (`with_table_mut`: goes by it when held), `JOBS` |
| B1 `finish_full` | `OBJ`, `JOBS` (release credit, reap), `HT` none |
| B2-B4 `waits.rs` | `HT` (`TableLocks::one` in `in_process_mem`, `call_reply`), `AS` (`AsLocks::one`), memory locks (`Session::call`), `OBJ`, `PORTQ`, `JOBS`, `PI` and `TT` (`pi_call_begin`, `pi_call_end`, `set_obs_rec`, `sleep_until_on`: `RQ`) |
| B5 `wait_deadline_registered` | `RQ` (`prepare_block_on`, `sleep_until_on`), `TT` (`set_obs_rec`), `OBJ` (the registration); `reschedule` releases `OBJ0` (`release_all_quiet`) and takes it back (`reacquire`) |
| C1 `collect_wakes` | `OBJ` (settle of pressure objects, `end_bindings_made_through`), `PORTQ`, `JOBS` (`lazy_jobs` for the credits of ended bindings), the scheduler (`collector::level_moved_objs` -> `lift_in_section` -> `set_priority`: `TT`, `RQ`) |
| C2 `wakes_owed` | none |
| C3-C6 `notify_held`, `cleanup_dead_held` | `OBJ`; `Session::call` (the memory locks: `VMOSTORE`, `VMO`, `JOBS`, `FRAME`) in `reap_closed_channels`; `HEAP`, `JOBS` in `heap::service` (after the section, with no `OBJ0` in the `notify_with` fast path) |
| C7 `bury` | `VMOSTORE`/`VMO`/`FRAME`/`JOBS` (`release_vmo`: LA5), `JOBS` (`kmem::jobs().jobs().release` for a Job and an IoDomain), **`IOMMU`** (`iommu::closed`, `vector_closed`: LA4), **`AIA`** (`aia::release` for a wired interrupt's route: LA4), `HT` none, `AS` and the cell's attention (`request_kill`, LA6), `PI`/`TT` through `wake_ids` (which lets `OBJ0` go: `bkl::released`) |
| C8 | none beyond `OBJ`; `teardown(pid)` takes every lock LA6 lists |
| D1-D3 collector | **`Collector`** (`PASS`, taken under `OBJ0`: the order is `OBJ0` < `Collector` < `HT`, `OBJ`); then `HT` (`handles.with_table` in `sweep_slice`), `OBJ`, `PORTQ`, `JOBS` (credits); `RQ` and `TT` (`set_priority`, `wake_id` through `kick`, after the section) |
| E1-E15 | `OBJ`, `JOBS` (`lazy_jobs`), the VMO store (E5, E14), the memory allocator (`vmo_with_bytes`); no `HT` (the kernel's table is not an `HtCell`) |
| F1-F3 | `TIMERQ` (`pop`, `carry`), `OBJ`, `RQ` (`send_ipi`, `raise_cpu_hit`), `Collector` none |

(`SLOTLIST`, `SLOTGROW`, `ENTROPY`, `PALLOC` are reached only inside the allocator's refills and need no row.)

## 5. Candidate homes

Each candidate is a **proposal for the fix plan to accept or reject**; none is chosen here. The rule of SCHED-SMP-SPEC amendment 2026-12-06 (e): **no lock with one instance on a hot path**; the exceptions are a refill or drain at most once per batch, a background thread's own state (and a creating call that helps only when short of room), a lock per hardware unit, and administrative calls. "Frequency" below is the class of section 2. Where the field's access is hot-class (per call or per event on a path a program's steady-state work reaches), a candidate with one lock instance is **not offered**.

| Field | Candidate 1 | Candidate 2 | Paths taking it, how often | Pairs closed or left |
|---|---|---|---|---|
| K1 `stash` | per-hart (per-call) slots: drop the registry vector and let `create_charged` take from the hart's cache of free slots (`klock::slotpool`, no lock, refill per batch under `SLOTLIST` = exception 1) with the admission by `Shared::admit_live` | keep the stash in the creating call's context (a small array in `Quota`) | every creating call (per lifecycle), no lock | closes P15; leaves the room invariant `list_room` (K3, K4, K5, K8, K11) to be stated per list |
| K2 `threshold`, K21 `wanted`, K26 pass protocol | atomics (the mirrors `hint_threshold` and `hint_wanted` already exist): the collector's `Pass` lock holds the rest | the protocol words under the `Collector` lock (the pass protocol is a background thread's own state: exception 2) with callers asking by an atomic and not taking it | triggers: per call (read of an atomic), background (writes) | closes P11 (b), P12; leaves `room_step`'s read of the pass results (P10) |
| K3 `graveyard`, K4 `spare` | per-hart lists, drained by the same hart's cleanup (interrupts off, no lock), plus a drain of a hart's list by an idle or admin step for a migrated thread | one lock `GRAVE` (instances: one) taken only to push a destroyed object of a cleanup-needing kind and to swap: **per event of those kinds (VMO, process, job, io-domain, exception, pager, interrupt: per lifecycle), not hot** (the hot close destroys only kinds that need no cleanup: `hot_ok`), with `has_dead` an atomic count; offered only if the census shows the kinds are not on a hot path | the destroying sections (per lifecycle), the cleaner (per call: an atomic read) | closes P3, P4 (the count is the hint) |
| K5 `credits` | delete the list: apply the credit to the job when the object is destroyed (`JOBS` as atomic counters per job along ancestors with a per-hart stock: the end state of the amendment); `Shared::credits_owed` goes | a per-hart credit list flushed at the section end (no lock), drained by `settle` of the same hart | destroyer (per event), charging call (per call: no read) | closes P5 |
| K7 `gone` | in the object's `OBJ` take of the removal: end the bindings made through the handle there (no list), or note them in the removing call's own answer (`Answer::gone`, the hot path's form) and end them in that call's tail | per-hart list taken by that hart's section end | handle removals with bindings (per event), the section end (per call: a per-hart read) | closes P1; K7 and the object's `watchers`, `binds` together |
| K8 `work`, K9, K10 | per-call owed list (the caller's `Answer::release` form), paid by the caller; the collector's frees on the `Collector` lock's own list | a lock `RELEASE` (instances: one) for the cold remainder only if the hot close hands over rarely; **not offered** if census (LA1/LA7) shows `handle_close` fall-back is hot | closes (per event), the collector | closes P8, P9 |
| K11-K17 sweep state | the `Collector` lock (background thread's own state), writers by the barrier use the cells' mark words and `greys` atomics only | none | collector (background), the barrier (per call during a sweep: atomics) | closes P21 (b), leaves P22 for LA6's table |
| K18 `tracked` (jobs, pressure objects) | an ordered list under its own lock `TRACKED` (instances: one): taken by `job_create`, `memory_pressure_create`, destruction of those two kinds (per lifecycle), and the walks: `sync_job_signals` (per process create/teardown: per lifecycle), `sync_pressure_signals` (**only when the level moved**: background) | the job objects hang off the job tree (LA6: per-job locks, parent before child, SCHED-SMP-SPEC amendment (e)); pressure objects in their own list under the pressure cell | as stated | closes P16 (a); leaves the order `TRACKED` after `OBJ`? **open (O4)** |
| K19 `timers` (CPU list) | its own lock `CPUTIMERS` (instances: one), reached only by CPU-clock timer calls (admin class: "only a CPU-clock `timer_set`, `take` or `cancel`") and the CPU tick (F2, background) | per-hart CPU lists, as the monotonic queues are | `timer_set`/`take`/`cancel` on CPU clocks (rare), F2, F3 | closes P17 by the arming generation (c) as today |
| K20 `closed[]` | per owner: the pager table (LA5) and the job tree (LA6) each hold their own log under their own lock, `peer_gone` pushing under it | an intrusive list through the destroyed object's cell (`Aux`, no capacity, no `armed`), with the owner's check (c) | destruction of a watched end (per lifecycle), the reapers (per call: a per-owner atomic hint replaces `closed_pending` in `cleanup_due`) | closes P6 |
| K22 `obs` (`ans`, `spares`, `idx`, `free`, `used`) | `ans`: a per-hart (per-section) `Answer`, as the hot calls and `irq_ans` have; `spares` disappear; `idx`/`free`/`used`: the thread's own record carries its observer record, `recs` a slot pool with per-hart caches | `idx`, `free`, `used` under an admission lock (instances: one): taken only by a thread's first blocking call and its end (per lifecycle), the cached `obs_rec` skips it on every wait | all cold sections (per call: no lock), admission (per lifecycle) | closes P7, P14 |
| K23 `Shared` | stays atomics | — | every call | none |
| K24 cells | stay under their `OBJ`/`PORTQ` | — | every call | P2 closed by taking the port's `PORTQ` for each pair, or (b) generation checks |
| K25 `short` | a bit in the creating call's `Quota` (per call, no sharing) | a per-hart flag | creating calls | closes P10 (the flag part) |
| U1 `ktable` | an `HtCell` of its own (class `HT`, one instance: the kernel's table is touched by kernel threads, boot, teardown and the exception/pager paths, not by a program's steady-state call; per lifecycle) | per owner: each process's `kernel_end`, `exc_channel` and each pager's end move into their object or record (as OSP5 item 4 did for pager ends); `ktable` shrinks to the roots and boot | E, LA5/LA6 paths | needs the sweep's `roots` read (D2) to take it |
| U2 `procs` | LA6's: the process table read under an epoch with per-shard writer locks (the amendment's end state; `proc_head`, `proc_space` exist) | — | every call (read: no lock) | P19 |
| U3 `threads`, U4 `UThread` | thread-owned fields into the thread's own record (`TT` shard, LA6); `call`, `cleaning`, `interrupt` are per thread | — | per call (read) | P10 (`room_waits` too, U5) |
| U5 `room_waits` | the thread's record | — | creating calls refused | P10 |
| U8-U10 deferred teardown state | LA6's (the cleaner's own list: a lock of the background cleaner: exception 2 only if it is a thread's own state; otherwise per-lifecycle lock) | — | per lifecycle | |
| U11 `pagers`, U12 `swap` | LA5's per-pager lock | — | `cleanup_due`'s `has_woken` becomes an atomic hint | |
| U14 `backstops`, U6 `dtb_vmo`, U15 `irq_owners` | read-only after boot: plain statics (no lock) | — | per call (read) | none |
| U16-U17 sweep cursors | the `Collector` lock | — | background | P22 |
| U18-U19 `pass`, `fail` | per-hart counters summed at read, or atomics | — | `debug_write` of a verdict line (per call of a printing program) | P25 |
| `CLEANUP_HINT` | an atomic count (P4) | — | per call (read) | P4 |
| the hart's `wakes` cell | stays per hart | — | — | P7 |

**What can stay under a lock of its own and not be a hot-path lock (the argument for each "lock with one instance" above):** K3/K4 (kinds that need cleanup are not
destroyed on the hot path), K18 (jobs and pressure objects are made per lifecycle; the pressure walk runs only when the level moved), K19's CPU list (CPU-clock
timers are an admin class), the admission of K22 (per thread lifecycle), K8's cold remainder (a close hands over only what the hot path cannot destroy). If the
census (LA1, LA7) shows any of these on a hot path, the per-hart or per-object candidate is the one, not the single lock.

## 6. Open questions

- **O1.** Who owns the boot, test and diagnostic sites G1-G12 and the kernel boot self-tests (`smp_tests.rs`, `user_tests.rs`, `selftest.rs`, `sched_tests.rs`)? LA0's table assigns calls, not these helpers. This record lists them and analyses none.
- **O2.** `Registry::short` (K25): `note_short` is called from `ipc::create_room` and `Quota::objects_with` (both take the registry by reference on the full path). I did not trace whether a hot creation's refusal (`HotError::Full`, which falls back) can ever set it first; confirm before moving the flag.
- **O3.** `object_get_info` PROCESS and THREAD topics (P18): is a torn CPU-time sum (a thread ending between the live list and the object's ended total) acceptable, or must the topic be exact? The answer decides (b) or (c). `SYSCALLS.md` was not read for it.
- **O4.** The order for a `TRACKED` lock (K18): it is taken inside `create_charged` (under `OBJ0` today, before the slot's `OBJ`) and by `untrack` in `release_step` (after the object's take): the code reaches it in both orders relative to the cells. Is the intended place a leaf after `OBJ`, or a field of the job tree?
- **O5.** The census says which of the sites above are taken per call: this record does not know how often `handle_close`'s fall-back to A2 and B1, `cleanup_due`'s section-end reads, or the collector's `ask_and_lift` run. Candidates that rest on "not hot" (section 5, last paragraph) wait for the census.
- **O6.** Whether `wait_deadline_registered`'s `bkl::ensure` (B5) is LA3's or LA6's: its callers are LA3's waits (B2-B4, E7) and LA6's (`lifecycle.rs`) and LA5's (`pager_wait`, `fence::wait`, through `wait_deadline_private`). It is listed here once and counted here.
- **O7.** `epoch_safe_point` (`with_state` ends with it): it reclaims slots and blocks two epochs old under the lock; with no `OBJ0` it is a per-hart step that needs no lock. Not inventoried as a field; confirm it needs no registry field (it calls `kdomain::reclaim_slots` and the slot sink `give_free`).
- **O8.** The ktable's slots (`HandleTable::new(b.objects)`): the sizing is the object backstop, and `ktable.insert` reads `Registry::shade` (K11). Whether the kernel's own table needs the epoch-published slot cells (`publish_set`) the processes' tables have is not decided by the code I read: **open**.
