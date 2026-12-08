---
id: OMM4
kind: slice
title: "obj0-memory 4: reclaim and swap passes with no OBJ0 (a drop's hold with interrupts off and no lock), the drain and the dirty notices on the deferred-work thread, room waits in the call's frame, the ledger's read and the test helpers"
area: kernel
horizon: long
complexity: M
change_risk: H
epic: obj0-memory
blocked_by: [OMM3]
refs: [OMM0, OD326, OD312, OD253, OD254, OD290, OD291, T207, T317, T321, T324, KSC6, HOT1, Q-TAILDRAIN, SCHED-SMP-SPEC, docs/records/notes/2026-12-08-obj0-inventory-memory.md, docs/records/notes/2026-12-08-lock-census.md]
---

**What.** LA5's rows M33 to M36, M38, M39, M43, M46 to M48, the `bury` VMO arm, F6, the pair P9 and question O2; and `calls::cow_sync`'s
`drain_dying` and `send_notices` off the call tail (owner answer 1, census record 2.5). After it, no memory path opens an `OBJ0`
section. **No new lock.**

## 1. The passes (M33 to M36, M38)

- `reclaim_section(own, f)` and `reclaim_in` (`kernel/src/user/calls.rs:589`, `:598`) become `pass_section(own, f)`: interrupts off,
  `AsLocks::of(pid)` (a walker's share through the index, PT2) when `own` is set, else none, `vmofam::Session::local()`, and OMM3's
  `ksys::MemCtx`. `ksys::reclaim::reclaim_pick`, `reclaim_age_next`, `reclaim_settle`, `reclaim_begin`, `reclaim_end`,
  `reclaim_drop_all`, `reclaim_drop_hold` (`ksys/src/reclaim.rs:85` to `:256`) and `ksys::swap::swap_pick`, `swap_settle`,
  `swap_out_begin`, `swap_unmap_next` (`ksys/src/swap.rs:286` to `:333`) take a `MemCtx`. `swap_pick`'s closure reads the ledger
  (`is_nonpaged`, `swap_any_covers`): `JOBS`, then LGS3's per-job counters.
- `swap_step`'s `swap_flush_all` (`calls.rs:771`) flushes each area in `AREA_OBJ` under its own pager's `OBJ` (OMM1); `swap_out_page`'s
  stage (`:802`) is OMM1's `swap_out_stage`. No `locked_state` is left in either.
- `swap_make_room` (`calls.rs:833`, M38): `killed_now` is the caller's `ending()`; the caller's job is OMM3's `Caller::job`;
  `room_area` is OMM1's. The `assert!(!bkl::holds())` lines of `reclaim_pass`, `swap_pass` and `swap_make_room` stay until the last
  epic deletes `bkl`.
- **P9.** Every part of a step reads and writes only the family (under its `VMO`) and, at the stage, one area under its pager's `OBJ`
  (OMM1) and the ledger; an area that died or a slot taken meanwhile makes the stage `GivenUp` or `Full`, which the caller tolerates
  (fix (c), as today).

## 2. O2: the drop's hold without `OBJ0`

`reclaim_drop` (`calls.rs:657`) holds `OBJ0` across up to `DROP_HOLD_VISITS` = 16 owner visits so that "no switch point parks the
thread with the VMO busy and its frames detached". Of the inventory's three options, **this ticket takes the first: the hold is a
stretch with interrupts off and no lock.** `reclaim_drop` calls `irq::save_and_disable()`, runs `reclaim_drop_hold` with a
`DropSections` whose `section` is `pass_section` without its own interrupt toggling, then `irq::restore`, then `between.point()`;
nothing inside the stretch is a switch point (a debug kernel asserts it: `percpu.no_switch` raised for the stretch, checked by
`thread::preempt_point` and `irq::window`). Why this one:
- it is exactly what the hold gave: `locked_state` is `irq::without`, interrupts off, and the lock's only other effect, keeping other
  harts out of `OBJ0`, is not needed (the VMO's busy mark keeps them off the VMO);
- the longest stretch is unchanged (16 visits and their shootdowns, KW1's bound, OD290): the shootdowns already run with interrupts
  off inside the hold today, so the IPI handshake is already safe there;
- a lent priority (the second option) does not stop a preemption, it only shortens it; and letting the busy mark survive a switch
  (the third) is what the comment rejects: a pager's supply and a mapping of the VMO would answer RETRY until the thread ran again.

## 3. The drain and the notices on the deferred-work thread

`calls::cow_sync` (`calls.rs:1524`) keeps only `copy_sync` (the thread's own copies) and `iommu::drain` until the devices epic moves
that. Two static deferred items replace the rest (the devices epic's interface: "queue a work item to the deferred-work thread; the
thread runs it under the locks it names"; a static item with an atomic queued flag, so queueing allocates nothing and takes no lock):

- **`DRAIN_WORK`.** Queued where `tell_store` sets `DRAIN_PENDING` (`kernel/src/vmofam.rs:806`), **after the section's locks are let
  go** (`Session::end` queues what `tell_store` reported). Runs `vmofam::drain_step(RANGE_STEP)` until it says no more, with
  `irq::window()` between steps. **Takes**: `VMOSTORE` (MLK3: only its consumers), the dying family's `VMO`, the ledger's credits
  (`JOBS`, then LGS3's counters), `FRAME`/`PALLOC` as MLK1 and MLK2 leave them (frees through the caches), `HEAP` in refills. No
  `OBJ0`, no `AS`.
- **`NOTICE_WORK`.** Queued where `tell_store` sets `NOTICE_PENDING` (`vmofam.rs:811`), after the section's locks. Runs
  `ksys::pager::pager_send_notices` (`ksys/src/pager.rs:832`) rewritten over OMM1's state: pop a notice (`VMOSTORE` consumer, the
  family's `VMO`), end the section, the pager's `OBJ` (`alive`, the claim), the write by `end_obj` (the channel's two `OBJ`s,
  `PORTQ` if a port is bound, the message's charge), `notice_undelivered` on a failure (the family). No `OBJ0`.
- **Deleted with them:** `NOTICE_PENDING` (the item's flag is the only signal; its readers in `page_fault_quiet`, `trap.rs:1325`, and
  `hot.rs:enter` go), `cowsync::Owed`'s drain duty (`owe_drain`, `drain_owed`, `take_drain`, `put_back_drain`, HOT1) and
  `drain_dying`'s "caller holding the BKL" branch. The quiet fault and the hot calls no longer fall back for a notice or a drain.
- **What "closed" means now (owner answer 1).** A close of a VMO's last reference returns before its pages are freed; the VMO is gone
  at once (its id answers BAD_HANDLE) and its frames and charge come back when the thread has drained it. **A refusal for want of
  room while a drain is pending helps it** (exception 2 of amendment (e): a creating call helps a background thread only when short of
  room): a call in `commit_pages`'s list (`trap.rs:2065`) or a creating call (`is_creating`) that answers NO_MEMORY or QUOTA while
  `DRAIN_PENDING` is set runs `drain_dying()` itself (with `irq::window()` between steps, until `DRAIN_PENDING` clears) and is made
  again once, before `retry_after_reclaim`'s pass. The help's takes are counted under the deferred thread's census path (as
  `cow_sync` counts the drain under `call_tail_drain` today, `census::enter_off`), which the allow-list already allows under
  exception 2; so it adds no row to the calls. SYSCALLS.md (`handle_close`, `object_get_info`'s JOB topic) says that a job's charge for
  a closed VMO falls when the drain has run, and that a refusal is reported only after the drain (reference, changed with the code).

## 4. Room waits (F6, M43)

`UserState::room_waits` (`ksys/src/state.rs:134`) is the calling thread's own, and lives only from `room_decide` to the last
`room_restart` of one system call. It becomes a local `RoomWait` in `trap.rs:syscall` (`:2017`), passed by `&mut` through
`dispatch_call` to `room_decide` (`:2431`) and to `room_restart` (`:2393`). The field and its removal in `unregister_thread`
(`state.rs:734`) are deleted. `room_restart`'s `killed_now` is the caller's `ending()`. `Registry::short` (P11's first half) and
`collector::help` are the registry's (LA3).

## 5. The rest

- **`bury`'s VMO arm** (`wake.rs:bury`): `vmofam::release_vmo` opens no `OBJ0` section of its own; it runs wherever the registry epic
  runs `bury`.
- **M46 `ledger::read`** (`kernel/src/ledger.rs:325`, `read_processes` at `:217`): the processes are read from the process table's
  index, not from `UserState::procs`: a new `klock::ptab::Shared::for_each(section, f)` over the shards and buckets inside a pin,
  each header's space cell giving `root` and `published_tables`, **with the other harts paused** (MLK1's audit pause,
  `kernel/src/pause.rs`), so the reading is consistent with no `OBJ0`. `debug_stat` 230 and the idle loop's debug audit use it.
- **M47, M48** (`kernel/src/user/mod.rs:pager_leftovers`, `job_ledger`; tests): the live pager objects and their linked waiters (each
  pager's `OBJ`), and the registry epic's settle; no `OBJ0`.
- **X5** (boot: `kobjects.rs:write_with_vmo`, `ktable_readonly_vmo`, `trap.rs:retain_dtb`): boot sites, group G; the last epic's.

## Allow-list rows removed

`OBJ0`: `VMO_READ`, `VMO_WRITE`, `VMO_COMMIT`, `VMO_CREATE_CHILD`, `VMO_SET_SIZE` (5). `idle`: the passes' takes go (5.6 million in
the gate run); the row leaves if LA6's `hart_idle_step` takes none by then, else it is relabelled `to go: <lifecycle ticket>`.
`page_fault_full`: relabelled `to go: <lifecycle ticket for raise_fault>` (M32 only). `call_tail_drain`: the row of every class
leaves with the path itself in whichever of this PR and the devices epic's `iommu::drain` PR lands second. Sites: the entry point
`reclaim_section` leaves the `OBJ0` list; the count drops by M33 to M36, M38, M39, M43, M46 to M48 (the PR states the number).

## Requirements from other epics (fix plan, 2026-12-08)

Collected from the planners' cross-epic notes; each is part of this ticket.
- **`call_tail_drain`**: when `DRAIN_WORK` and `NOTICE_WORK` are on the worker, `census::path::CALL_TAIL_DRAIN` is deleted with its remaining rows (`OBJ0`, `VMOSTORE`, `FRAME`, `PALLOC`, `HEAP`, `TT`).
- **Residues for ODL1**: the boot sites of X5 (`kobjects.rs:write_with_vmo`, `ktable_readonly_vmo`, `trap.rs:retain_dtb`); the `assert!(!bkl::holds())` lines in `reclaim_pass`, `swap_pass` and `swap_make_room` go with `bkl` (ODL2); `bkl::released` has no memory caller after OMM3.
- **Rows for the lifecycle epic**: `page_fault_full` (`trap.rs:raise_fault`'s exception delivery, M32) relabelled `to go: OLF2`; `idle`, if `hart_idle_step` still takes `OBJ0`, relabelled `to go: OLF4`.

## Acceptance, written first

- **Suite** `refused_commit_helps_the_drain`: a job at its quota closes a 32 MiB VMO and at once creates another of 32 MiB: the create
  succeeds (the help). Negative control: a kernel built with `fault-omm4-no-help` answers QUOTA. And `close_returns_before_the_drain`:
  the close of a 256 MiB VMO returns with `DRAIN_PENDING` still up (a `debug_stat` reading of it, the next free number), and within one
  second the job's charge has fallen by the VMO's pages.
- **Suite** `notices_run_off_the_call_tail`: 1,000 first stores to clean pages of a user pager's VMO; the pager receives the
  notices; the census path `call_tail_drain` has no entries during the test, and the `OBJ0` cell of `page_fault_quiet` does not move.
- **Suite** `passes_take_no_obj0`: under memory pressure with swap attached, 200 `vmo_commit` calls that need a reclaim pass and a
  swap-out; the `OBJ0` cells of `VMO_COMMIT` and `idle` (idle: only if the lifecycle part is done; else the test reads `idle`'s
  `VMO` takes as the control that the passes ran) do not move.
- **Debug assertion** for O2: no switch point inside a drop's stretch; negative control: a kernel built with
  `fault-omm4-point-in-drop` (a `between.point()` inside `reclaim_drop_hold`) panics in the reclaim suite.
- The reclaim, swap, pressure, memd, ledger-audit (`debug_stat` 230) and leak-oracle checks stay green.

**Review.** **Fable**, in this PR (a stretch with interrupts off in place of a lock, the deferred items, a contract change of
`handle_close`). **PR.** One PR into `epic/obj0-memory`.
