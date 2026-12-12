---
id: OLF0
kind: slice
title: "The obj0-lifecycle epic (umbrella): processes, thread starts and teardown, the trap paths, FP, futexes, suspend, exceptions and the administrative calls without OBJ0"
area: kernel
horizon: long
complexity: H
change_risk: H
epic: obj0-lifecycle
blocked_by: []
refs: [OD326, OD312, OD313, OD316, OD329, OD335, OD337, Q-TAILDRAIN, SCHED-SMP-SPEC, KERNEL-V1-SPEC, LA6, LA7, docs/records/notes/2026-12-08-obj0-inventory-lifecycle.md, docs/records/notes/2026-12-08-lock-census.md, docs/prompts/lock-audit.md, docs/prompts/sync-scale.md]
---

**Purpose.** OD326 (1), (5) and (7): the lifecycle area's share of deleting `OBJ0`, from LA6's inventory and LA7's census, with the owner's answers of
2026-12-08 (1, 2, 6, 7, 10 above all). Read `docs/prompts/lock-audit.md` and `docs/prompts/sync-scale.md`.

LA6's area takes 1.69 million `OBJ0` takes in the gate's census (7.5 percent): `futex_unlock_pi` (1.00 per call), the FP trap (2.01), `thread_spawn`
(1.28), the slow return (0.56 per `return_tail`), `thread_exit`, `process_kill` (7.8), `job_kill` (21.1), `futex_wait` (1.20). Every process record,
the thread starts, the deferred teardowns, and the FP bookkeeping are under `OBJ0` (the CPU timer list is the registry epic's, ORG2).

**It starts when `obj0-memory` has landed** (OD337 (1): ledger-scale, mem-locks, thread-tables, registry, devices, memory, then this epic). It needs:
TTB1's table and the thread's own record (`PerHart::running_rec`), TTB3's user part, `THREAD` lock and per-thread flags, TTB2's per-thread donation,
LGS3's per-job locks and atomic ledger, the memory epic's lock-free fault path and walks, the registry epic's lock-free handle lookups, object creation
and cleanup, ORG4's `CallCx`, `free_of_obj0` and `AsCell::killed`/`exit_code`, ORG5's census paths (`fp_slow`, `return_tail`, `thread_end`,
`object_cleanup`), ODV1's `deferred::TEARDOWN` worker and `thread::wait_prepared` (the wait protocol, LA6 B7b, which `park_while_stopped`'s wait and
every wait loop here use).

## The children, in order

| # | Item | What | Size (lines of diff) | Review | Blocked by |
|---|---|---|---|---|---|
| 1 | OLF1 | The process record: state word and marks in the `AsCell`, the body under `PROC`, the table written under `PROCS`, exact backstops with per-hart stock, atomic ASIDs; `Process::start_sp` and `UserState::line` deleted | 1400-2000 | **Fable** | none (the epic starts after OMM0) |
| 2 | OLF2 | The trap paths: the slow return and the full trap with no lock, the FP and vector records per thread, the probes, the private futex calls, the thread-state calls | 1200-1800 | **Fable**; **smoke by hand after it** | OLF1 |
| 3 | OLF3 | The start in the record and the first run, teardown and the deferred teardowns on the deferred-work thread, the cleaning guards deleted | 1300-1900 | **Fable** | OLF2 |
| 4 | OLF4 | SUSPENDED strict; the exception channels; scheduling limits by a generation; the administrative calls; `hart_set_online` under `AIA` | 900-1400 | **Fable** | OLF3 |
| 5 | OLF5 | `object_wait` latches the signal that woke a waiter (added 2026-12-12 by the owner; not part of the `OBJ0` removal, no allow-list row) | 200-500 | **Fable** | OLF4 |

**Riskiest slice: OLF2** (it changes the trap's entry and return on every hart, and the FP save and load). The epic's one smoke started by hand is
after OLF2 merges (`gh workflow run ci.yml --ref epic/obj0-lifecycle`); the epic gate at the end is the other.

**The census 5.1 tidies.** `Process::start_sp` and `UserState::line` are deleted in OLF1. `thread::wait_until` and `Kernel::queues` (with `new_queue`,
`wake_one`, `wake_all`) were deleted in TTB1 (which ran before this epic), because TTB1 deletes `Kernel`, the struct that holds them.

## How each is checked

| Item | Host | Suite | QEMU only |
|---|---|---|---|
| OLF1 | `backstop_model`, `backstop_concurrency` (loom); `proc_state_model` (+ loom); `ptab_model` with shard writers; `asid_model` | `the_process_backstop_is_exact_with_stock_on_other_harts`; `process_calls_take_no_global_lock`; `a_spawn_racing_the_last_thread_exit_is_refused_or_counted` | none |
| OLF2 | `fp_model` (+ loom) | `private_futex_calls_take_no_global_lock`; `slow_returns_and_traps_take_no_global_lock`; `thread_state_calls_take_no_global_lock` | the checkpoint smoke |
| OLF3 | `proc_state_model` with the worker | `a_thread_runs_only_after_its_record_is_complete` (negative control `fault-start-after-wake`); `lifecycle_calls_take_no_global_lock`; `process_kill_of_a_created_process_returns_before_its_teardown` | none |
| OLF4 | `suspend_model` with the strict oracle | `suspended_rises_only_when_the_thread_has_stopped`; the job-channel, `sched_gen` and `admin_calls_take_no_global_lock` tests | none |

## The epic's acceptance (the census when it closes)

Every `OBJ0` row of LA7's section 4 "LA6" table that is still on the list, and the ones earlier epics relabelled to this epic, are gone from
LOCK-ALLOW.md, and the census of the epic gate shows no `OBJ0` take on those paths (every "takes no global lock" test runs ORG5's `census_noise()`):
- **OLF1** (8): `PROCESS_CREATE`, `PROCESS_START`, `PROCESS_SELF`, `PROCESS_CLONE_HANDLES`, `PROCESS_SUSPEND`, `PROCESS_RESUME`, `THREAD_SPAWN`,
  `OBJECT_GET_INFO` (its PROCESS and THREAD topics, ORG4's relabel).
- **OLF2** (7): `return_tail`, `fp_trap`, `fp_slow` (ORG5), `other_exception`, `page_fault_full` (OMM3's relabel: `raise_fault`), `THREAD_READ_STATE`,
  `THREAD_WRITE_STATE`. Relabelled `to go: IPF3`: `FUTEX_WAIT`, `FUTEX_LOCK_PI`, `FUTEX_UNLOCK_PI`, `FUTEX_REQUEUE` (the SHARED key's one take; with
  `FUTEX_WAKE`, which ORG4 relabelled).
- **OLF3** (4): `PROCESS_EXIT`, `PROCESS_KILL`, `THREAD_EXIT`, `thread_end` (ORG5). Relabelled `to go: ODL1`: `timer_interrupt` (its last takes are
  the test builds' timer probes, E4).
- **OLF4** (14): `THREAD_SET_SCHED`, `JOB_SET_SCHED`, `JOB_KILL`, `JOB_CREATE`, `JOB_SET_LIMITS`, `SYSTEM_SET_PLACEMENT`, `HART_SET_ONLINE`,
  `HART_INFO`, `SYSTEM_SUSPEND`, `PROCESS_EXCEPTION_CHANNEL`, `JOB_EXCEPTION_CHANNEL`, `EXCEPTION_RESUME`, `idle` (OMM4's relabel: `forget_hart`),
  `object_cleanup` (ORG5: the exception arm is the last). OLF4 also deletes `object_call`'s section (ORG4).
- Gone before this epic: `THREAD_INTERRUPT`, `THREAD_SUSPEND`, `THREAD_RESUME`, `THREAD_YIELD` (ORG5).

What stays for the last epic (ODL1): the kernel-mode trap's `bkl::lock` pair (a kernel page fault's, on the interrupted path), the timer probes (E4)
and the smp test's `do_work` (G4), the `bkl` re-takes of `reschedule` (G2), `boot`, `other_kernel_thread`, `DEBUG_STAT`: `bkl.rs` itself.

## Done

Every child merged with its review, the checkpoint smoke after OLF2 green, and the epic gate green. The manager closes the children and this item.

(blocks: IPF0, ODL0)
