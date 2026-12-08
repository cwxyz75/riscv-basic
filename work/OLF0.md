---
id: OLF0
kind: slice
title: "The obj0-lifecycle epic (umbrella): processes, thread starts and teardown, the trap paths, FP, futexes, suspend, exceptions and the administrative calls without OBJ0"
area: kernel
horizon: long
complexity: H
change_risk: H
epic: obj0-lifecycle
blocked_by: [TTB0]
refs: [OD326, OD312, OD313, OD316, OD329, Q-TAILDRAIN, SCHED-SMP-SPEC, KERNEL-V1-SPEC, LA6, LA7, docs/records/notes/2026-12-08-obj0-inventory-lifecycle.md, docs/records/notes/2026-12-08-lock-census.md, docs/prompts/lock-audit.md, docs/prompts/sync-scale.md]
---

**Purpose.** OD326 (1), (5) and (7): the lifecycle area's share of deleting `OBJ0`, from LA6's inventory and LA7's census, with the owner's answers of
2026-12-08 (1, 2, 6, 7, 10 above all). Read `docs/prompts/lock-audit.md` and `docs/prompts/sync-scale.md`.

LA6's area takes 1.69 million `OBJ0` takes in the gate's census (7.5 percent): `futex_unlock_pi` (1.00 per call), the FP trap (2.01), `thread_spawn`
(1.28), the slow return (0.56 per `return_tail`), `thread_exit`, `process_kill` (7.8), `job_kill` (21.1), `futex_wait` (1.20). Every process record,
the thread starts, the deferred teardowns, and the FP bookkeeping are under `OBJ0` (the CPU timer list is the registry epic's, ORG2).

**It starts when `thread-tables` has landed** (OD326 (7): registry, devices and memory, then `thread-tables`, then this epic). It needs: TTB1's table
and the thread's own record (`PerHart::running_rec`), TTB3's user part and `THREAD` lock, TTB2's per-thread donation, LGS3's per-job locks and atomic
ledger, the memory epic's lock-free fault path and walks, the registry epic's lock-free handle lookups, object creation and cleanup, and the
deferred-work thread of Q-TAILDRAIN's answer, and **the registry epic's wait-protocol design (ORG)** for `wait_deadline_registered` (LA6 B7b), which
`park_while_stopped`'s wait and every wait loop here use as that epic leaves it.

## The children, in order

| # | Item | What | Size (lines of diff) | Review | Blocked by |
|---|---|---|---|---|---|
| 1 | OLF1 | The process record: state word and marks in the `AsCell`, the body under `PROC`, the table written under `PROCS`, exact backstops with per-hart stock, atomic ASIDs; `Process::start_sp` and `UserState::line` deleted | 1400-2000 | **Fable** | none (the epic starts after TTB0) |
| 2 | OLF2 | The trap paths: the slow return and the full trap with no lock, the FP and vector records per thread, the probes, the private futex calls, the thread-state calls | 1200-1800 | **Fable**; **smoke by hand after it** | OLF1 |
| 3 | OLF3 | The start in the record and the first run, teardown and the deferred teardowns on the deferred-work thread, the cleaning guards deleted | 1300-1900 | **Fable** | OLF2 |
| 4 | OLF4 | SUSPENDED strict; the exception channels; scheduling limits by a generation; the administrative calls; `hart_set_online` under `AIA` | 900-1400 | **Fable** | OLF3 |

**Riskiest slice: OLF2** (it changes the trap's entry and return on every hart, and the FP save and load). The epic's one smoke started by hand is
after OLF2 merges (`gh workflow run ci.yml --ref epic/obj0-lifecycle`); the epic gate at the end is the other.

**The census 5.1 tidies.** `Process::start_sp` and `UserState::line` are deleted in OLF1. `thread::wait_until` and `Kernel::queues` (with `new_queue`,
`wake_one`, `wake_all`) were deleted in TTB1, because TTB1 deletes `Kernel`, the struct that holds them.

## How each is checked

| Item | Host | Suite | QEMU only |
|---|---|---|---|
| OLF1 | `backstop_model`, `backstop_concurrency` (loom); `proc_state_model` (+ loom); `ptab_model` with shard writers; `asid_model` | `the_process_backstop_is_exact_with_stock_on_other_harts`; `process_calls_take_no_global_lock`; `a_spawn_racing_the_last_thread_exit_is_refused_or_counted` | none |
| OLF2 | `fp_model` (+ loom) | `private_futex_calls_take_no_global_lock`; `slow_returns_and_traps_take_no_global_lock`; `thread_state_calls_take_no_global_lock` | the checkpoint smoke |
| OLF3 | `proc_state_model` with the worker | `a_thread_runs_only_after_its_record_is_complete` (negative control `fault-start-after-wake`); `lifecycle_calls_take_no_global_lock`; `process_kill_of_a_created_process_returns_before_its_teardown` | none |
| OLF4 | `suspend_model` with the strict oracle | `suspended_rises_only_when_the_thread_has_stopped`; the job-channel, `sched_gen` and `admin_calls_take_no_global_lock` tests | none |

## The epic's acceptance (the census when it closes)

Every `OBJ0` row of LA7's section 4 "LA6" table is gone from LOCK-ALLOW.md, and the census of the epic gate shows no `OBJ0` take on those paths:
`FUTEX_UNLOCK_PI`, `fp_trap`, `THREAD_SPAWN`, `return_tail`, `THREAD_EXIT`, `PROCESS_KILL`, `JOB_KILL`, `FUTEX_WAIT`, `PROCESS_CREATE`, `JOB_CREATE`,
`PROCESS_SELF`, `PROCESS_EXIT`, `FUTEX_LOCK_PI`, `PROCESS_START`, `PROCESS_CLONE_HANDLES`, `JOB_SET_LIMITS`, `PROCESS_EXCEPTION_CHANNEL`,
`HART_SET_ONLINE`, `FUTEX_REQUEUE`, `THREAD_RESUME`, `THREAD_SET_SCHED`, `HART_INFO`, `PROCESS_RESUME`, `JOB_EXCEPTION_CHANNEL`, `THREAD_SUSPEND`,
`PROCESS_SUSPEND`, `EXCEPTION_RESUME`, `THREAD_READ_STATE`, `THREAD_WRITE_STATE`, `JOB_SET_SCHED`, `THREAD_INTERRUPT`, `timer_interrupt`,
`SYSTEM_SET_PLACEMENT`, `SYSTEM_SUSPEND`, `other_exception` (35), and `THREAD_YIELD` of the hot-path table; **except** the four futex rows
(`FUTEX_WAIT`, `FUTEX_LOCK_PI`, `FUTEX_UNLOCK_PI`, `FUTEX_REQUEUE`), which keep one take, the SHARED key's resolution, relabelled `to go: IPF3`
(with `FUTEX_WAKE`). The three `THREAD_INTERRUPT`/`SUSPEND`/`RESUME` rows went in TTB3 already. By slice: OLF1 7, OLF2 5 (and 4 relabelled),
OLF3 5, OLF4 12.

What stays for the last epic: the kernel-mode trap's `bkl::lock` pair (OLF2 2), the timer probes (E4) and the smp test's `do_work` (G4), and the
`bkl` re-takes of `reschedule` (G2): `bkl.rs` itself. A row of another inventory's path that this epic's changes also touch (`idle`, the cleanup tails)
is that epic's.

## Done

Every child merged with its review, the checkpoint smoke after OLF2 green, and the epic gate green. The manager closes the children and this item.

(blocks: IPF0, ODL0)
