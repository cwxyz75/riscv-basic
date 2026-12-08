---
id: TTB1
kind: slice
title: "thread-tables 1: one thread table of records read under the epoch, written under per-shard TT locks; switch, reap, wake, binding and every per-call lookup without a lock"
area: sched
horizon: long
complexity: H
change_risk: H
epic: thread-tables
blocked_by: [MLK0]
refs: [TTB0, OD315, OD326, OD276, OD337, LA6, LA7, CNT1, TR1, PK1, PK2, K3, K6, X3, GP1, SCHED-SMP-SPEC, docs/records/notes/2026-12-08-obj0-inventory-lifecycle.md, docs/records/notes/2026-12-08-lock-census.md, docs/prompts/sync-scale.md, docs/prompts/lock-audit.md]
---

**What.** OD315 (8) and SCHED-SMP-SPEC amendment 2026-12-06 (e) ("`TT` is not taken by a switch, a reap or a wake. Records are found under an
epoch. Insert and remove take a per-shard lock in the class's place"). The user part of the records (`UserState::threads`) is TTB3; donation is
TTB2. This slice builds the table and takes every lookup off `TT`.

**Today.** Two tables, both class `Tt`, one instance each:
- instance 0, `KERNEL` (`kernel/src/thread.rs:142`): `Kernel { threads: BTreeMap<Tid, KThread>, exits, queues }`; every accessor goes through
  `kernel()` (`thread.rs:355`), 44 take sites (LOCK-ALLOW's Sites row);
- instance 1, the scheduler's `KRqs::table` (`thread.rs:61`): `Tid -> Arc<Home>`, taken by `Sched2::home_of` (`kcore/src/sched_smp.rs:362`),
  which `read_record`, every wake (`wake_counted_on`, line 1545), `set_job`, `set_timer_slack`, `set_cpu_alarm`, `set_priority_on`,
  `set_effective_on`, `reap` (1685), `exit_on`, `in_transit` and the audits call.

**The four `TT` takes on every full-path call (census gap G2), pinned by reading.** The census shows exactly 4.00 `TT` per entry on 53 named calls
and all 51 unassigned numbers. The sequence every full-path syscall runs is `arch/riscv64/trap.rs:trap_handler_inner`, the `else if from_user &&
cause == 8` arm (line 654), and it takes instance 0 four times through `thread::user_binding` (`thread.rs:265`):
1. `user/trap.rs:user_syscall` (1628) calls `call_from_library_of_thread` (1524), which reads `user_binding(current())` (line 1529): the AB8 check.
2. `arch trap.rs:trap_body` (836) ends a user trap with `user::activate_current(frame)` (line 850); `activate_quick` reads `user_binding` (user
   `trap.rs:212`).
3. `activate_quick` then calls `activate_current_quiet` (`trap.rs:307`), which reads `user_binding` again (line 309).
4. Back in `trap_handler_inner`, the tail tests `!return_to_user_is_quiet(entry_epoch)` (arch `trap.rs:673`), which calls `activate_current_quiet`
   again (line 309).
`caller_pid`/`own_pid` (`user/mod.rs:165`) reads `user_binding` only when `cur_pid` is 0 (the thread slept), `current_space` (`trap.rs:406`) only in
copies, `obs_rec` only on hot waits: none is on an unassigned number's path. The higher figures on lifecycle calls (`thread_spawn` 8.65,
`process_exit` 10.3) add the spawn's insert, `set_obs_rec`, `set_fp_bufs` and the scheduler table's `home_of`s; `event_signal` 2.4 and
`channel_write` 1.5 are the waiter's wake (`home_of`) and its switch (`pick_next`, `reap_if_dead`). (Steps 2 to 4 also show the trap runs
`activate_current` twice; this slice does not change that, it makes both lock-free.)

**The design.**

1. **One table, `klock::ttab`.** A new pure module beside `klock::ptab`, with the same shape (OD276): `shards` shards, a power of two, four per hart
   rounded up (the process table's rule); thread `tid` in shard `tid & (shards - 1)` (thread ids come from one counter, `Sched2::alloc_tid`,
   `sched_smp.rs:299`, so consecutive spawns land on consecutive shards); 16 bucket lists per shard; a record is linked at its bucket's head with a
   `Release` store and read with `Acquire` at every link; a remove unlinks it (the predecessor's link takes the record's successor) and leaves the
   record's own link, so a reader standing on it walks on. **Thread ids do not change** (the sharded map, not a slot in the id: OD315 (8) leaves the
   choice; this keeps CNT1's counter, `MAX_TID`, `ff=tid:` and the PI word's 62 bits exactly as they are). Recorded in the epic's OD row.
   - **Readers** take no lock: `ttab::get(tid, &pin)` inside a `klock::kdomain` read section (the epoch OD276 uses for processes). The reference
     lives as long as the section; a section never spans a switch point (`klock::Held::check_switch_point` already refuses it).
   - **Writers** take the shard's lock: class **`Tt`**, kept at its place in the order (14: after `PI`, before `RQ`), **one instance per shard**
     (the instance number is the shard index). Never two (`Class::allows_two` loses `Tt`). Not taken in IRQ context (a reap is after a switch, a
     spawn is a call or a kernel thread). Under it nothing is taken and nothing is allocated: the record's room is made before (KT9).
   - **Reclamation**: a removed record is retired through the epoch (`klock::ptab::Retire`'s pattern, `KernelRetire`) and freed when every section
     that could have read its address has ended. What the record owns that is not memory (the kernel stack) is dropped by the remover after the
     unlink, as `drop_reaped` does today.
2. **The record, `ThreadRec`** (in `kernel/src/thread.rs`, boxed, one per thread, kernel and user):
   - immutable from insert: `tid`, `name`, `detached`, `ctx` (the `Box<Context>`: only the switch writes through it, and only for the thread it
     switches away from or to, which nobody else switches: TR1), `stack` (taken only by the thread's own `exit`, `thread.rs:2178`, and by the reap);
   - `home: Home` (the scheduler's home cell, today the `Arc<Home>` the scheduler table holds, `sched_smp.rs:1338`): the record holds it inline and
     the run queue's `ThreadSched` holds a `&'static`-lifetime pointer to it that is valid until `reap` (the record is retired after `reap`, so the
     pointer never dangles). Written only under the run-queue locks a migration or pull already holds (both harts' `RQ`), read with no lock;
   - `user: UserBindingCell`: the binding of `thread::bind_user`. **Written and read only by the thread itself** (`bind_user`'s one caller is
     `activate_current_slow_held` for `thread::current()`, user `trap.rs:270`; every reader asks for `thread::current()`), so it is a plain
     field of the thread's own record, read with no lock and no atomics; the switch (which takes `RQ`) orders a write on one hart before a read
     on the next. One other reader: `try_user_label` (panic handler) reads `pid` from another hart; `pid` is mirrored in an `AtomicU64` written
     with the binding (`Relaxed`; the panic report may see the old pid: allowed, display only);
   - `obs_rec: AtomicU32` (`u32::MAX`: none): written by `set_obs_rec` (for the caller itself, `waits.rs:67`, or for a retired thread,
     `lifecycle.rs:861`), read by the hot calls for the caller (`hot.rs:939, 1116, 1208`): `Relaxed` both ways (the value is the thread's own, and
     the retire writes it after the thread can make no call);
   - `fp_bufs: [AtomicUsize; 2]`: see 5;
   - `user_name: [AtomicU64; 4]` (the 32 bytes of `kcore::name::DisplayName`, word by word, `Relaxed`): **a reader may see a name torn between
     an old and a new one**; it is display only (NM1), so allowed; the doc comment says so;
   - the scheduler's own record (`ThreadSched`) stays in its home hart's run queue (`RQ`), as today.
   The record is paid for by `kcore::job::KERNEL_THREAD_BYTES` (the static assertion at `thread.rs:128` is rewritten for `ThreadRec`; KT13).
3. **The scheduler's table goes.** `kcore::sched_smp`'s `RunQueues::table()` (and `TableGuard`) are replaced by three trait methods the kernel
   implements on the new table: `home(tid) -> Option<usize>` (epoch read of the record's home; `None`: not in the table), `insert(tid, ...)` and
   `remove(tid)` (under the shard's `Tt`). `home_of` (`sched_smp.rs:362`) calls `home`; `read_record`'s retry (653) is unchanged: it reads the home,
   locks that hart's `RQ`, and re-checks `r.home.get() == h`, looking again when the record moved and answering `None` only when the record is gone
   from the table. The host models implement the trait with a sharded map and a model epoch.
4. **No `Tt` on these paths** (each reads the record under a pin taken and dropped inside the function):
   - `pick_next` (1316): the incoming context pointer, the guard checks and the incoming `fp_bufs` are read under the pin; the outgoing record
     is the running thread's. **Why the context outlives the pin:** the incoming thread is runnable (the scheduler chose it), and a record is
     removed only by `reap`, which requires `State::Exited` and not in transit; the running thread's own record cannot be reaped while it runs.
   - `reap_if_dead` (1248) and `reap_prev`: the dead test reads `detached` and the scheduler state; the remove takes the shard's `Tt`.
   - `home_of` and every `Sched2` caller of it (wakes, `set_job`, `set_timer_slack`, `set_cpu_alarm`, `set_priority_on`, `set_effective_on`,
     `exit_on`, `in_transit`).
   - `user_binding`, `bind_user`, `own_pid`, `current_space`, `call_from_library_of_thread`, `activate_quick`, `activate_current_quiet`: the
     running thread's own record, found through a per-hart pointer **`PerHart::running_rec`** (written by the switch beside `running`, with
     interrupts off): no lookup at all. This is what takes the four takes of G2 to zero.
   - `obs_rec`, `set_obs_rec`, `user_name`, `set_user_name`, `try_user_label` (the last with no lock at all: no try-lock, no order check), `user_frame_ptr`,
     `current_stack_top`, `current_stack_use`, `cpu_ns`'s home, `set_fp_bufs`.
   - `stall_names`, `report_threads`, `thread_count`, `tids`, `exited_unreaped`, `stacks_intact`, `debug_set_guard`: walk the shards under a pin
     (diagnostics; a walk may miss a thread inserted or removed meanwhile).
5. **`set_fp_bufs` (thread.rs:221).** Today it relies on `pick_next` writing `running` under `Tt` to update the copy on the hart running the thread.
   Its callers (`fp.rs:627, 826`) are the thread itself (its first use, its slow save or load, `thread_gone`) or a parked thread (`write_fp`,
   `write_vec` from `thread_write_state`, which requires the target stopped and parked). New rule: the record's `fp_bufs` is stored with `Release`;
   if the target is the calling thread, this hart's `run_fp_bufs` is stored too (it runs here); a parked target runs nowhere, and `pick_next`
   loads the record's `fp_bufs` with `Acquire` into the hart's copy when it switches the thread in (as now). The walk over every hart (lines 228 to 234)
   is deleted. A comment cites P23 of LA6: the claim names the thread, the box is freed only by the thread's own `thread_gone` after it cleared the
   pointer.
6. **Insert and remove.** `register_kthread_inner` (1011) inserts the record under the shard's `Tt` after `Sched2::spawn_on_clocked` made the
   scheduler record (the scheduler's insert into its table becomes the same insert: one table); `join_scheduler` (496) inserts the idle
   thread; `reap` (`sched_smp.rs:1685`) takes the shard's `Tt`, removes the scheduler record under the home hart's `RQ` inside it (`Tt` before `RQ`
   is the order today: legal), unlinks the table record, lets both go, and only then drops the stack (`drop_reaped`, as now);
   `thread::join` (2210) removes a joined thread the same way; `exit` (2149) takes no `Tt` (the stack it frees early is its own record's).
   `Kernel::exits` (the joiners' waiters) moves to the record of the thread being joined (a `Waiters2` per record, used only by `join`).
7. **Tidy: the test-only queues (census 5.1, LA6 Q8).** `Kernel::queues`, `new_queue` (2253), `wait_until` (2466), `wake_one` (2494), `wake_all`
   (2507) have no caller outside `kernel/src/sched_tests.rs`. They go with `Kernel`: the tests that use them are rewritten on `join` and the
   park protocol, or deleted if they test nothing else. The LOCK-ALLOW Sites entries `thread::wait_until` and `wait_until@kernel/src/thread.rs` go.
8. **Invariants.** TR1 (a thread switched away from is not run elsewhere until its context is saved) and K3 are unchanged: `prev`, `in_transit`
   and `switch_done` are per-hart and scheduler state. PK1 and PK2 are unchanged (the park word is the scheduler's). New row in INVARIANTS (with
   its check): **TT1** "a thread record is reachable from the table from its insert until its reap; a reader inside an epoch section never sees a
   freed record; only the record's own thread writes its binding".

**Two-step pairs (LA6).** None of P1 to P36 is closed here; P6 and P23 are touched: P6's order is kept (the kernel record is inserted before the new
thread can run, because `spawn_on_clocked` makes it runnable only after the insert: the insert moves **before** `note_resched`'s wake, inside
`register_kthread_inner`); P23 by item 5.

**Allow-list.** All 166 `TT` rows except those of the paths that insert or remove: kept, with `Allowed by` changed from `to go: TTB1` (or `OD328`) to
`OD315 (8)`: `THREAD_SPAWN`, `PROCESS_START`, `switch_reap`, `boot`, `other_kernel_thread`, `path_200`, `path_201`. The other 159 rows are
deleted, `SYSCALL_n` (51), `return_tail`, `fp_trap`, `timer_interrupt`, `device_interrupt`, `page_fault_full`, `page_fault_quiet`, `other_exception`,
`call_tail_drain`, `collector`, `idle` and every named call but the two above included. (`PROCESS_EXIT`, `THREAD_EXIT`, `PROCESS_KILL`, `JOB_KILL`,
`PROCESS_CREATE` lose their rows: a dying thread's record is removed by the reap on `switch_reap`, not on the call.) The Sites row's count falls
from 44 to the new entry points' count (`ttab` insert and remove: the PR states the number).

**What the later epics use from here (OD337 (1): this epic now runs before the `OBJ0` area epics).** The running thread's own record through
`PerHart::running_rec` with no lookup and no lock: `user_binding`, `own_pid` (never 0 for a user thread, unlike the hart's `cur_pid`), `current_space`;
any other thread's record by `ttab::get` under a pin, with no `TT`. ORG4's `CallCx` takes the caller's pid from `own_pid`; OMM3 builds on `CallCx`;
TTB3 puts the user part and the interrupt flag in the record. The observer record index (`set_obs_rec`/`obs_rec`) stays readable with no lock from the
thread and from `obs_retire`; `prepare_block_on`, `cancel_block_on` and `sleep_until_on` stay callable with interrupts off and nothing held (ODV1's
`wait_prepared`, ORG4's wait protocol).

**Acceptance, written first.**
- Host: `klock/tests/ttab_model.rs`: random inserts, removes and lookups against a `BTreeMap` reference; every lookup answers what the reference
  answers at its linearisation point. `klock/tests/ttab_concurrency.rs` (loom): a lookup racing a remove and a retire never reads a freed record.
  Negative control: free without the epoch (loom finds the use after free).
- Host: `kcore/tests/sched2_kernel_walk.rs` and `sched2_smp_model.rs` run with the trait's `home` (lock-free) in place of `table()`; the audits are
  unchanged. Negative control: a `home` that answers `None` for a moving record (the model's lost wake appears).
- Suite `full_path_calls_take_no_thread_table_lock` (new, `user/tests`): with the census cells of `debug_stat` 351 to 353, 1,000 calls each of
  `object_signals`, `handle_duplicate` and an unassigned number (`SYSCALL_2`) on two harts take **zero** `TT` (it fails today with 4.00 per call).
- Suite `switches_and_wakes_take_no_global_lock`: 2,000 futex ping-pong round trips between two threads on two harts show zero `TT` takes
  (fails today with at least three per round trip).
- The thread, kill, suspend, migration, hart-offline and stack-guard suites stay green; the census check of the smoke run passes with the trimmed
  rows (any `TT` take on a deleted path fails the boot).

**Review.** **Fable**, in this PR. **Smoke checkpoint** after it merges (`gh workflow run ci.yml --ref epic/thread-tables`): the epic's one smoke.
**PR.** One PR into `epic/thread-tables`.

(blocks: TTB2, TTB3)
