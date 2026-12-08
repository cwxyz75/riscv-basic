# OBJ0 inventory: lifecycle, threads, futexes and the trap paths (LA6)

Written 2026-12-08 for the lock-audit epic (umbrella `work/LA0.md`, decision OD326), by reading the code on `main` (commit 7945b689): no boots, no
tests. It **describes and proposes; it chooses nothing.** Every fix is chosen later, by the fix plan with the owner. Anything the code did not
settle is marked **open** with its question (collected in section 6).

Code on `main` is described as it is: `irq::without` is still the name of the helper that takes `OBJ0` (the epic renames it `bkl::section`, and
`PROCS` is deleted by LA1; sites are named by function, so the record survives both). The sibling inventories (LA3 registry and handles, LA4
devices, LA5 memory) and the census record (LA7) are written beside this one. Where a section here belongs to another inventory it is listed in 1.4 and not
described.

Conventions: `file:function` has no line numbers. "Hold" means one outermost take of `OBJ0`. Frequency classes are LA0's: per call, per event, per
page, per lifecycle event, admin, background, boot. `U.` is `UserState`, `UT.` is `UThread` (`ksys/src/state.rs`), `P.` is `Process`
(`ksys/src/proc.rs`), `FP.` is the FP bookkeeping `FpState` (`kernel/src/arch/riscv64/fp.rs`). Lock classes are `klock::Class`.

## 0. Scope, and how the sites were counted

In scope: the 31 calls LA0 gives LA6 (`process_exit`, `process_create`, `process_self`, `process_start`, `process_kill`, `process_suspend`,
`process_resume`, `process_clone_handles`, `thread_exit`, `thread_interrupt`, `thread_spawn`, `thread_set_sched`, `thread_suspend`,
`thread_resume`, `thread_read_state`, `thread_write_state`, `process_exception_channel`, `job_exception_channel`, `exception_resume`,
`job_create`, `job_set_limits`, `job_set_sched`, `job_kill`, `futex_wait` (full path), `futex_lock_pi`, `futex_unlock_pi`, `futex_requeue`,
`system_set_placement`, `hart_set_online`, `hart_info`, `system_suspend`); the quiet `futex_wait`'s rare take; the kill, stop and interrupt probes;
teardown and the deferred teardowns; the CPU-clock timer list and the timers' migration; the trap paths' rare ways; the FP bookkeeping.

**The grep.** The entry points of LA0 (`bkl::lock`, `try_lock`, `ensure`, `in_trap`, `in_trap_uncharged`, `reacquire`, `irq::without`, `with_state`,
`any_state`, `locked_state`, `with_caller`, `with_caller_opt`; plus `with_objs`, which is `with_state` for the registry) were searched over the files
the ticket names (`kernel/src/user/{lifecycle,dying,waits,wake,timers,trap}.rs`, `kernel/src/thread.rs`, `kernel/src/smp.rs`,
`kernel/src/arch/riscv64/{fp,trap}.rs`) and over the files that hold the 31 calls' bodies (`kernel/src/user/{calls,loader,mod}.rs`), skipping
comments and definitions. `ksys/`, `kcore/` and `klock/` contain no take of `OBJ0` (they run inside the hold their caller opened). Results:

| File | take lines | LA6's | belong to LA3, LA4 or LA5 (1.4) |
|---|---|---|---|
| `user/lifecycle.rs` | 29 | 28 | 1 |
| `user/dying.rs` | 0 | 0 | 0 |
| `user/waits.rs` | 37 | 10 | 27 |
| `user/wake.rs` | 20 | 15 | 5 |
| `user/timers.rs` | 10 | 10 | 0 |
| `user/trap.rs` | 33 | 10 | 23 |
| `thread.rs` | 6 | 6 | 0 |
| `smp.rs` | 2 | 2 | 0 |
| `arch/riscv64/fp.rs` | 4 | 4 | 0 |
| `arch/riscv64/trap.rs` | 1 | 1 | 0 |
| `user/calls.rs` (only the 31 calls' functions) | 17 | 17 | 0 (35 more lines in the file are LA5's) |
| `user/loader.rs` | 6 | 6 | 0 |
| `user/mod.rs` | 18 | 10 | 8 |
| **Total** | **183** | **119** | **64** |

All 119 of LA6's lines appear in section 1 (rows A1 to H3, summed in 1.2's last paragraph); the 64 others appear in 1.4 with their owner, so the grep is fully accounted for (the other 35 lines of `calls.rs` are LA5's functions and are counted in neither column). A
single hold often contains nested `with_state` lines (a `bkl::in_trap(|| with_state(..))` is one hold on two lines); section 1 lists one row per
function and says how many lines it holds. Beyond the grep, the takes made through helpers that re-take the lock are listed in 1.3 (`release_all`
and `reacquire`, `bkl::released`, `bkl::flush_wakes`). `dying.rs` has no take: it is lock-free by design (atomics per slot).

**What the call paths share (read once).** `syscall` (`user/trap.rs`) runs `dispatch_call`: `syscall_special` (the process, thread, job and pager
calls: `process_call` in `user/calls.rs`, then `notify`), then `direct_call` (futexes, `hart_*`, `system_suspend`, `debug_*`, the waits), then
`object_call` (everything else, one `irq::without(|| dispatch(..))`). `notify` takes `OBJ0` only when `CLEANUP_HINT` says something is to clean
(`wake.rs:notify_with`). After every call, `settle_handle_table` (LA3's) takes `OBJ0` only when the table grew. The trap entry (`arch/riscv64/trap.rs`)
runs a syscall with no lock across the call (OSP7); each section takes `OBJ0` itself.

## 1. The sections

### 1.1 The 31 calls and the sections they take

"Takes" counts holds of `OBJ0` on the typical path, not the calls' loops. A "wait" is a sleep that releases `OBJ0` (the thread keeps its lock depth
on its stack, SCHED-SMP-SPEC G4) and takes it back (`reacquire`) when it resumes, so each re-evaluation of a wait's condition is one more take.

| Call | Path (rows of 1.2) | Takes on the typical path | Class |
|---|---|---|---|
| `process_exit` | `trap.rs:syscall_special` -> `lifecycle.rs:exit_process` -> `leave` (A16, C3 to C5, D) | 1 (`leave_record`) + wakes + the teardown's holds (many, in slices) | lifecycle |
| `thread_exit` | `syscall_special` -> `leave` (A16) -> teardown if last | 1, then the teardown's | lifecycle |
| `process_create` | `process_call` -> `calls.rs:process_create` (A1) | 1 (+1 `notify` if a hint) | lifecycle |
| `process_self` | `process_call` -> `process_table_call` (A12) | 1 | admin (once per process, at start) |
| `process_clone_handles` | `process_table_call` (A12) | 1 | admin |
| `process_start` | `calls.rs:process_start` (A2), then the new thread's `user_thread_main` (C1) | 1 + 4 on the new thread's first run | lifecycle |
| `process_kill` | `calls.rs:process_kill` (A3) -> `wake.rs:request_kill` (D) -> `teardown` for a Created target | 1 + 2 to 3 (`request_kill_held`, `wake_threads_of` per 16 threads) | lifecycle |
| `process_suspend`, `process_resume` | `calls.rs:process_stop` (A4), `wake_threads_of` on resume | 1 (+ 1 per 16 threads on resume) | admin |
| `thread_spawn` | `calls.rs:thread_spawn` (A5), new thread's `user_thread_main` | 1 + 4 on the new thread's first run | lifecycle |
| `thread_interrupt` | `calls.rs:thread_interrupt` (A6), `wake_id` | 1 | per event (a thread-directed wake) |
| `thread_suspend`, `thread_resume` | A7 | 1 each (+ `wake_id` after a resume) | admin (debugger and runtime stop-the-world) |
| `thread_read_state`, `thread_write_state` | `calls.rs:thread_state_call` (A8) | 1 | admin |
| `thread_set_sched` | A9 | 1 | admin |
| `job_set_sched` | `calls.rs:job_set_sched` (A10) | 1 (walks every thread: `cap_priorities`) | admin |
| `job_kill` | `calls.rs:job_kill` (A10) | 1 + 1 per victim + `request_kill`'s | admin |
| `job_create`, `job_set_limits` | `trap.rs:object_call` -> `dispatch` (A13) | 1 | admin |
| `system_set_placement` | `object_call` -> `dispatch` -> `set_placement_call` (A13) | 1 | admin |
| `process_exception_channel`, `job_exception_channel` | `process_call_rest` -> `calls.rs:exception_channel_call` (A11) | 1 | admin |
| `exception_resume` | `calls.rs:exception_resume_call` (A11) + `act_on_resolution` | 1 + 1 (`sync_suspends`) | per event (a handled fault) |
| `hart_set_online` | `trap.rs:hart_call` (A14), `thread.rs:hart_change` (A15), then the idle loop's `hart_idle_step` (C5, E) | 2 + background | admin |
| `hart_info`, `system_suspend` | `hart_call` (A14) | 1 (resource check only) | admin |
| `futex_wait` (full path) | `waits.rs:futex_wait` (B1), `thread.rs:wait_deadline_futex` (B7), `lifecycle.rs:suspend_blocks`, `killed_now`, `interrupted_now`, `take_interrupt` | 1 + 1 per wait iteration + 1 for the report (3 or more) | per call (shared futexes; any non-quiet return) |
| `futex_wait` (quiet path, rare take) | `trap.rs:futex_wait_quiet` -> `quiet_sleep` (B6) | 0, or 1 for a sleeper a requeue moved | per event (rare) |
| `futex_lock_pi` | `waits.rs:futex_lock_pi` (B2) | 2 + 1 per wait iteration | per call |
| `futex_unlock_pi` | `waits.rs:futex_unlock_pi` (B3) | 1 | per call |
| `futex_requeue` | `waits.rs:futex_requeue` (B4) | 1 | per call |

Also reached by the LA0 hot calls on a rare path, and so listed (not owned) here: `futex_wake` (shared flag: `futex_wake_full`, B5, 1 take; the
private wake takes none), `thread_yield` (none).

### 1.2 The sections (every take of `OBJ0` in LA6's scope)

Columns: **n** the take lines in the function; **paths** what reaches it; **R / W** the state read and written (field names as in section 2). `AS`,
`HT`, `JOBS` and other inner classes are in section 4, not here.

**A. The calls' own sections**

| ID | file:function | n | Paths | R / W |
|---|---|---|---|---|
| A1 | `user/calls.rs:process_create` (`process_create_in`, `create_steps`) | 1 | `process_create` | R: `P.*` of the creator, `U.procs.len()`, `U.backstops.processes`, the creator's handles, `U.clocks`. W: `U.procs` (insert), `U.as_pool` (pop), `U.asids` (alloc), `U.clocks` (alloc), the registry (a process object, the creator's handle), the job ledger, `U.objs` (SFU7 collector ask) |
| A2 | `user/calls.rs:process_start` (`process_start_locked`, `process_start_steps`, `start_in`, `start_and_spawn`, `spawn_registered`) | 1 | `process_start` | R: caller and target `P.*`, `U.backstops.user_threads`, `total_threads`, the bootstrap handle. W: target `P.state/entry/arg/start_sp/libsys`, the target's handle 1, `U.starts`, `U.next_token`, `U.threads` (insert), `P.live_tids`, `U.clocks`, `UT.initial_regs`, the scheduler (a kernel thread), the donation graph |
| A3 | `user/calls.rs:process_kill` | 1 (the kill itself is D3 and D4) | `process_kill`; `job_kill` per victim; `exception_resume` (KILL); `bury` (kill on close); `leave`'s caller | R: caller `P`, target handle, `P.live_tids`. W: none here (the mark is `request_kill_held`) |
| A4 | `user/calls.rs:process_stop` | 1 | `process_suspend`, `process_resume` | R: `P.exit_code/killed`, the process object. W: `P.stopped`, the process object's SUSPENDED bit, the process's attention word (`raise_attention`) |
| A5 | `user/calls.rs:thread_spawn` (`thread_spawn_locked`, `thread_spawn_steps`, `spawn_and_register`, `spawn_registered`) | 1 | `thread_spawn` | R: target `P.*`, `U.backstops.user_threads`, `total_threads`, `U.pagers` room, the job's policy. W: `U.threads`, `U.starts`, `U.next_token`, `P.live_tids`, `P.stacks`, `P.stack_hint`, `UT.initial_regs`, `UT.exc_room`, `UT.suspend` (a SUSPENDED spawn), `U.n_suspended`, `U.clocks`, the scheduler, the donation graph, the thread object, the collector ask |
| A6 | `user/calls.rs:thread_interrupt` | 1 | `thread_interrupt` | R: caller, thread handle, `P.live_tids`. W: `UT.interrupt`, `U.n_interrupts`, mirror `INTERRUPT_FLAGS` |
| A7 | `user/calls.rs:thread_suspend_call`, `thread_resume_call` | 1 + 1 | `thread_suspend`, `thread_resume` | R: `P.live_tids`, `UT.pid/obj`, `UT.parked`, `UT.suspend`, the scheduler's blocked flag. W: `UT.suspend`, `U.n_suspended`, mirrors `SUSPEND_STATES` and `PENDING_REGS`, the thread object's SUSPENDED bit, the process's attention word |
| A8 | `user/calls.rs:thread_state_call` (`state_write`, `state_read`, `write_general`, `write_fp_state`, `write_vec_state`) | 1 | `thread_read_state`, `thread_write_state` | R: `UT.suspend` (stopped, parked), `UT.initial_regs`, `UT.pending_regs`, the thread's saved frame (via `thread::user_frame_ptr`), `FP.threads/vthreads`. W: `UT.initial_regs`, `UT.pending_regs`, `U.n_pending_regs`, mirror `PENDING_REGS`, `FP.*` (write_fp, write_vec), `FP.fp_charge/vec_charge`, the job's kernel bytes |
| A9 | `user/calls.rs:thread_set_sched` | 1 | `thread_set_sched` | R: `P.live_tids`, `P.job`, the job's `max_prio`. W: `UT.sched_flags`, the thread's base priority (scheduler) |
| A10 | `user/calls.rs:job_set_sched`, `job_kill` (2 lines: begin and the per-victim step) | 1 + 2 | `job_set_sched`, `job_kill` | R: every `U.threads` record (`cap_priorities` walks them all), `P.job` of each, the job tree. W: the job's scheduling limits and (`job_kill`) its limits (all 0), thread priorities |
| A11 | `user/calls.rs:exception_channel_call`, `exception_resume_call`, `act_on_resolution` | 1 + 1 + 1 | `process_exception_channel`, `job_exception_channel`, `exception_resume`; `bury` (an exception object's last handle); `raise_fault` (via `deliver`, F) | R: `P.exc_channel`, `P.exit_code/killed`, `UT.exc_pending`, `UT.exc_room`, `U.next_exc`, the job's channel. W: `P.exc_channel`, `U.ktable` (the kernel end), `UT.exc_room` (for every thread of the target, `cover`), `UT.exc_pending`, `UT.suspend`, `U.next_exc`, `U.n_suspended`, mirror `SUSPEND_STATES` |
| A12 | `user/calls.rs:process_table_call` (`process_table_locked`, `table_call_machine`) | 1 | `process_self`, `process_clone_handles`; shared with `object_get_info`, `object_set_name`, `vmo_create_child`, `process_sync_icache`, `memory_pressure_create`, `resource_swap` (LA3, LA5) | R: caller's `P`, source and target `P.state/exit_code/killed/obj`, both handle tables. W: the caller's or the target's handle table, the registry (a process view object) |
| A13 | `user/trap.rs:object_call` (the `irq::without(|| dispatch(..))` line) and `user/trap.rs:dispatch` (`dispatch_in`) | 1 + 1 (one hold, two lines) | `job_create`, `job_set_limits`, `system_set_placement` here; the same hold carries every object call (LA3) | R: caller's `P` (`pid_of`: `U.threads`; `procs.get`), the handle, `P.job`. W: the job tree (`job_create`: a child job and its object; `job_set_limits`), `thread::set_placement` (scheduler policy word) |
| A14 | `user/trap.rs:hart_call` | 1 | `hart_info`, `system_suspend`, `hart_set_online` (before it calls `thread::hart_set_online`) | R: caller's `P`, the resource handle. W: none |
| A15 | `thread.rs:hart_change` (the `irq::without` closure) | 1 | `hart_set_online` (offline direction) | R: the scheduler (pinned threads, last online hart), the route table. W: `aia::evacuate_locked` (routes: LA4), `sched().begin_offline` |
| A16 | `user/lifecycle.rs:leave` (`leave_record`, `retire_thread`, `pi_thread_gone`, `mark_whole_exit`, `free_spawn_stack`) | 1 | `process_exit`, `thread_exit`, a killed thread at its return (`park_while_stopped`), a fault with no handler (`raise_fault`), `exception_resume` KILL | R: `UT.*`, `P.killed/exit_code/live_tids/detached`, the donation graph. W: `U.threads` (remove), `P.live_tids`, `P.exit_code`, `P.killed` (whole exit mark), `P.stacks`, `U.n_*` and mirrors, `FP.*` (`thread_gone`), `U.room_waits`, `U.walkers` (fence forget), `UT.exc_room`, the thread object (terminated, cpu), `U.clocks`, the job's thread count, the CPU list (`cpu_subject_gone`), the process's attention word |

**B. Futexes**

| ID | file:function | n | Paths | R / W |
|---|---|---|---|---|
| B1 | `user/waits.rs:futex_wait` | 2 | `futex_wait` full path (SHARED flag; any return the lock-free path refused) | R: `caller_pid`, `U.procs.contains_key`. W: the futex bucket (own lock), nothing of `OBJ0`'s. After the sleep: `take_interrupt` (R/W `UT.interrupt`, `U.n_interrupts`) in the report |
| B2 | `user/waits.rs:futex_lock_pi` (the lock section, `pi_ended`) | 2 | `futex_lock_pi` | R: `caller_pid`, `U.threads` (`pid_of`, owner liveness through `pi_owner_live`), `P.*` of owner's process via `AS`. W: the bucket's PI record and the donation graph (own locks) |
| B3 | `user/waits.rs:futex_unlock_pi` | 1 | `futex_unlock_pi` | R: `caller_pid`. W: the PI record, the donation graph |
| B4 | `user/waits.rs:futex_requeue` | 1 | `futex_requeue` | R: `caller_pid`. W: two buckets |
| B5 | `user/waits.rs:futex_wake_full` | 1 | `futex_wake` with SHARED | R: `caller_pid`, the caller's space. W: a bucket |
| B6 | `user/trap.rs:quiet_sleep` (`bkl::lock` / `unlock` by hand) | 1 | `futex_wait` quiet path, only when `futex_table().leave_at` answers `Moved` (a requeue moved the sleeper) and an event or the deadline ended the sleep | R/W: `UT.interrupt`, `U.n_interrupts`, `INTERRUPT_FLAGS` (through `take_interrupt`) |
| B7 | `thread.rs:wait_deadline_futex` (one `irq::without` per attempt) and `thread.rs:wait_deadline_registered` (one `bkl::ensure` per attempt; shared with LA3's waits) | 1 + 1 | `futex_wait`, `futex_lock_pi` full paths (B7a); `object_wait`, `port_wait_many`, `channel_call`, `pager_wait`, `park_while_stopped` (B7b) | R: `ready()` closures: `killed_now` (`U.threads`, `P.killed`), `interrupted_now` (`UT.interrupt`), `stopped_now`, `suspended_now` (`U.n_suspended`, `UT.suspend`), `signals_now`. W: `suspend_blocks` (`UT.suspend`, thread object), `cow_sync` (LA5), the scheduler's park word |

**C. Thread start, teardown, kill and stop probes** (`user/lifecycle.rs`)

| ID | function | n | Paths | R / W |
|---|---|---|---|---|
| C1 | `user_thread_main` (`bkl::lock` by hand), `take_start`, `enter_token`, `entry_frame_of` | 1 lock + 3 `with_state` (one hold) | the first run of every user thread (after `process_start`, `thread_spawn`, the boot loader) | R: `U.starts` (remove), `P.killed/stopped/job/libsys/aspace/handles`, `UT.initial_regs` (take), `FP.threads` (`mark_present`). W: `U.starts`, `UT.initial_regs`, the thread's job tag, its priority clamp, `U.asids` (token), the hart's `cur_as`, `cur_pid`, `cur_lib_*`, `active_aspace` |
| C2 | `finish` | 1 | the kernel-started process's joiner (boot, the interactive shell) | R: `P.live_tids` (`threads_alive`) |
| C3 | `teardown` (`bkl::release_all` ... `reacquire`) | 1 re-take | the last thread's `leave`; `request_kill` of a Created process; `run_deferred_teardowns`; `finish` | R/W: none of its own (the process is private); lets go and re-takes the lock around the long steps |
| C4 | `teardown_take`, `teardown_end`, `teardown_objects` (5 holds), `teardown_memory` (the pool return) | 1 + 1 + 5 + 1 | as C3 | `teardown_take`: R/W `U.procs` (remove), the job's member index, `UT.*` of every thread in `P.live_tids` (`end_threads`: unregister, cpu final, thread object gone), `U.clocks`, the futex index, the frame ledger's dying record; `teardown_objects`: the process's handle table (drained a slice at a time), `U.ktable` (`P.kernel_end`, `P.exc_channel`, the kernel's hold on the process object), the registry's sweep (`request_pass_after`, `release_step`), `reap_closed_job_channels`, `U.line`; `teardown_end`: the job (credit, signals, release), the process object (TERMINATED); `teardown_memory`: `U.as_pool` (return the cell) |
| C5 | `forget_hart` (per 128 spaces) | n loop | `hart_set_online` (offline), via `thread.rs:hart_idle_step` (background: the idle loop of the draining hart) | R: `U.procs` (range), `P.aspace.ran_on()`. W: each space's `ran_on` bit |
| C6 | `take_interrupt`, `interrupted_now`, `killed_now`, `suspended_now`, `stopped_now`, `suspend_blocks` | 1 each | every blocking call's wait condition and report (B7, LA3's waits, `pager_wait`), `port_may_wait`, `fence_restart`, `room_restart`, `fence::wait` | `killed_now`: R `U.threads[tid].pid`, `P.killed`. `stopped_now`: R `P.stopped`. `interrupted_now`: R `UT.interrupt`. `suspended_now`: R `U.n_suspended`, `UT.suspend`. `take_interrupt`: R/W `UT.interrupt`, `U.n_interrupts`, mirror. `suspend_blocks`: R `SUSPEND_STATES` (lock-free), then R/W `UT.suspend`, the thread object |
| C7 | `park_while_stopped` (4 holds + the wait) | 5 | the slow return (`activate_current_slow_held`), `user_thread_main`, `raise_fault`'s tail | R: `P.killed/stopped`, `UT.suspend`; W: `publish_running` (the hart's published process), `UT.parked` (set, cleared), `ksys::thread_at_return` (`UT.suspend`, the thread object's SUSPENDED) |
| C8 | `job_of_thread` | 1 | the FP bookkeeping (`fp_first_use`, `vec_first_use`) | R: `U.threads`, `P.job` |

| C9 | `user/waits.rs:port_may_wait` (2 lines: `killed_now`, `interrupted_now`) and `waits.rs:pager_wait` (the one `bkl::ensure(|| killed_now())` line) | 2 + 1 | the callers of the probes in LA3's `port_wait_many` and LA5's page wait (the containing sections are theirs: 1.4) | R: as C6 |

**D. Wake, kill and cleanup** (`user/wake.rs`)

| ID | function | n | Paths | R / W |
|---|---|---|---|---|
| D1 | `notify_with` / `notify_held` | 1 + 1 | the tail of every call that can destroy objects (`process_call`'s arms, `channel_*`, `handle_close`, ...), only when `CLEANUP_HINT` | R: `U.objs` graveyard, `U.deferred_teardowns`, `U.pagers`. W: via `cleanup_dead` and `reap_closed_channels` |
| D2 | `cleanup_dead`, `cleanup_dead_held` (5 holds), `run_deferred_teardowns` (3 holds), `bury` (Exception arm, 1 hold) | 1 + 5 + 3 + 1 | as D1; `teardown_end`'s caller chain | R/W: `UT.cleaning` or `U.kernel_cleaning` (`begin_cleaning`, `is_cleaning`, `end_cleaning`), `U.deferred_teardowns` (take), `U.deferred_runners`, `U.objs` (`drain_dead`, `recycle`), `ksys::exception::exception_gone` (`UT.exc_pending`, `UT.suspend`, `P.*`) |
| D3 | `wake_threads_of` | 1 per batch of 16 | `process_resume`, `process_kill` and `job_kill` (via `request_kill`), `leave` (whole exit, first), `bury` | R: `P.live_tids` (range, cursor by tid). W: none (the wakes are made after the hold, `wake_ids`) |
| D4 | `request_kill_held` | 2 | `request_kill` (the callers of D3 and A3) | R: `P.state`, `P.killed`, `UT.cleaning`/`U.kernel_cleaning`. W: `P.exit_code` (a Created process), `P.killed` (a running one: `raise_attention`), `dying::note`, `U.deferred_teardowns` |

**E. The timers' CPU list and migration** (`user/timers.rs`)

| ID | function | n | Paths | R / W |
|---|---|---|---|---|
| E1 | `tick` (fallback: `bkl::in_trap` + `with_state`) | 1 hold, 2 lines | the timer interrupt, only when this hart has no interrupt answer (`with_irq_view` returns `None`: a defect a debug build asserts) | R/W: the registry's timers (`timers_raise_settled`) |
| E2 | `cpu_tick` (`bkl::in_trap_uncharged` + `with_state`) | 1 | the timer interrupt, when the scheduler's `cpu_poll` found a CPU clock at its alarm (a thread's or a process's CPU timer); `thread::raise_cpu_hit` re-raises on a full batch | R/W: `TimerSet::cpu` (`expire_cpu`, `cpu_sync`), each popped timer's body |
| E3 | `evacuate` (`bkl::ensure` + `with_state`) | 1 | the draining hart's idle loop (`hart_idle_step`), a budget of 64 timers per call | R: the registry's shared part, the queues' `TIMERQ`s. W: none of `OBJ0`'s (each timer's `OBJ`) |
| E4 | `probe::{make, arm_every, arm_cpu, take, homed_on, signalled}` | 6 | test builds only (`smp_tests`, not in a release kernel) | the kernel table's timers, `TimerSet::cpu` |

**F. The trap paths' rare ways**

| ID | file:function | n | Paths | R / W |
|---|---|---|---|---|
| F1 | `user/trap.rs:activate_current_slow` (`bkl::in_trap`) and `activate_current_slow_held` (`with_state`) | 1 hold, 2 lines | the return to user mode when the lock-free `activate_quick` refuses: a pending register write anywhere in the system (`PENDING_REGS != 0`), a thread's first return, a moved attention word (kill, stop, suspend of its process), a tag of an older ASID generation, a hart that has not run the space (`ran_on`), a thread that migrated and never bound. Every syscall tail, tick, inter-hart and device interrupt return can reach it (`return_tail`, `return_tail_after`) | R: `U.threads[tid].pid`, `P.libsys/tag/aspace/handles`, `U.asids`; marks (`park_while_stopped`: C7), `UT.pending_regs`. W: `P.tag` (`asids.refresh`), the space's `asids` and `ran_on`, `thread::bind_user` (`KThread.user`, `Tt`), the hart's `bound_tid`, `bound_tag`, `cur_lib_*`, `active_aspace`, `UT.pending_regs` (take), `U.n_pending_regs`, `PENDING_REGS` |
| F2 | `user/trap.rs:apply_pending_regs` (`any_state`) | 1 | F1 | R: `PENDING_REGS` (lock-free), `U.n_pending_regs`. W: `UT.pending_regs` (take), `U.n_pending_regs`, mirror, the frame |
| F3 | `user/trap.rs:raise_fault` (`any_state`) | 1 | a user fault the kernel did not resolve (illegal instruction after `fp::first_use` refused, access fault, a PAGER fault, an unresolved page fault) | R: `U.threads`, `P.exc_channel`, the job channels, `UT.exc_room`. W: `UT.exc_pending`, `U.next_exc`, the exception object and channel message, `UT.suspend` (`stop_thread`), `U.n_suspended`, mirror |
| F4 | `arch/riscv64/trap.rs:trap_handler_inner` (the final `else`: `bkl::lock` ... `unlock`) | 1 | every user trap that is not a syscall `lock_free_syscall` accepts, not a quiet page fault, not a tick, not an inter-hart or device interrupt: an unresolved or refused page fault, an illegal instruction (including a thread's first FP or vector instruction), misaligned or access faults, a breakpoint; and a kernel-mode trap outside a syscall window. It runs `fp::trap_entry`, `trap_body` (`user_trap`, `activate_current`), `flush_wakes`, `preempt_point`, `heap::service` under the hold | R/W: everything the trap handles (`F1`, `F3`, `FP.*`, the page-fault path: LA5) |
| F5 | `arch/riscv64/fp.rs:entry_save` (`bkl::lock` by hand) | 1 | the entry of a syscall, tick, inter-hart or device interrupt from user mode when the dirty FP or vector state could not be saved with no lock: no claim on this hart (the thread's first save, or its state came from another hart); `SLOW_SAVES` counts them | R/W: `FP.threads/vthreads/harts/vharts/tokens`, the claim cells |
| F6 | `arch/riscv64/fp.rs:return_to_user_with` (`bkl::lock` by hand, `held` false) | 1 | the return to user mode of a thread with FP or vector state whose claim is not on this hart and whose saved copy is not Clean (the first load; a Dirty frame with another claim); `LOCKED_RETURNS` counts them | R/W: `FP.*` (`return_fp`, `return_vec`) |
| F7 | `arch/riscv64/fp.rs` under a hold others opened (no take of its own): `trap_entry`, `fp_first_use`, `vec_first_use`, `thread_gone`, `read_fp`, `write_fp`, `read_vec`, `write_vec`, `mark_present`, `charge_state`, `credit_state`, `drop_claim`, `publish_bufs`, `state()` | 0 (they assert `bkl::held`) | F4 (first use: the `Illegal` fault), `leave` (`thread_gone`), `thread_state_call` (A8), `user_thread_main` (`mark_present`), F5 and F6 | `FP.*` (section 2.4), `KThread.fp_bufs` (`thread::set_fp_bufs`, `Tt`) |
| F8 | `arch/riscv64/fp.rs:tokens_exhausted`, `entry_count` | 1 + 1 | the boot tests (`not(release)`) | `FP.tokens`, `FP.threads` |
| F9 | `user/trap.rs:fence_restart` (the `irq::without(killed_now)` line), `room_restart` (the same) | 1 + 1 | the loops after a call answered RETRY (a walk's fence, a LOOK budget) and after a refused creating call | R: `U.threads`, `P.killed` (kill probe, C6) |

**G. thread.rs and smp.rs**

| ID | file:function | n | Paths | R / W |
|---|---|---|---|---|
| G1 | `thread.rs:join_scheduler` | 1 | a secondary hart's boot (once per hart) | none of `OBJ0`'s state (it inserts the hart's idle thread into `Tt`) |
| G2 | `thread.rs:reschedule` (`bkl::reacquire`, after `release_all_quiet`) | 1 re-take, if the thread held `OBJ0` | every switch away from a thread that held `OBJ0` (inside a section, a page fault's handling, a wait) | none; restores the lock depth |
| G3 | `thread.rs:wait_until` | 1 per attempt | kernel-thread waits on `Kernel::queues` (no caller outside tests was found: **open**, Q8) | `Tt` state |
| G4 | `smp.rs:do_work` (`WORK_BKL_COUNT`: `bkl::lock`; `WORK_BKL_PROBE`: `bkl::try_lock`) | 2 | the lock tests' IPI work (test builds; the code is in the release kernel but nothing starts it) | a test counter |

**H. Boot, the loader and diagnostics**

| ID | file:function | n | Paths | R / W |
|---|---|---|---|---|
| H1 | `user/loader.rs:start` (`irq::without(|| start_locked)`) and `start_locked` (5 `with_state`, nested in the first) | 1 + 5 | boot: init, the interactive shell's programs, smp tests | W: `U.procs`, `U.clocks`, `U.asids`, `U.starts`, `U.threads`, the kernel table's handles, `P.*` (a whole record), the root job's members, a kernel thread spawn |
| H2 | `user/mod.rs:process_count`, `init_state`, `report_processes`, `report_stall`, `try_process_name` (2 lines: `bkl::try_lock` + `locked_state`) | 1 + 1 + 1 + 1 + 2 | boot, leak checks, the stall report, the panic handler (`try_process_name` only when this hart holds nothing) | R: `U.procs` (every `P.*`), `U.threads` (every `UT.parked/suspend/interrupt/exc_pending`), `U.objs`, `dying::report` |
| H3 | the helpers: `user/mod.rs:any_state` (2 lines), `locked_state` (1), `with_objs` (1) | 4 | all of the above | none of their own |

**The sum.** The **n** columns of A1 to H3 add to 119, by group: A 22, B 10, C 30 (C9 is 3), D 15, E 10, F 11, G 5, H 16. By file this is the **LA6's** column of
section 0: `lifecycle.rs` 28 (A16 and C1 to C8), `waits.rs` 10 (B1 to B5, C9), `wake.rs` 15, `timers.rs` 10, `user/trap.rs` 10 (A13 2, A14, B6, F1 2, F2, F3, F9 2), `thread.rs` 6 (A15, B7 2,
G1 to G3), `smp.rs` 2, `fp.rs` 4, `arch/riscv64/trap.rs` 1, `calls.rs` 17 (A1 to A12), `loader.rs` 6, `mod.rs` 10.

### 1.3 Re-takes through helpers (not in the grep)

| Helper | What it does | LA6 callers |
|---|---|---|
| `bkl::release_all` ... `reacquire` | lets go to the last level and takes back | `lifecycle.rs:teardown` (C3), `thread.rs:reschedule` (G2), `trap.rs:debug_write_call` (LA3) |
| `bkl::released` | the same around a closure | `wake.rs:wake_ids` (every wake made by a caller that holds the lock: `request_kill`, `wake_threads_of`, `thread_interrupt`, `thread_resume`), `waits.rs:pager_wait` (LA5) |
| `bkl::flush_wakes` | lets go and re-takes when the section owes wakes | `lifecycle.rs:park_while_stopped` (C7), `trap.rs:raise_fault` (F3), `thread.rs:reschedule` (G2), the trap's full path (F4), `waits.rs:pager_wait` (LA5) |

### 1.4 Hits in the same files that belong to the other inventories (64 lines)

Listed so that the grep of section 0 is accounted for; not described here.

| File:function | n | Owner and why |
|---|---|---|
| `lifecycle.rs:settle_handle_table` | 1 | LA3 (the handle table's growth, after every call) |
| `waits.rs:signals_now`, `port_obj_of`, `touch_port_obj`, `admit_caller`, `register_wait_kind`, `in_process`, `in_process_mem`, `in_process_mem_no_table`, `object_wait` (2), `wake_pager_waiters`, `pager_wait` (8 of its 9), `pager_after_call`, `port_block`, `channel_call`, `call_reply` (5) | 27 | LA3 (waits, observers, channel_call), LA5 (pagers) |
| `wake.rs:collect_wakes`, `wakes_owed`, `bury` (Pager, Interrupt x2 arms) | 5 | LA3 (the answer of a section's end; `collect_wakes` reads `deferred_teardowns` for `CLEANUP_HINT`, see 2.1), LA5, LA4 |
| `trap.rs:vmo_resolve`, `vmo_resolve_rights`, `finish_read` (2), `debug_stat_call` (2), `last_windows_call`, `watch_call`, `lock_stat_call`, `debug_phys_of`, `page_fault_quiet`, `fence_restart` (2 `take_need`/`put_need`), `object_call` (the 5 lines after `dispatch`), `room_restart` (the `room_waits` section), `retain_dtb`, `tally_verdicts`, `debug_write_check`, `debug_write_call` | 23 | LA3, LA4, LA5 |
| `mod.rs:with_caller`, `with_caller_opt`, `backstops`, `reported`, `job_ledger`, `sweep_epoch`, `pager_leftovers`, `live_objects` | 8 | LA4 (the first two), LA3 (the rest: registry and leak counters) |

Hits outside the files above that call a kill, stop or interrupt probe (C6) in a section of another inventory: `fence.rs:wait` (`killed_in`),
`waits.rs:port_may_wait`, `waits.rs:pager_wait` (`bkl::ensure(killed_now)`), `waits.rs:object_wait` and the other waits' `ready` closures
(`killed_now`, `interrupted_now`). Those probes are rows C6 and F9; their containing sections are the other inventories'.

## 2. The state

Frequency class of a field is that of its most frequent access. "Mostly read" = reads outnumber writes by a lifecycle event or more.

### 2.1 `UserState` fields the sections above touch

| Field | Type | Owner | Readers | Writers | Freq | Mostly read |
|---|---|---|---|---|---|---|
| `threads` | `FMap<Tid, UThread>` | a thread (one entry each) | `pid_of` (every `caller_pid` that misses the hart's published `cur_pid`, `dispatch_in`, `killed_in`, `job_of`, `park_while_stopped`, `activate_current_slow_held`, `thread_target`'s callers), `report_stall`, `cap_priorities` (walks all) | `register_thread` (A2, A5, H1), `unregister_thread` (A16, C4) | per call (reads); per lifecycle event (writes) | yes |
| `starts` | `FMap<usize, ThreadStart>` | the thread that will run it (looked up by token) | `take_start` (C1) | `new_start` (A2, A5, H1), `take_start` (remove) | per lifecycle event | no |
| `next_token` | `usize` | none (a counter) | - | `take_token` (A2, A5, H1) | per lifecycle event | no |
| `kernel_cleaning` | `FSet<Tid>` | a kernel thread inside `cleanup_dead` | `is_cleaning` (D4) | `begin_cleaning`, `end_cleaning` (D2) | per event (every cleanup run by a kernel thread) | no |
| `deferred_teardowns` | `Vec<u64>` | none (a queue of pids) | `cleanup_due` (the `CLEANUP_HINT` computation at the end of **every** outermost section, `collect_wakes`), `cleanup_dead_held`, `run_deferred_teardowns` | `request_kill_held` (D4: push), `run_deferred_teardowns` (take) | per lifecycle event; the hint reads it per section | no |
| `deferred_runners` | `FSet<Tid>` | a thread running the list | `run_deferred_teardowns` | the same | per lifecycle event | no |
| `n_suspended` | `usize` | none; the count of `UT.suspend.is_some()` | `park_while_stopped`, `suspended_now`, `suspend_blocks`, `apply`-side checks | `suspend_entry`, `suspend_remove`, `register_thread` (SUSPENDED start), `unregister_rest`, `stop_thread` (via `suspend_entry`); the mirror `SUSPEND_STATES` is stored by `sync_suspends` (A7, A11, A8, F2, F3, C4, A16) | per call (read, every wait iteration with a non-zero mirror); admin (write) | yes |
| `n_interrupts` | `usize` | none; the count of `UT.interrupt == true` | `sync_interrupts` | `set_interrupt_in` (A6, C6, `take_interrupt_in`), `unregister_rest`; the mirror `INTERRUPT_FLAGS` stored by `sync_interrupts` and `take_interrupt_in` | per event | yes |
| `n_pending_regs` | `usize` | none; the count of `UT.pending_regs.is_some()` | `apply_pending_regs` (F2) | `pending_regs_entry`, `take_pending_regs`, `unregister_rest`; mirror `PENDING_REGS` by `sync_suspends` | admin | yes |
| `procs` | `ProcTable` (an ordered map of `FBox<Process>`; a sharded header index under `Procs`, read under an epoch) | a process | `get`/`get_mut`/`contains_key`/`range` in every call that names the caller or a target; `report_processes`; `forget_hart`; `cap_priorities` | `insert_reserved`, `try_insert` (A1, H1), `remove` (C4 `teardown_take`); `get_mut` mutates the records (below) | per call (reads); per lifecycle event (writes) | yes |
| `clocks` | `Arc<ClockTable>` (a table shared with the scheduler) | a process (one clock record each) | `end_threads`, `leave_record` (`thread_ended`), the scheduler's accounting | `alloc` (A1, H1), `free` (C4, H1), `thread_started` (A2, A5, H1), `thread_ended` (A16, C4) | per lifecycle event | no |
| `as_pool` | `ChunkVec<Arc<AsCell>>` | none (a pool of vacant cells) | `make_record` (A1) | `pop` (A1), `push` (A1's undo, C4 `teardown_memory`) | per lifecycle event | no |
| `asids` | `Asids` (the ASID allocator and generation) | none | `install_token_of` (C1, F1), `alloc` (A1) | `alloc` (A1, H1), `refresh` (C1, F1) | per lifecycle event; per slow return (refresh, only when a generation rolled) | no |
| `first_handle_gen` | `u64` | none | `insert_bootstrap` (A2), H1 | boot (`ff=handlegen`) | boot | yes |
| `backstops` | `Backstops` | none | `process_create_charge` (A1), `start_ready`, `spawn_checks` (A2, A5) | boot | boot (write); per lifecycle event (read) | yes |
| `ktable` (the kernel's handle table) | `HandleTable` | the kernel; each `P.kernel_end` and `P.exc_channel` is a handle in it | A11, C4 `teardown_objects`, `end_threads` (`room_release`), H1 | the same | per lifecycle event | no |
| `objs` (the registry) | `Kobjs` | the objects | the thread, process and exception objects touched by A2 to A16, B2, C4, D2, E (LA3 owns the registry: here only the calls' use) | `thread_set_tid`, `thread_set_suspended`, `thread_mark_terminated`, `thread_cpu_final`, `thread_set_gone`, `process_set_stopped`, `process_set_clock`, `process_mark_terminated`, `process_cpu_floor`, `process_set_kernel_hold`, `exception_set_resolved`, `sync_job_signals`, `obs_retire`, `drain_dead` | per lifecycle event | no |
| `objs.timers` (`TimerSet::cpu`: a `Vec<CpuEnt>` of at most 256 entries, and the cpu source) | `TimerSet` | a timer on a CPU clock (one entry each) | `cpu_plan` (reads the list's length and the subject's CPU time), `expire_cpu` (E2), `cpu_entry`, `audit` | `cpu_sync`, `cpu_leave` (a timer change, `timer_cancel`/`timer_take`/close of a CPU timer), `subject_gone` (A16, C4), `expire_cpu`'s `swap_remove` (E2), `cpu_rearm` (the scheduler's alarms) | per event (a program that uses CPU clocks); background otherwise | no |
| `pagers` | `Pagers` | a pager | `reserve_thread` (`reserve_room(threads.len()+1)`: the room for a thread to wait for a page) | `reserve_room` (A2, A5) | per lifecycle event | no |
| `room_waits` | `FMap<Tid, RoomWait>` | a thread | LA3's `room_restart` | `drop_room_wait` in `unregister_thread` (A16, C4) | per event | no |
| `walkers` | `Walkers` | a VMO walk (LA5) | `fence::forget` in `unregister_rest` | the same | per event | no |
| `next_exc` | `u64` | none (a counter) | `send_offer` | `send_offer` (F3, A11) | per event | no |
| `line` | `String` | none | `teardown_objects` (C4: takes and prints it) | **none found**: no writer in `kernel/`, `ksys/` or `kcore/` (`grep '\.line'` finds only this take): dead state? **open**, Q2 | - | - |
| `pass`, `fail`, `dtb_vmo` | `u32`, `u32`, `Option` | none | LA3, LA4 | LA3, LA4 | - | not this area's |
| `root_scan_*`, `sweep_grace`, `off_path_slices`, `irq_owners`, `swap`, `asids`' pool | | | not touched by LA6's sections | | | |

### 2.2 `UThread` (`UT.`): the user thread records

One record per user thread, made by the spawner at `register_thread` and dropped by `unregister_thread` (KT9: nothing after the spawn can fail for
want of memory). The comment on `fence_lent` says the record is at the frame budget (KT13): a field added to it must be paid for.

| Field | Type | Meaning | Readers | Writers | Freq | Mostly read |
|---|---|---|---|---|---|---|
| `pid` | `u64` | the thread's process | `pid_of` everywhere (see `threads`) | `register_thread` only | per call (read) | yes, immutable |
| `obj` | `Option<ObjId>` | the thread's object (none for a detached thread) | `thread_obj` (A7, F3), `leave_record`, `end_threads` | `register_thread` only | per event | yes, immutable |
| `call` | `Option<u64>` | the `channel_call` the thread waits in (L22) | LA3's `lend_to_reader` and `channel_call_*` | LA3 (`channel_call`'s send and end); dropped with the record | per call | no (LA3's; listed because `unregister_thread` drops it) |
| `sched_flags` | `u8` | bit 0: round robin | `sched_of` (`object_get_info` THREAD topic) | `thread_set_sched` (A9), `thread_registered_by_spawner` | admin | yes |
| `suspend` | `Option<Suspend>` (`count`, `exc`, `stopped`, `parked`) | the suspend state machine (EX1): present exactly while the thread is suspended or stopped | `thread_suspend` (A7), `thread_state_target` (A8), `thread_is_suspended` (C7, C6), `thread_stop_pending`, `exception::current`, `stall_threads` | `thread_suspend`, `thread_resume`, `thread_at_return`, `thread_blocks` (C6 `suspend_blocks`), `stop_thread` (F3), `release_thread` (A11), `thread_registered_by_spawner`, `suspend_remove` | admin; per event (a handled fault) | no |
| `initial_regs` | `Option<FBox<[u64;32]>>` | the register image of a thread that has not entered user mode | `general_into` (A8), `write_general` | `thread_registered_by_spawner`, `write_general` (A8), `entry_frame_of` (C1: take) | lifecycle | no |
| `pending_regs` | `Option<FBox<PendingRegs>>` | register writes left for a parked thread | `general_into` (A8) | `pending_regs_entry` (A8), `take_pending_regs` (F2), `unregister_rest` | admin | no |
| `exc_pending` | `Option<u64>` | the serial of the exception the thread is stopped for | `exception::current` (A11), `stall_threads` | `send_offer` (F3, A11), `release_thread` (A11) | per event | no |
| `parked` | `bool` | asleep in the park at the return to user mode | `thread_suspend` (A7), `stall_threads`, `dump_state` | `park_while_stopped` (C7: set and clear) | per event | no |
| `interrupt` | `bool` | a pending `thread_interrupt` | `interrupted_now`, `interrupt_pending` (every wait iteration), `call_reply` | `set_interrupt_in` (A6, C6, the channel-call paths), `unregister_rest` | per call (read); per event (write) | yes |
| `cleaning` | `bool` | inside `cleanup_dead` (T63) | `is_cleaning` (D4) | `begin_cleaning`, `end_cleaning` (D2) | per event | no |
| `fence`, `fence_woken`, `fence_prev`, `fence_next`, `fence_lent` | | a walk's list of sleepers (LA5's `crate::fence`) | LA5 | LA5; `fence::forget` at `unregister_rest` | per event | LA5's |
| `exc_room` | `Option<FBox<ExcRoom>>` | what the thread holds while an exception channel covers it (T257) | `send_offer`, `room_ready` (F3) | `room_install` (A2, A5), `room_make` / `cover` (A11: for every thread of the target), `room_refill`, `room_release` (A16, C4) | per event | no |

`Suspend`'s own fields (`count`, `exc`, `stopped`, `parked`) change together as one state machine (`kcore/src/suspend.rs`): `parked` there is a second flag
beside `UT.parked`, and the two are written in different sections (C7 sets `UT.parked`; `Suspend::return_to_user` sets its own).

### 2.3 `Process` (`P.`): the process records' bodies

| Field | Type | Owner | Readers | Writers | Freq | Mostly read |
|---|---|---|---|---|---|---|
| `live_tids` | `FSet<Tid>` | the process | `threads_alive` (A16, C2, `leave`), `thread_target` (every thread call), `wake_threads_of` (D3), `end_threads` (C4), `report_processes` | `register_thread`, `unregister_rest` | per lifecycle event | no |
| `aspace` | `Arc<AsCell>` (the `AS` lock, `attention` word, `ran_on`, `asids`, handle-table growth and dir) | the process | every section that holds a space; `enter_token`, F1 | `arm` (A1), `vacate`/return (C4) | per call (read) | yes |
| `handles` | `FBox<HtCell>` (the `HT` lock) | the process | every call | `HtCell` changes (LA3) | per call | yes |
| `tag` | `AsTag` (ASID, generation) | the process | `install_token_of`, `aspace_token_of`, F1 | `asids.refresh` (C1, F1) | per slow return | yes |
| `vmos` | `Vec<u64>` | the process | `teardown_vmos` (C4), `report_processes` | boot loader only (`vmo_ids`); popped in `teardown_vmos` | boot, teardown | yes |
| `entry`, `arg` | `u64` | the process | H1, `report_processes`, `dump_process` | `started` (A2), H1 | lifecycle | yes |
| `exit_code` | `Option<i32>` | the process | `stop_target`, `start_ready`, `spawn_valid`, `exception::alive`, `teardown`, `report_processes` | `leave_record` (A16), `request_kill_held` (D4) | per lifecycle event | yes |
| `kernel_end` | `Option<Handle>` | the process | `teardown_objects` (C4) | H1; `take_bootstrap` (tests); `teardown_objects` (take) | boot, teardown | yes |
| `exc_channel` | `Option<Handle>` (a handle in `U.ktable`) | the process | `level_channel` (F3), `covered`, `levels`, `teardown_objects` | `exc_make` (A11), `teardown_objects` (take) | per event | yes |
| `start_sp` | `u64` | the process | **no reader found** (only `report`-style dumps: none): **open**, Q2 | `started` (A2) | - | - |
| `obj` | `Option<ObjId>` | the process | `stop_target`, `end_threads`, `process_clone_handles`, `teardown_*` | `install` (A1), H1 | lifecycle | yes, immutable once set |
| `state` | `ProcState` (Created, Running) | the process | `start_ready` (A2), `request_kill_held` (D4), `teardown_objects`, `ready_target` | `started` (A2), H1 | lifecycle | yes |
| `detached` | `bool` | the process | `leave_record` (A16), `report_processes` | `make_record` (true), H1 (false) | lifecycle | yes, immutable |
| `killed` | `Option<i32>` | the process | `killed_in`/`killed_now` (every wait iteration, C6), `park_while_stopped` (C7, per slow return), `take_start`, `stop_target`, `start_ready`, `spawn_valid`, `leave_record`, `exception::alive` | `mark_whole_exit` (A16), `request_kill_held` (D4), both through `raise_attention` | per call (read); per lifecycle event (write) | yes |
| `stopped` | `bool` | the process | `park_while_stopped` (C7), `stopped_now` | `stop_target` (A4) | per slow return (read); admin (write) | yes |
| `job` | `JobId` | the process | every section that charges; `take_start`, `cap_priorities`, `job_of` | `make_record` | per call | yes, immutable |
| `stacks` | `FMap<Tid, SpawnStack>` | the process (by thread) | `teardown_vmos`, `free_spawn_stack` | `register_thread` (A5), `free_spawn_stack` (A16), `teardown_vmos` | per lifecycle event | no |
| `stack_hint` | `u64` | the process | `stack_plan` (A5) | `spawn_stack` (A5) | per lifecycle event | no |
| `libsys` | `LibRange` | the process | `enter_token` (C1), F1 (every slow return copies it into the hart and into the thread's binding), `start_register`, `process_map`'s checks (LA5) | `started` (A2), H1 | per slow return | yes |
| `clock` | `ClockTag` | the process | A1, A5, `end_threads`, `leave_record`, `object_get_info` | `make_record`, H1 | lifecycle | yes, immutable |

`process_create`'s steps are listed in A1; the record is built under the memory locks and put in `procs` by `install` (the record is private until then).

### 2.4 Other structures guarded by `OBJ0` that these sections touch

| Structure | What | Readers | Writers | Freq |
|---|---|---|---|---|
| `FP.threads`, `FP.vthreads` (`BTreeMap<u64, FpThread / VecThread>`) | each thread's saved FP and vector registers, the claim state and token | `return_fp`, `return_vec`, `read_fp`, `read_vec`, `mark_present`, `light_save`'s claim lookup (through per-hart cells: lock-free) | `trap_entry`, `fp_first_use`, `vec_first_use`, `write_fp`, `write_vec`, `thread_gone`, `return_*` | per event (a thread's first use and first load per hart); lifecycle |
| `FP.tokens`, `FP.vtokens` | a global counter of save tokens (`Tokens`) | `enable`, `replace_regs` | the same | per lifecycle event |
| `FP.harts`, `FP.vharts` | one `FpHart` per hart (which thread's state the hart's unit holds) | `trap_entry`, `return_claimed` | `claim`, `drop_claim`, `entry_save` | per event |
| `FP.fp_charge`, `FP.vec_charge` | the job and bytes each thread's state was charged | `charge_state` | `charge_state`, `credit_state` | per lifecycle event |
| `KThread.fp_bufs` (under `Tt`) | where a thread's saved copies live, for the lock-free return | `running_fp_bufs` | `publish_bufs` (under `OBJ0`) | per event |
| `KThread.user` (`UserBinding`, under `Tt`) | the thread's process, tag, token, space and library range for the lock-free return | `activate_quick`, `activate_current_quiet`, `current_space`, `call_from_library_of_thread` | `bind_user` (F1, under `OBJ0`) | per call (read); per migration to a hart that has not run the space, per generation (write) |
| The mirrors `SUSPEND_STATES`, `INTERRUPT_FLAGS`, `PENDING_REGS` (statics in `lifecycle.rs`) | copies of the three counts, written under `OBJ0`, read with no lock | `futex_wait_quiet`, `quiet_sleep`'s `ready`, `suspend_blocks`, `activate_quick`, `apply_pending_regs` | `sync_suspends`, `sync_interrupts`, `take_interrupt_in` | per call (read, every quiet `futex_wait`, every return); admin (write) |
| `CLEANUP_HINT` (static in `wake.rs`) | "something to clean", stored at every outermost section's end | `notify_with`, `cleanup_dead` | `collect_wakes` (every section) | per call (read) |
| `TEARDOWN_WAITER`, `dying::RECORD`, `LAST_EXIT_CYCLES`, `USER_NOW`/`USER_MAX`, `ENTRY_FRAMES` (per hart) | lock-free atomics and a per-hart table | - | - | not `OBJ0`-guarded; listed so nobody counts them |
| Already off `OBJ0` | the futex buckets (`Futex`, instance = bucket), the PI records (bucket's lock + `Pi`), the timer queues (`Timerq`, per hart), the hart states (`hart_state`, `CHANGING`: atomics) | - | - | - |

## 3. The two-step pairs

Each pair: the sections, the state, what goes wrong if another hart changes it between them, and the candidate fixes of LA0: (a) both steps in one hold of
the owner's lock, (b) a generation or state word checked again at the second step, (c) the second step tolerates the change. Where the code already
carries its own fix, it is named. "Together" names fields one invariant ties.

**P1. `process_create`: the backstop count, then the insert** (`ksys::process_create_charge` reads `U.procs.len() >= U.backstops.processes`; `publish` inserts into
`U.procs`; both in A1). Together: `procs.len()`, the table's reserved room, the job's `Processes` count. Wrong: n harts each see room for one more and all insert: the
backstop is exceeded by up to the number of harts. (a) a counter reserved by an atomic compare-and-add (reserve first, give back on failure); (b) re-check the
count in `publish`; (c) accept an overshoot bounded by the harts (the room was reserved per call by `procs.reserve(1)`, so memory is not at risk). **Open** (Q5): is
the backstop a hard limit?

**P2. `process_create`: charge, build, publish** (`create_charge`, `create_build`, `create_publish`: three phases, each its own take of the job ledger, one hold of
`OBJ0`). Wrong: none today (one hold); off `OBJ0`, the creator can exit between charge and publish (publish already re-looks the creator up: `procs.get_mut(&me)`
else `undo_publish`), and the page-table frames, the cell and the clock are returned by `undo_publish`. (c): already so; the order must keep "charge first, undo on any
later failure".

**P3. `process_start`: resolve and check, then the library, then the commit** (`start_record_in` reads the target's handle and the record under the caller's `AS`; `start_in`
resolves the target again and compares it with `rec.tpid`, `BAD_STATE` if it moved; `start_ready` checks `state == Created`, `exit_code`, `killed`, the handle table
empty, `total_threads < backstops.user_threads`; `start_lib` maps the library under the target's `AS`; `AS` and memory locks are let go; `start_commit` moves handle 1 and
`started()` sets `Running`). State: `P.state` and `P.exit_code/killed` of the target, its handle table, the thread count. Wrong: two `process_start`s of the same
Created process both pass `start_ready` and both start a first thread (a second thread with the bootstrap handle moved twice: `insert_bootstrap` asserts the handle is 1);
a `process_kill` between check and commit marks `exit_code` of a process that then starts anyway; a `process_clone_handles` between check and commit fills the table. (b) a
state word on the process taken `Created -> Starting` by compare-and-swap in `start_ready` and `Running` by `started()`, released back on every error; (a) the process's
lock across the three steps, with `AS` taken inside it (an order question: Q4); the code's own re-resolve of the target (`tpid != rec.tpid`) is (c) for the handle.

**P4. Thread count, then the record** (A2, A5: `total_threads(us) >= backstops.user_threads` in `spawn_checks`/`start_ready`, then `reserve_thread` (room in `threads`, `starts`,
`pagers`, `live_tids`, `stacks`: `pagers.reserve_room(threads.len()+1)`), then `register_thread`). Together: `threads.len()`, the pagers' room (sized for the thread
count), `live_tids`, the job's `Threads` count. Wrong: the backstop overshoot of P1; and `pagers.reserve_room(len+1)` is sized for the count seen, so two spawns racing
reserve for the same `len+1` and the pagers' waiter room is one short (a later pager wait that cannot be registered: `T248` says a thread's wait must not fail for
room). (a) the thread table's insert and the room reservation in one hold of the table's lock; (b) the room check re-made at `register_thread`.

**P5. `thread_spawn` into a process whose last thread is leaving** (`spawn_valid` checks `P.exit_code/killed/state` and the thread count; the new thread joins `P.live_tids` in
`register_thread`; `leave_record` removes the leaver from `live_tids` and, when `threads_alive() == 0`, sets `P.exit_code`; `finish` and the last thread's `leave` then
tear the process down). Together: `P.live_tids`, `P.exit_code`, `P.killed`. Wrong: the spawn checks "alive" before the last thread's leave, registers after the teardown
began: `take_start` (`expect("a process lives while one of its threads does")`) panics, or `end_threads` unregisters a thread that is still running. (a) the process's
lock across check and insert, and across the leaver's remove and `exit_code`; (b) a per-process state word `Live / Ending` set by the leaver when `live_tids` empties,
checked by the spawner under the same lock.

**P6. A thread's first run against its registration** (A2, A5, H1: `spawn_registered` spawns the kernel thread and `ksys::thread_registered_by_spawner` makes the
`UT` record and `P.live_tids`/`stacks` entries; the new thread's first act, `user_thread_main`, takes `OBJ0` and removes its `U.starts` entry and reads its `UT`). The code
says so: "its first act is to take the object lock, so it cannot run before that is done (L20)". State: `U.starts[token]`, `U.threads[tid]`, `P.live_tids`, the
donation graph node (`pi_register`). Wrong: with no lock held across spawn and registration the thread can run `take_start` before its record exists
(`.expect("a thread start was registered")` panics; `s.threads` lacks it; a kill's `wake_threads_of` misses it). (a) register first and make the thread runnable last
(the spawn's wake after the registration), or hold the spawner's record lock until registered and let the new thread take it first; (b) the thread's record carries a
state word "registered" and the first run waits for it. This is the pair TTB1's records change most (the start moves into the record: 5.4).

**P7. A thread's end** (`leave_record`: `retire_thread` (FP gone, observer retired, `unregister_thread`: record out, `live_tids` entry out, `exc_room`, fence, counts),
`pi_thread_gone` (PI futexes poisoned, graph left), then `P` updates: `killed`/`exit_code`/`threads_alive`; then, after the hold, `notify`, `wake_threads_of`, the
teardown). Together: `U.threads[tid]`, `P.live_tids`, the three counts and mirrors, `P.exit_code`. Wrong: a reader between the removal and the process update sees
`live_tids` without the thread but `exit_code` unset; `thread_target` resolves a handle to a thread whose record is gone (`live_tids` filter makes it `BAD_STATE`: (c) already). (a) the
process's lock across the record removal and the `exit_code` decision (the P5 requirement).

**P8. The whole-exit mark, then the wakes** (`mark_whole_exit` sets `P.killed` and bumps the attention word under `raise_attention`; `wake_threads_of` wakes the siblings in
batches of 16 after the hold; `request_kill_held` does the same for a kill). The code's own fix (b): the mark is set before the word moves and before any wake, "a sibling
that sleeps between two batches sees the mark first". Also `first = whole && killed.is_none()` (read) then the mark (write) in one hold: two whole exits both see `None`,
both wake siblings: (c) `get_or_insert` keeps the first code, the second wake is a repeat. Together: `P.killed`, the attention word, `live_tids`. Must stay if `killed` moves
(5.1): the mark must be visible to a thread's `park_while_stopped` and `killed_now` before its wake.

**P9. Teardown: out of the table, then handles, then memory** (`teardown_take` removes `P` from `U.procs` and ends every thread (A16-like) in one hold; `teardown_objects`
drains the handle table in slices of 256 (each its own hold, `process.handles.lock()` taken per slice), reads `sweep_epoch` as `mark` in the last slice's hold, asks a pass
`request_pass_after(mark)`, pays `release_step`s; `teardown_memory` takes no `OBJ0`; `teardown_end` credits the job and sets TERMINATED). Wrong: none while the process
is private after `teardown_take`; the pair is `mark` (read in the draining hold) against the sweep begun later (T265: "any sweep that begins after it no longer has these
handles among its roots"): (b) the epoch is the generation. Also `P.job`'s member index: removed in `teardown_take`, credited in `teardown_end`, "the chain is whole" (T335 F):
(a) both in the job's lock or (b) the use count held until `teardown_end` (the code's own: the process holds its use of the job until then).

**P10. `finish`: count, then tear down** (`finish` loops `locked_state(threads_alive) > 0` then calls `teardown(pid)`). Wrong: a spawn into the process between the count reaching 0 and `teardown_take`
(P5). (c) safe once P5 is closed (`exit_code` is set in the leaver's hold; spawns are refused after).

**P11. `request_kill_held`: the mark, then the deferral, then the teardown** (the first `any_state` decides `direct` (target Created: `exit_code` set) and marks a running
process; the second `any_state` queues the pid on `U.deferred_teardowns` if `is_cleaning(thread::current())`; otherwise the caller calls `teardown(pid)` outside). Together:
`P.state`, `P.exit_code`, `U.deferred_teardowns`, the thread's `cleaning` flag. Wrong: a `process_start` of the Created target between the mark and the teardown
(`start_ready` sees `exit_code` set: `BAD_STATE`, (b) already by the mark); two killers: `teardown_take` returns `None` for the second ("another killer got here first": (c)
already). The `cleaning` read is the calling thread's own flag (private to the thread: (c)).

**P12. `job_kill`: begin, then one victim per hold** (`job_kill_begin` zeroes the job's process and thread limits and reads `me_inside`; `job_kill_next` per victim re-resolves
the handle with KILL and returns the next member after the cursor; `request_kill` per victim; "a job id is reused once a job is gone, so the loop must not outlive the caller's
authority"). The code's own fix: (c) a cursor by process id (ids never reused) and the handle looked at again every step. Together: the job's limits, its member index,
`P.killed`. A process created after `job_kill_begin` in the job is refused (limits 0), one created before is found by the cursor.

**P13. `process_suspend` / `process_resume`: the flag, then the wake** (`stop_target` sets `P.stopped` and the process object's bit; `raise_attention` marks, bumps, kicks; on
resume `wake_threads_of` wakes the parked after the hold). The parked thread's sleep (C7) re-reads `stopped_now()` under the lock before sleeping, so a resume between
its look and its sleep is seen: (c) already.

**P14. `thread_suspend`: blocked and parked, then the raise** (`thread_suspend` reads the scheduler's `is_blocked(tid)` and `UT.parked`, then `Suspend::suspend(blocked)`
and, for a parked thread, `return_to_user`, and raises SUSPENDED on the thread's object). Together: `UT.suspend`, `UT.parked`, the thread object's SUSPENDED bit, the
scheduler's park word. Wrong: a futex sleeper woken by `futex_wake` (which takes no `OBJ0`) can unblock between the read and the raise, so SUSPENDED rises for a thread
that is running in its call; it then reaches the return to user mode, finds the count above 0 and parks, so the signal was early, not wrong. This window exists today
for futex sleepers; **open** (Q6): does SYSCALLS.md allow SUSPENDED to rise before the thread has stopped? (a) the thread record's lock across the read and the raise,
with the sleeper's wake taking it; (c) if Q6 says yes.

**P15. `thread_resume` and a parked thread** (`Suspend::resume` returns `wake`; `suspend_remove`; SUSPENDED cleared; `wake_id` after the hold). The parked thread's `ready` closure
(C7: `!stopped_now() && !suspended_now()`, or `suspended_now() && thread_stop_pending`) re-checks under the lock before it sleeps: (c) already. Together: `n_suspended`
and the mirror (a wake whose mirror store came after).

**P16. `thread_write_state`: "stopped and parked", then the write** (`thread_state_target` reads `Suspend::stopped()` and `parked()`; `copy_state_in` copies the user's buffer
under the caller's `AS`; `write_general` writes `initial_regs` or `pending_regs`; `write_fp`/`write_vec` charge the job, drop the claim and replace the saved copy; the thread
applies `pending_regs` itself at its next return, F2). Together: `UT.suspend`, `UT.initial_regs`, `UT.pending_regs`, `n_pending_regs`, `PENDING_REGS`, `FP.threads`, `KThread.fp_bufs`.
Wrong: the thread is resumed (and runs) between the check and the write: the write is applied at its next trap, or `write_fp` replaces the box while the lock-free return
loads from the old pointer (`publish_bufs` is the code's fix: the pointer is published after the replacement, and `drop_claim` first). (a) the thread record's lock across
the check and the write, taken by `thread_resume` and by the thread's own unpark; (b) a state word. `thread::user_frame_ptr` + a read of a stopped thread's frame is a known
race (the comment in `general_into`: "a read in that window can see old and new register values mixed (T241, part 2: not corruption)": (c) already).

**P17. `thread_interrupt`: the flag, the count, the mirror, then the wake** (`set_interrupt` writes `UT.interrupt` and `U.n_interrupts`; `sync_interrupts` stores `INTERRUPT_FLAGS`; `wake_id`
after). Together (a fields invariant): `UT.interrupt` for all threads, `n_interrupts` (the count of the true flags), `INTERRUPT_FLAGS` (the mirror). Wrong: a mirror update
reordered with the count (two harts storing counts in the order opposite to the changes) leaves `INTERRUPT_FLAGS` zero while a flag is set: a quiet `futex_wait`'s
`ready` misses it and sleeps through an interrupt until its deadline. (a) the three in one lock or one atomic counter (`fetch_add` on set, `fetch_sub` on clear,
which cannot reorder); (b) per-process attention-word bump as `thread_suspend` does (5.2).

**P18. `park_while_stopped`: three reads, the park, the sleep** (C7: the first hold reads `killed/stopped/suspended` and publishes the hart's process (`publish_running`); a
second raises SUSPENDED (`thread_at_return`); a third sets `UT.parked`; the wait re-reads each flag under `ready`; a fourth clears `parked`). Together: `P.killed`, `P.stopped`,
`UT.suspend`, `UT.parked`, the attention word protocol (K6: the word is read before the marks). The code's own fixes: (b) the attention word (a mark landing after the first
read moves the word; the quiet return fails and the slow path runs again) and (c) the wait's own predicate. Needs both to survive any move of the marks.

**P19. `activate_current_slow_held`: marks, pending writes, token and binding in one hold** (OSP7 finding 2: "the marks, the register writes and the token in one hold of the
object lock, taken by hand ... a switch between the publication and the install would return this thread with the hart's published process, table and attention value
another thread's"). State: `P.killed/stopped`, `UT.suspend`, `UT.pending_regs`, `P.tag`, `U.asids`, `P.aspace.asids()/ran_on()`, `KThread.user`, the hart's published fields. Off
`OBJ0`: the hart's own fields are the hart's (interrupts off); `P.tag` refresh and `asids` (a global allocator) are written by whichever thread's return finds a stale
generation: two harts refreshing one process's tag, or a tag refreshed after the token was computed. (a) the space's lock (`AS`) or an atomic tag word; (b) the generation
(`asid_generation()` re-read after the install: the quiet path's own re-check, `b.tag.gen != asid_generation()`).

**P20. `user_thread_main` and `enter_token`** (C1: lock held from `take_start` through the park loop and `enter_token` to the hand-off to `enter_user_frame`; "a kill that lands after this
unlock finds this hart published and kicks it"). The marks, the process's cell and the hart's `cur_pid` are published in one hold. (b) the attention protocol (publish
before reading the marks), as in P18.

**P21. The attention protocol itself** (`raise_attention`: `mark` closure (sets `P.killed`/`stopped`, the suspend marks), then the word bumped, then the harts that run the process kicked).
Wrong if `mark` is not ordered before the bump (Release on the bump, Acquire on the read), or if the marks move to a lock the reader does not take: the K6 invariant.
This pair is not new (it is the design); it is listed because every candidate that moves `killed`, `stopped` or the suspend marks off `OBJ0` must keep it.

**P22. FP first use** (F4 under the full-path hold: `job_of_thread(tid)` reads `U.threads`, `P.job`; `charge_state` charges the job (`JOBS`); `enable(tokens)` makes the record; `publish_bufs`
sets `KThread.fp_bufs`). The thread's own process cannot end under it (teardown waits for the thread), so the job read is stable: (c). Together: `FP.fp_charge`, `FP.threads`, `fp_bufs`.

**P23. FP state against the lock-free return** (`thread_gone`, `write_fp`, `write_vec` drop the claim, replace or free the box and clear `fp_bufs`; `return_to_user_with` loads from `fp_bufs` with no lock; the
claim cells are per hart atomics). The code's own fix: (b) the claim names the thread; the box is freed only by the thread's own `thread_gone` after it dropped the claim, or replaced
for a parked thread. `FP.tokens`: two harts enabling at once read the same counter (today serialised by `OBJ0`).

**P24. The CPU list: plan, change, sync** (E2 and the CPU `timer_set`: `cpu_plan` reads the list length against `MAX_CPU_TIMERS` and the subject's CPU time, then the timer's body changes under its `OBJ`, then
`cpu_sync` updates the list and the scheduler's alarm (`cpu_rearm`)). Together: `TimerSet::cpu` (the entries) with each timer's `cpu_wait` (subject, deadline, generation) and the scheduler's per-subject
alarm. Wrong: two arms near the limit both pass `cpu_plan` and the second `cpu_sync` finds no room (`cpu_sync` logs "a CPU timer with no room in the list (cpu_plan checks it)"); an
expiry (`expire_cpu` pops, `raise_cpu(gen)`) against a re-arm: the generation is the code's own fix (b: TM1's pattern). (a) the list's own lock (a lock per CPU list: one instance
today; see 5.5); (b) reserve room first.

**P25. `exception_channel` against `thread_spawn`** (`covered(pid)` at `spawn_room` decides whether the new thread gets an `exc_room`; `exception_channel` `cover`s the existing threads of the target (`room_make` for each
in `live_tids`, or for every process under a job), then installs `P.exc_channel` or the job's channel). Together: `P.exc_channel` / the job's channel, `P.live_tids`, each thread's `exc_room`. Wrong: a thread
registered between the walk and the install has no room: its fault is not delivered (the process ends as with no handler, J2); or two rooms. (a) the process's lock across the walk and the install and the spawner's
registration; (b) `levels` re-read at `room_install`.

**P26. A fault: deliver, then stop** (`raise_fault`: `deliver` sends the exception message and sets `UT.exc_pending`; `stop_thread` raises the suspend; the code says "the thread is stopped before anyone can read the message: the
big lock is held throughout"). Wrong off `OBJ0`: the handler reads the message and calls `exception_resume(RETRY)` before `stop_thread`: `release_thread` finds no suspend (returns `wake` false) and
`stop_thread` then stops a thread nobody will resume. (a) the stop state set before the message is sent (a reorder), or the record's lock across both; (b) `exc_pending` checked again in `stop_thread`.

**P27. `exception_resume` and its decision** (`exception_of` reads `resolved`; `current(us, e)` reads `P.exit_code/killed` and `UT.exc_pending == serial`; `exception_set_resolved`; `resolve`: RETRY `release_thread` + `room_refill`, NEXT
`deliver` at the next level, KILL; then `act_on_resolution` after the hold: `sync_suspends`, `wake_id` or `request_kill`). Together: the exception object's `resolved`, `UT.exc_pending`, `UT.suspend`, `UT.exc_room`. Wrong: two resolvers (the handler and the
last handle closing, `bury`) both resolve: (a) the exception object's `OBJ` across the `resolved` test and set; (b) `resolved` as a compare-and-swap.

**P28. `thread_set_sched` against `job_set_sched`** (`thread_set_sched_target` reads the job's `max_prio` (under `JOBS`) and checks the request; `thread::set_priority` writes the thread's base; `job_set_sched` lowers `max_prio` and
`cap_priorities` walks `U.threads` and caps every thread above the new maximum (one thread at a time, reading each job's maximum again). Wrong: a thread's set lands after the walk passed it, above the new
maximum. (a) the job's lock across the check and the set (and the walk's per-thread re-read); (b) re-check `max_prio` after the set (a generation of the job's scheduling limits). The code's own analogue: `take_start`'s `late_clamp` ("created before its job's maximum was lowered").

**P29. `futex_lock_pi`: the owner's liveness, then the queueing** (`pi_owner_live` reads `U.threads[owner].pid` and the owner's mapping through its `AS` under the bucket lock; `Owner::Recheck` when the owner's process is not held: the call
starts again holding it, `PI_RECHECKS` times, then RETRY). The code's own fix: (c) the recheck protocol. `pi_thread_gone`'s loop (`pi_donor` per turn, "a donor that left meanwhile is simply not found next time"): (c).

**P30. `futex_wait`: translate and enqueue, sleep, report** (B1: resolve and enqueue under `AS` and the bucket lock; sleep; `still_queued(key, mark, who)`; `leave`). The code's own fix (b): the `mark` and the
requeue epoch find the sleeper after a requeue; a deadline races a wake: `FutexTable::leave` answers which won. The `OBJ0` part is only `caller_pid` + `procs.contains_key`: no pair remains once those are not read under it.

**P31. `process_clone_handles`: the plan from the source, then the install into the target** (`clone_plan_of` reads the source's table; `install_clone` writes the target's). Both `HT`s are held in ascending order
(`TableLocks::of_call`) for the whole call; the pair that `OBJ0` also covers is the processes' states (`clone_handles_check`: target Created, not ending) against `process_start` and `process_kill` (P3, P11): (b) the state word of P3.

**P32. `TableLocks::of_call` / `AsLocks::of_call`: resolve a handle to a process, then lock that process's `HT` or `AS`** (every section that names a target process; `TableLocks::hold`'s SAFETY: "a record leaves the process table only in the
teardown and in `undo_publish`, both under the object lock, which the call that takes these holds keeps"). Together: the registry's handle lookup, `U.procs`, the target's `HT`/`AS` cell. Wrong off `OBJ0`: the target's
record is removed (`teardown_take`) between the lookup and the hold, and the hold dangles. `AsLocks` already finds the cell by a walker's share under the epoch (`proc_space`, PT2) and `teardown_memory` waits for walkers before vacating (`wait_walkers`): the fix exists for `AS`.
For `HT` it does not (`hold(&s.procs, pid)` reads the record). (b) the same share-and-wait for `HT`, or the `HtCell` found through the epoch-read header (`ProcHead.handles`).

**P33. `CLEANUP_HINT`** (stored at the end of every outermost section with `cleanup_due`; read by `notify` with no lock). "A call that finds it false has nothing of its own to clean: its own sections ended before its `notify`". With sections that do
not end under one lock the store can race the destruction it describes; (b) a per-hart or per-event flag set where the dead object is queued.

**P34. `hart_set_online` offline: check, evacuate, begin** (A15: `offline_refused(v)` (last hart, pinned thread) then `aia::evacuate_locked(v)` (every route on it) then `begin_offline(v)`, "under the object lock, so nothing places a route or pins a thread in
between"). Together: the scheduler's pins, the route table, the `hart_state`. `CHANGING` (an atomic) already serialises two changes. Wrong: a `thread_set_sched`/placement call or a route placement between the check and `begin_offline`. (a) the route table's lock (`AIA`) across the
evacuation and the scheduler's lock across the check and `begin_offline`; **open** (Q7): which of those holds the pin.

**P35. `hart_idle_step` / `evacuate` / `forget_hart`** (a budget of timers moves per call; `sched().evacuate` moves threads; `forget_hart` clears `ran_on` bits in slices of 128 spaces by a cursor on process id; then `online` drops). (c) cursors by
id, repeated until empty; "a process made after the cursor passed has an empty `ran_on`".

**P36. `teardown` end: credit, signals, release in one hold** (`teardown_end`: `credit(job, Processes, 1)`, `sync_job_signals`, `job.release`, TERMINATED "in one section ... so a count of 0 is never seen while a job record a process held lives on"). Together: the job's
process count, its use count, the job object's NO_PROCESSES signal, the process object's TERMINATED. (a) the job's lock across the three, then the process object.

Count of pairs listed: 36 (P1 to P36).

## 4. Other locks under `OBJ0`

`OBJ0` is class 1 of `klock::Class`, so every later class can be taken under it. What each section family takes inside its hold (`HT` is `Ht`, `AS` is `As`; the memory locks are `Vmo`, `VmoStore`, `Frame`, `Palloc`, `Heap`, through `vmofam::Session`):

| Section | Classes taken inside it |
|---|---|
| A1 `process_create` | `Ht` (creator's table), `Obj` (the process object, the creator's handle), `Jobs` (each charge and `add_member`), `As`/memory (`create_build`: `Frame`, `Palloc`, `Heap`; the page table), `Procs` (`insert_reserved`: one shard), `SlotGrow`/`SlotList` (the object slot), `Collector` (SFU7 ask), `Heap` |
| A2 `process_start` | `Ht` (caller and target, ascending), `As` (caller's, then target's), memory locks (the record copy, `start_lib`: `Vmo`, `VmoStore`, `Frame`), `Jobs`, `Obj`, `Kstack` + `Tt` + `Rq` (`prepare_user_thread`, `spawn_prepared`), `Pi` (`pi_register`), `Heap` |
| A5 `thread_spawn` | `Ht`, `As` (caller, target), memory (the record, the stack VMO, its tables), `Jobs`, `Obj` (thread object), `Kstack`, `Tt`, `Rq`, `Pi`, `Collector` (SFU7), `Heap` |
| A3, D3, D4 kill and wake | `Obj` (process object), `Timerq` and `Obj` (`cpu_subject_gone` through the teardown), `Tt`/`Rq` (the wakes, made after the hold), `Pi` (`pi_thread_gone`), `Futex` (`forget_process_quiet`), `Procs` (`remove`), `Jobs` (`remove_member`), the frame ledger's `Frame` (`dying_begin`) |
| A4 `process_stop` | `Obj` (the process object's bit), no more |
| A6 to A8 thread calls | `Obj` (thread object, exception object), `Rq` (`is_blocked`: the scheduler's state), `As` + memory (`thread_state_call`'s copy), `Jobs` (`write_fp`'s charge), `Tt` (`user_frame_ptr`), `Heap` |
| A9, A10 priorities | `Jobs` (the limit read, `sync_budgets`), `Tt`/`Rq` (`set_priority`, `priority_of`, `set_priorities`) |
| A11 exceptions | `Ht`, `Obj` (exception object, the channel's two ends, `exc_pair`), `Jobs` (the channel's charge, `any_exc_channel`, the room), `Heap` |
| A12 `process_table_call` | `Ht` (one or two), `As` (one or two), memory, `Obj` |
| A13 `job_create`, `job_set_limits`, `system_set_placement` | `Ht` (caller), `As` + memory (the record), `Jobs`, `Obj` (job object), `Rq` (`set_placement`: an atomic word) |
| A14, A15 hart calls | A14 none; A15: `Rq` (scheduler offline checks), `Aia` (`evacuate_locked`), `Iommu` (`aia`'s notices, LA4) |
| A16 `leave` | `Obj`, `Jobs` (`credit_thread`, `room_release`), `Pi`, `Futex`, `As` + memory (`free_spawn_stack`, `pi_word_of`), `Timerq` (CPU list), `Tt` (`thread_gone`'s `set_fp_bufs`, `set_obs_rec`), `Heap` |
| B1 to B5 futexes | `As`, memory (the word's translation), `Futex` (a bucket, two in `futex_requeue`), `Pi` (PI futexes), `Rq` (wakes under a bucket lock: `wake_many_quiet`); B2 also `As` twice (a shared futex's owner's space, ascending) |
| B6 `quiet_sleep` | `Obj` (none: `take_interrupt` touches `UT` only) |
| B7 waits | `Rq` (`prepare_block_on`, `sleep_until_on`), `Tt` (`reschedule`), the registry's `Obj` (`register`) |
| C1 first run | `Rq`/`Tt` (`set_job`, `priority_of`, `set_priority`), `Jobs` (`kmem::jobs().sched`); the space's cell is read, not locked |
| C4 teardown | `Ht` (per slice: `process.handles.lock()`), `Obj` (`close_bounded`, `release_step`, the sweep), `Jobs` (credits), `Futex`, `Frame` (the ledger's dying record), `Procs`, `Heap`, `Uart` (`writeln!(Console)` for `U.line`) |
| C5 `forget_hart` | none (reads `ran_on` atomics) |
| C6, C9 probes | none, except `suspend_blocks` (`Obj`: the thread object's SUSPENDED bit) |
| C7 `park_while_stopped` | `Rq` (the wait), `Obj` (SUSPENDED), `Futex` none |
| D1, D2 cleanup | `Obj`, `Jobs`, `Iommu` (`iommu::closed`), `Aia` (`aia::release`, `vector_closed`), memory (`release_vmo`: `Vmo`, `VmoStore`, `Frame`), `Procs`, `Heap` |
| E1, E2 timers | `Obj` (each timer), `Timerq` (`cpu_rearm`, `expire_cpu`), `Rq` (the CPU alarm: `cpu_rearm` sets the scheduler's alarm) |
| E3 `evacuate` | `Obj` (each timer), `Timerq` (two, one at a time) |
| F1 slow return | `Tt` (`bind_user`), `Rq` (the wait inside `park_while_stopped`), `Obj` (SUSPENDED) |
| F3 `raise_fault` | `Obj` (exception, channel), `Jobs` (the job channel read, the charge), `Heap` |
| F4 full trap | everything of the trap's body: `As`, `Vmo`, `Frame` (the page-fault path, LA5), plus F1, F3, F5 |
| F5, F6 FP slow ways | `Jobs` (`charge_state`: first use, `credit_state`), `Tt` (`set_fp_bufs`) |
| G2 `reschedule`'s re-take | none (the lock depth is restored before `reap_prev`'s `Tt`) |
| H1 loader | `Obj`, `Jobs`, `As`, memory, `Procs`, `Kstack`, `Tt`, `Rq`, `Pi` |
| H2 diagnostics | `Obj`, `Jobs`, `Uart` (the console's lock for every line printed after the hold) |

After `OBJ0` is gone these classes are all that is left of each section's cost; the sections that take only `Obj` (A4, B6, C6) are the cheapest to move.

## 5. Candidate homes

Nothing here is chosen. **Rule applied** to every candidate: SCHED-SMP-SPEC amendment 2026-12-06 (e): no lock with one instance, or a handful, on a path a program's steady-state work reaches (calls, page faults,
wakes, switches, timer and device interrupts), except (1) a per-hart cache's refill or drain at most once per batch, (2) a background thread's own state, (3) a lock per hardware unit, (4) administrative calls. A candidate that
is a single lock is marked as such and says which exception it would need. **Open** (Q1): which of the 31 calls are "administrative calls" (exception 4)? This record classes every call in 1.1 by LA0's frequency classes
and does not decide; wherever it matters a candidate is given that needs no exception.

### 5.1 The process record's body (`P.*`)

| Field(s) | Candidate 1 | Candidate 2 |
|---|---|---|
| `killed`, `stopped`, `exit_code` | atomics in the process's `AsCell`, beside the attention word: `killed` as an atomic code with a "set" bit, `stopped` an atomic flag, `exit_code` an atomic. Written by `mark_whole_exit`, `request_kill_held` and `stop_target` (before the attention bump, Release) and read by `killed_now`, `stopped_now`, `park_while_stopped`, `take_start`, `start_ready`, `spawn_valid` with no lock (found through the thread's binding or the hart's `cur_as`). Takers: per wait iteration (read), per lifecycle event (write); no lock. Closes P8, P13, P21; leaves P5 (needs the process state word below) | the process's own record lock (a new class: the order has none per process, `Procs` is per shard: **open**, Q3), taken by kill, stop, exit and by `killed_now` per wait iteration: a per-process lock on a per-call read, so (a) would need atomics for the read side anyway |
| `state`, plus the "Starting / Ending" words of P3 and P5 | one atomic state word in the `AsCell` or the process record: `Created -> Starting -> Running -> Ending`, moved by compare-and-swap in `start_ready`/`started()`, in `leave_record` when `live_tids` empties, in `request_kill_held`. Closes P3, P5, P10, P11, P31 | a record lock across the check and the change, taken only by the lifecycle calls (A1 to A5, A16, D4): per lifecycle event, per process, so many instances (allowed by (e)) |
| `live_tids`, `threads_alive` | the set under the process's record lock (one instance per process; taken by spawn, leave and the kill's batch walk, `wake_threads_of`, never per call) with an atomic count read by `finish`/`teardown`; a thread-count atomic closes P4's count | a per-hart list of threads running each process is not possible for sleeping threads: the set must be per process |
| `stacks`, `stack_hint`, `vmos`, `start_sp`, `libsys`, `entry`, `arg`, `tag` | the process's `AS` lock (they are used by `thread_spawn` and `free_spawn_stack` under `AS` already, `libsys` and `start_sp` are written by `process_start` under the target's `AS`); `tag` an atomic beside the space's `asids`, written by the refresh and read by the quick return. Closes P19's tag | immutable after `started()` for `entry`, `arg`, `libsys`, `start_sp`, `clock`, `job`, `obj`, `detached` (written once before the first thread runs): plain fields readable under the epoch with no lock |
| `exc_channel` | the process's `HT` (it names a handle in the kernel's table, `U.ktable`, LA3's) or the process record lock | an atomic handle word read by `level_channel` |
| `kernel_end` | immutable until teardown; plain | - |
| the process records' container `procs` | already read under an epoch and written under per-shard `Procs` locks for the index; the **records** (`FMap<u64, FBox<Process>>`, an ordered map) are read through `Deref` under `OBJ0`: they need the same sharding or an epoch-read tree. Takers: `get` per call (read), `insert`/`remove` per lifecycle event (shard lock, allowed by (e)). Closes P32 for `HT` if the `HtCell` is found through the header | a per-shard `RwLock`-like with epoch reads |

### 5.2 The thread records (`UT.*`): what TTB1's per-thread record takes

| Field(s) | Candidate 1 | Candidate 2 |
|---|---|---|
| `pid`, `obj`, `sched_flags` (immutable after registration except `sched_flags`) | plain fields of the record, read under the epoch; `sched_flags` an atomic byte | - |
| `interrupt` (and the count `n_interrupts`, the mirror `INTERRUPT_FLAGS`) | an atomic flag per record (set by `thread_interrupt`, cleared by the thread), and the interrupt's wake as `wake_id` does now; the global count and mirror deleted. The quiet `futex_wait`'s `ready` then needs a per-process signal: `thread_interrupt` bumps the target's process's attention word as `thread_suspend` does (a kick of every hart that runs the process: admin cost), so the word's check already in `quiet_sleep`'s `ready` covers it. Closes P17 | keep a global count as an atomic (`fetch_add`/`fetch_sub`: P17's order problem gone) read on every quiet `futex_wait`: one shared cache line read per call by all harts (not a lock; the write is rare) |
| `suspend` (the state machine) and `parked`, `exc_pending`, `cleaning` | the record's own lock (a spin lock per thread: many instances; taken by `thread_suspend`, `thread_resume`, `thread_state_call`, the thread's own `park_while_stopped`, `raise_fault`, `exception_resume`, `suspend_blocks`: admin and per-event, and `suspend_blocks` on every blocking call only when the lock-free mirror says suspend states exist). Order: it must be taken **before** `Obj` (the thread object's SUSPENDED bit is raised under it: `ksys::thread_suspend`), and after the process's lock. Closes P14, P15, P16, P18, P26 | the thread object's `OBJ` for `suspend` and `exc_pending` (SUSPENDED is its signal already), plain atomics for `parked`; fails for a detached thread (`obj: None`) unless the record has an object: **open** (Q4) |
| `n_suspended` and `SUSPEND_STATES` mirror | a per-process count in the process record read through the attention-word check, or one atomic counter | the mirror stays a global atomic (a read per blocking call; not a lock) |
| `initial_regs`, `pending_regs`, `n_pending_regs`, `PENDING_REGS` | fields of the record under the record's lock; the thread takes `pending_regs` at its return (a record-local flag instead of the global `PENDING_REGS != 0`, so one thread's pending write no longer sends every thread's return the slow way, F1). Closes P16 | - |
| `exc_room` and the exception state | the record's lock plus the process's lock for `cover` (P25) | `exc_room` in the thread object's body |
| `call` | LA3's | - |
| the `cleaning` guard and `kernel_cleaning` (a set for threads with no record) | a field of the per-thread record for every thread (user or kernel: TTB1 makes the record for both), deleting the set | per-hart flag (the cleaning thread's hart is stable while it holds the lock) |
| insert (`register_thread`) and remove (`unregister_thread`) | the shard lock TTB1 gives the thread table (per shard or per hart, in `Tt`'s place), then the process's lock for `live_tids`/`stacks`: order process lock, then shard lock, then record lock (**open**, Q4) | - |

### 5.3 The process and thread tables' counts and backstops

| Field | Candidate 1 | Candidate 2 |
|---|---|---|
| `procs.len()` against `backstops.processes`, `threads.len()` against `backstops.user_threads`, `pagers.reserve_room(len+1)` | atomic counters reserved by compare-and-add before the insert and given back on failure (closes P1, P4's count); the pagers' room sized from the backstop (a constant) rather than the current count, so there is no count to race | one lock per table taken by the lifecycle calls only (per lifecycle event, single instance: needs exception 4 or a per-shard split) |

### 5.4 Starts, tokens and deferred queues

| Field | Candidate 1 | Candidate 2 |
|---|---|---|
| `starts`, `next_token`, `ThreadStart` | the start stored **in the new thread's record** (the spawner writes it; the thread reads it at its first run; the kernel thread's argument is the record's slot id, which CNT1 allows in the thread id); the map and the token counter deleted. Closes P6 together with a "registered" state | a per-hart map |
| `deferred_teardowns`, `deferred_runners` | a per-hart queue (the cleaner's hart pushes, any hart's cleaner pops: a lock-free list) or a per-process "teardown wanted" state word plus a scan of the shard (the kill's mark is the state word of P3/P5) | one lock, background cleaner state (exception 2) |
| `CLEANUP_HINT` | per-hart flags set where a dead object is queued, read by the hart's own `notify` | an atomic counter of dead objects (fetch-add on queue, fetch-sub on drain) |

### 5.5 The CPU-clock timer list (`TimerSet::cpu`)

| Candidate 1 | Candidate 2 |
|---|---|
| a list per subject: the thread's or the process's record holds its CPU timers (a few entries), under that record's lock; the scheduler's alarm per subject already exists per hart (`cpu_poll`). Takers: a CPU timer's arm/cancel/expiry (per event, only programs that use CPU clocks); the hart's tick finds due subjects through the scheduler's alarm, not a global list. Closes P24 | the list under one lock (a lock with one instance taken only by CPU-clock timer calls and expiries: per event, so (e) needs exception 4 or does not allow it: **open**, Q1) |

`evacuate` (E3) and `tick`'s fallback (E1) read the registry only through a view (`timers_migrate`, `timers_raise_settled`); the candidate is the epoch-read view `tick` already uses (`with_irq_view`): no `OBJ0` at all. E1's fallback exists only for a hart with no interrupt answer, a defect a debug build asserts.

### 5.6 The FP and vector bookkeeping (`FP.*`)

| Field | Candidate 1 | Candidate 2 |
|---|---|---|
| `threads`, `vthreads`, `fp_charge`, `vec_charge`, `KThread.fp_bufs` | the per-thread record (TTB1's) holds the thread's `FpThread`/`VecThread` and the charges; the record's lock for the slow ways F5, F6 and the thread-state calls; the lock-free return reads the published buffer pointers as now. Closes P22, P23 | a lock per thread only for F7's writers; the hart's claim cells (already atomics) |
| `tokens`, `vtokens` | per-hart blocks of tokens (a refill takes a global atomic once per batch: exception 1) | one atomic counter (a fetch-add per first use or replace) |
| `harts`, `vharts` | per-hart, owned by the hart, no lock (interrupts off) | - |

### 5.7 What `entry_save`, `return_to_user_with` and `activate_current_slow` still need

| Slow way (F1, F5, F6) | What it takes `OBJ0` for | Candidate |
|---|---|---|
| F1 `activate_current_slow_held` | marks (`killed`, `stopped`, suspend): atomics + attention word (5.1); `pending_regs` (record-local flag, 5.2); the tag refresh (`P.tag`, the global `asids`): the space's `AS` or an atomic tag word with a per-hart ASID cache; `bind_user` (`KThread.user`): TTB1's record written without `Tt` | the quiet path already reads all of these lock-free; the slow way is the writer of the thread's binding. Takes after the move: the binding write (no lock, the thread's own record), the tag refresh (the space's lock) |
| F5 `entry_save` / F6 `return_to_user_with` | `FP.*` (5.6) | the record's lock only for a thread's first save and first load per hart |
| F4 the full-path trap | whatever its body handles | LA5 (page faults), 5.1 and 5.2 for faults and exceptions |

### 5.8 What TTB1 must add to take the user thread records

TTB1 builds the per-thread record that the kernel thread table and the scheduler share, read under an epoch with the home hart an atomic. To take `UserState::threads` (the `UT.*`), TTB1 must add:

1. **The fields** of 2.2 that are not immutable, or a pointer to them: `suspend` (a `Suspend`, 16 bytes), `parked`, `exc_pending`, `interrupt`, `cleaning`, `sched_flags`, `pending_regs` and `initial_regs` and `exc_room` (each an `FBox`: a pointer, their allocation unchanged: KT9), and `pid` and `obj`. The record is at the frame budget (KT13); the fields must be paid for the way `KERNEL_THREAD_BYTES` pays for the existing ones (`kcore::job::THREAD_RECORD_BYTES`).
2. **A record lock or atomics per field group** (5.2), and its place in the order: the record's lock is taken with the thread object's `Obj` (the SUSPENDED signal), the process's lock (`live_tids`, `exit_code`), the job ledger (the room's charge) and `Pi`/`Rq` (the blocked flag) in the same operations. The order is the open question Q4; the record's lock must precede `Obj` if the suspend state machine and the SUSPENDED signal change in one critical section.
3. **Insert at spawn and remove at reap for both**: `register_thread` and `unregister_thread` also write `P.live_tids`, `P.stacks`, the three counts, `room_waits`, `walkers` and the FP records. TTB1's shard lock covers the table; the process's side needs the process's lock (5.1).
4. **The start in the record** (5.4: the token, `U.starts`, `take_start` gone), so that P6 is closed by the spawner publishing a record that is complete before the thread can run.
5. **The user binding's invalidation** (`UserBinding.tag` against the allocator's generation, `activate_current_quiet`): the slow return writes the binding; it needs a writer that does not take `Tt` and a reader under the epoch (the ticket's `bind_user`/`user_binding`), and the process's tag (`P.tag`) needs an owner other than `OBJ0` (5.1).
6. **The FP state** (2.4) in the record, with `fp_bufs` (already in `KThread`) and the claim cells: a first FP use must not take a global lock (the per-hart token blocks of 5.6).
7. **The `parked`/`pending_regs` flags in a form the quick return can read**: today `PENDING_REGS` is one global that sends every thread's return the slow way when any thread has a write pending (`activate_quick`'s first test): a per-record flag read through the thread's own record fixes it.
8. **The kernel threads' records** carry `cleaning` too (`kernel_cleaning`'s role), if the set is deleted.

TTB1 would then be written with this record's pairs P5, P6, P7, P14 to P18, P22, P23, P25 and P26 as its list of two-step pairs, and with the locking design of OD326 (5).

## 6. Open questions

| # | Question | Where it matters |
|---|---|---|
| Q1 | Which of the 31 calls are "administrative calls" under exception 4 of amendment (e)? A thread-per-request program makes `thread_spawn`, `thread_exit` per request; a debugger or a collector (stop-the-world) makes `thread_suspend`/`thread_resume`/`thread_*_state`; an exception-handling program makes `exception_resume` per fault. | 5.1 to 5.5: which candidates may be single locks |
| Q2 | `UserState::line` has no writer in `kernel/`, `ksys/` or `kcore/` (only `teardown_objects` takes it); `Process::start_sp` has no reader. Are they dead? | 2.1, 2.3 |
| Q3 | Is there a lock for a per-process record body (not the sharded `Procs`, and not `HT` or `AS`)? The order of SCHED-SMP-SPEC 3.3 as amended names none. | 5.1 |
| Q4 | Where is the per-thread record lock in the order (before `Obj`? after the process's lock?) and what is the record of a detached thread's SUSPENDED signal (its `obj` is `None`)? | 5.2, 5.8 |
| Q5 | Are the process and thread backstops hard limits (P1, P4), or may they be exceeded by at most the number of harts? | P1, P4, 5.3 |
| Q6 | May SUSPENDED rise for a thread blocked in a call that is woken without `OBJ0` before it stops (P14)? | P14 |
| Q7 | Which lock holds a thread's pin against `hart_set_online` offline (P34): the scheduler's, or `OBJ0` through `thread_set_sched`/placement? | P34 |
| Q8 | `thread::wait_until` (G3) and `Kernel::queues`/`new_queue`: no caller outside tests was found; is it dead? If not, it takes `OBJ0` for kernel-thread queues, which have no `OBJ0` state. | G3 |
| Q9 | Is a `SHARED` futex or a non-quiet return a steady-state path (so B1 to B5 are hot) or rare? B1 to B5 take `OBJ0` once per call and read only `caller_pid` and `procs.contains_key`; this record does not decide. | 1.1, 5.1 |
| Q10 | The `PI` chain and the `futex_wait` sleep are outside this record (own locks); `futex_lock_pi`'s two holds (B2) read only the caller's pid and `U.threads` for the owner's liveness: should the owner's liveness read be the thread table's (TTB1) rather than `U.threads`? | B2, P29 |

## Counts

- **OBJ0 sites:** 119 take lines in LA6's scope (section 0's table, summed in 1.2), in 56 rows of 1.2 (A1 to A16, B1 to B7, C1 to C9, D1 to D4, E1 to E4, F1 to F9, G1 to G4, H1 to H3; a row groups the functions of one hold or one family); plus 3 helper families (1.3); 64 further lines of the same files belong to LA3, LA4 and LA5 (1.4); F7's FP functions touch `FP.*` under a hold another row opened (0 lines of their own).
- **Fields:** 69: 2.1: 23 `UserState` fields; 2.2: 17 `UThread` fields (11 are LA6's, `call` is LA3's, the five `fence_*` are LA5's); 2.3: 21 `Process` fields (all of them); 2.4: 8 other `OBJ0`-guarded structures (the FP bookkeeping's four maps and tables and `fp_bufs`, `KThread.user`, the three mirrors, `CLEANUP_HINT`), plus the lock-free ones listed so that nobody counts them.
- **Two-step pairs:** 36 (P1 to P36).
- **Open questions:** 10 (Q1 to Q10).
