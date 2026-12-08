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
refs: [OMM0, ODV1, ORG4, ORG3, MLK3, OD326, OD312, OD337, OD253, OD254, OD290, OD291, T207, T317, T321, T324, KSC6, HOT1, Q-TAILDRAIN, SCHED-SMP-SPEC, docs/records/notes/2026-12-08-obj0-inventory-memory.md, docs/records/notes/2026-12-08-lock-census.md]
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
  (`is_nonpaged`, `swap_any_covers`): LGS3's atomic counters, no lock. The passes run under MLK3's census path `reclaim_pass` when a refused call
  runs them (`retry_after_reclaim`, `swap_make_room`) and under `idle` when the idle loop does.
- `swap_step`'s `swap_flush_all` (`calls.rs:771`) flushes each area in `AREA_OBJ` under its own pager's `OBJ` (OMM1); `swap_out_page`'s
  stage (`:802`) is OMM1's `swap_out_stage`. No `locked_state` is left in either.
- `swap_make_room` (`calls.rs:833`, M38): `killed_now` is ORG4's lock-free read; the caller's job is `CallCx`'s (ORG4, OMM3);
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
- it is exactly what the hold gave: `locked_state` is `bkl::section` (since LA1; it was `irq::without`), interrupts off, and the lock's only other effect, keeping other
  harts out of `OBJ0`, is not needed (the VMO's busy mark keeps them off the VMO);
- the longest stretch is unchanged (16 visits and their shootdowns, KW1's bound, OD290): the shootdowns already run with interrupts
  off inside the hold today, so the IPI handshake is already safe there;
- a lent priority (the second option) does not stop a preemption, it only shortens it; and letting the busy mark survive a switch
  (the third) is what the comment rejects: a pager's supply and a mapping of the VMO would answer RETRY until the thread ran again.

## 3. The drain and the notices on the deferred-work thread

`calls::cow_sync` (`calls.rs:1524`) keeps only `copy_sync` (the thread's own copies; `iommu::drain` left it in ODV1). Two static items on ODV1's
`deferred::MEMORY` queue replace the rest (ODV1 1.1 and 1.2: queued with `queue_and_kick` from any context, allocation-free, run in queue order by the
memory worker under its census path `memory_worker`):

- **`DRAIN_WORK`.** Queued where `tell_store` sets `DRAIN_PENDING` (`kernel/src/vmofam.rs:806`), **after the section's locks are let
  go** (`Session::end` queues what `tell_store` reported). Its run is a loop of **units** (ODV1 1.4: the drain is the plan's one helpable work): a
  unit pops one dying family from MLK3's dying queue under one short hold of `VMOSTORE` (the pop is the claim; ODV1 1.4), pushes it back after its
  step if it has more and runs `vmofam::drain_step(RANGE_STEP)` on it
  **with interrupts off and no switch point** (the family's `VMO` held for the step; the step is bounded by `RANGE_STEP` pages), counted in the kind's
  `inflight` from the pop to the end; then `irq::window()`; the run returns `More` after 16 units (so it interleaves with the other items) and `Done`
  when the queue is empty. **Takes**: `VMOSTORE` (MLK3: its consumer; the row `VMOSTORE memory_worker`, exception 2, added here, moved from
  `call_tail_drain`), the dying family's `VMO`, the ledger's credits (LGS3's atomics), frames through the caches (refills). No `OBJ0`, no `AS`.
- **`NOTICE_WORK`.** Queued where `tell_store` sets `NOTICE_PENDING` (`vmofam.rs:811`), after the section's locks. Runs
  `ksys::pager::pager_send_notices` (`ksys/src/pager.rs:832`) rewritten over OMM1's state: pop a notice (`VMOSTORE` consumer, the
  family's `VMO`), end the section, the pager's `OBJ` (`alive`, the claim), the write by `end_obj` (the channel's two `OBJ`s,
  `PORTQ` if a port is bound, the message's charge), `notice_undelivered` on a failure (the family). No `OBJ0`. Not helpable; nobody waits for it.
- **Teardown's own drain** (`kernel/src/user/lifecycle.rs:493`, `calls::drain_dying()` after `teardown_vmos`; re-review minor 2): replaced by a queue
  of `DRAIN_WORK` (`queue_and_kick`); the teardown does not drain on its own path, so `thread_end` and `teardown_worker` show no `VMOSTORE`. A
  teardown's pages come back when the memory worker has drained them, as a close's do.
- **Deleted with them:** `NOTICE_PENDING` (the item's flag is the only signal; its readers in `page_fault_quiet`, `trap.rs:1325`, and
  `hot.rs:enter` go), `cowsync::Owed`'s drain duty (`owe_drain`, `drain_owed`, `take_drain`, `put_back_drain`, HOT1) and
  `drain_dying`'s "caller holding the BKL" branch. The quiet fault and the hot calls no longer fall back for a notice or a drain.
- **What "closed" means now (owner answer 1).** A close of a VMO's last reference returns before its pages are freed; the VMO is gone
  at once (its id answers BAD_HANDLE) and its frames and charge come back when the thread has drained it. **A refusal for want of
  room while a drain is pending helps it** (exception 2 of amendment (e): a creating call helps a background thread only when short of
  room), by ODV1 1.4's contract, with no refusal and no spin: a call in `commit_pages`'s list (`trap.rs:2065`) or a creating call (`is_creating`)
  that answers NO_MEMORY or QUOTA while `DRAIN_PENDING` is set reads `DRAINS_QUEUED` (a count of dying ranges ever queued) as its goal, then pops and
  runs units itself (`irq::window()` between them) while the queue is not empty; when it is empty and `inflight > 0` (units running, interrupts off,
  on other harts), it sleeps on the memory kind's completion (`wait_completion`) until `inflight == 0`; it stops when `DRAINS_DONE >= goal` (ranges
  queued after its refusal are not its to wait for: the bound). Then the call is made again once, before `retry_after_reclaim`'s pass. A unit run by
  a helper is the same unit the worker would run, so the worker never waits for a helper and a helper never waits for a preempted worker (a unit is
  never preempted). The help's takes are counted under `memory_worker` (`census::enter_off`), whose `VMOSTORE` row is exception 2; so it adds no row to
  the calls. SYSCALLS.md (`handle_close`, `object_get_info`'s JOB topic) says that a job's charge for
  a closed VMO falls when the drain has run, and that a refusal is reported only after the drain (reference, changed with the code).

## 4. Room waits (F6, M43)

Done by ORG4 before this epic: `UserState::room_waits` is the call's `CallCx::room`, and `room_restart`'s kill check is ORG4's lock-free
`killed_now`. Nothing is left here; `Registry::short` (P11's first half) and `collector::help` are the registry's (LA3).

## 5. The rest

- **`user::destroyed`'s VMO arm** (ORG1): `vmofam::release_vmo` opens no `OBJ0` section of its own; it runs in the destroyer's context under ORG5's
  `object_cleanup` path.
- **M46 `ledger::read`** (`kernel/src/ledger.rs:325`, `read_processes` at `:217`): the processes are read from the process table's
  index, not from `UserState::procs`, by ORG3's `klock::ptab::Shared::next_at_or_after` (the plan's one ordered walk of the process table; no
  `for_each` is added) inside a pin, each header's space cell giving `root` and `published_tables`, **with the other harts paused** (MLK1's audit pause,
  `kernel/src/pause.rs`), so the reading is consistent with no `OBJ0`. `debug_stat` 230 and the idle loop's debug audit use it.
- **M47, M48** (`kernel/src/user/mod.rs:pager_leftovers`, `job_ledger`; tests): the live pager objects and their linked waiters (each
  pager's `OBJ`), and the registry epic's settle; no `OBJ0`.
- **X5** (boot: `kobjects.rs:write_with_vmo`, `ktable_readonly_vmo`, `trap.rs:retain_dtb`): boot sites, group G; the last epic's.

## Allow-list rows

- **Removed:** `OBJ0 reclaim_pass` (MLK3's path: the passes a refused call runs); `call_tail_drain` with every class's row (`OBJ0`, `VMOSTORE`
  relabelled `to go: OMM4` by MLK3, and any other the list still holds): the path is deleted with its census constant, since the drain and the notices
  are on `memory_worker` and `iommu::drain` left in ODV1.
- **Relabelled:** `OBJ0 idle` -> `to go: OLF4` (the passes take none after this PR; `hart_idle_step`'s `forget_hart` still does, OLF4).
- **Added** (moved takes, amendment (j)): `VMOSTORE memory_worker` (exception 2), from `call_tail_drain`. No other class: the drain's frames, heap
  and ledger work are refills or atomics.
- Sites: the entry point `reclaim_section` leaves the `OBJ0` list; the count drops by M33 to M36, M38, M39, M46 to M48 (the PR states the number).

## Requirements from other epics (fix plan, 2026-12-08)

Collected from the planners' cross-epic notes; each is part of this ticket.
- **Residues for ODL1**: the boot sites of X5 (`kobjects.rs:write_with_vmo`, `ktable_readonly_vmo`, `trap.rs:retain_dtb`); the `assert!(!bkl::holds())`
  lines in `reclaim_pass`, `swap_pass` and `swap_make_room` go with `bkl` (ODL2); `bkl::released` has no memory caller after OMM3.
- **Rows for the lifecycle epic**: `idle` relabelled `to go: OLF4` (above); `page_fault_full` was relabelled `to go: OLF2` by OMM3.
- Its suite tests run ORG5's `census_noise()` in their window.

## Acceptance, written first

- **Suite** `refused_commit_helps_the_drain`: a job at its quota closes a 32 MiB VMO and at once creates another of 32 MiB: the create
  succeeds (the help). Negative control: a kernel built with `fault-omm4-no-help` answers QUOTA. And the review's M3 case: the same with a
  hog at priority 20 on every hart (the memory worker at 8 never runs) and the creating thread at priority 30, above the hog: the create still
  succeeds within 2 s (the helper ran the units itself). And `close_returns_before_the_drain`:
  the close of a 256 MiB VMO returns with `DRAIN_PENDING` still up (a `debug_stat` reading of it, the next free number), and within one
  second the job's charge has fallen by the VMO's pages.
- **Suite** `notices_run_off_the_call_tail`: 1,000 first stores to clean pages of a user pager's VMO; the pager receives the
  notices; `memory_worker`'s entries rise, no call path shows a `VMOSTORE` take, and the `OBJ0` cell of `page_fault_quiet` does not move.
- **Suite** `passes_take_no_obj0`: under memory pressure with swap attached, 200 `vmo_commit` calls that need a reclaim pass and a
  swap-out, with ORG5's `census_noise()` in the window; the `OBJ0` cells of `VMO_COMMIT` and `reclaim_pass` do not move, and `reclaim_pass`'s
  entries rise (the control that the passes ran).
- **Debug assertion** for O2: no switch point inside a drop's stretch; negative control: a kernel built with
  `fault-omm4-point-in-drop` (a `between.point()` inside `reclaim_drop_hold`) panics in the reclaim suite.
- The reclaim, swap, pressure, memd, ledger-audit (`debug_stat` 230) and leak-oracle checks stay green.

**Review.** **Fable**, in this PR (a stretch with interrupts off in place of a lock, the deferred items, a contract change of
`handle_close`). **PR.** One PR into `epic/obj0-memory`.
