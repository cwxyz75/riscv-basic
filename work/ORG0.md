---
id: ORG0
kind: slice
title: "The obj0-registry epic (umbrella): the object registry, the handle calls, the cleanup, the collector, the kernel's own table and the waits off OBJ0"
area: kernel
horizon: long
complexity: H
change_risk: H
epic: obj0-registry
blocked_by: [TTB0]
refs: [OD326, OD312, OD316, OD329, OD331, OD335, OD337, LA3, LA7, Q-TAILDRAIN, SCHED-SMP-SPEC, docs/records/notes/2026-12-08-obj0-inventory-registry.md, docs/records/notes/2026-12-08-lock-census.md, docs/prompts/lock-audit.md, docs/prompts/sync-scale.md]
---

**Purpose.** OD326 (7)'s first `OBJ0` area epic, planned from LA3's inventory and LA7's census (sections 4 and 5.1). The registry's own fields
(K1-K22, K25, K26) and the `UserState` fields LA3 lists (U1, U4's `call`, U5, U9, U13's `next_call`, U16-U19) leave `OBJ0`; the fourteen calls LA3 owns
and the full path of the twenty hot calls (their fall-backs) run without it, apart from takes that belong to other epics' state (named per row below).
In this mix LA3's calls and the hot fall-backs are 7.3 million `OBJ0` takes, a third of the matrix's 22.4 million. Read `docs/prompts/lock-audit.md`
and `docs/prompts/sync-scale.md`. The epic starts when `ledger-scale`, `mem-locks` and `thread-tables` have landed (OD337 (1): `JOBS`, the deferred
credits K5 and the memory session's global locks are gone; the thread records are read with no lock through `PerHart::running_rec`, each user thread has
its own interrupt flag, and no call takes `TT`).

The design choices are in OD331 (the decision-log row of this epic) and OD337; the class `CPUTIMERS` is in the order (SCHED-SMP-SPEC amendment
2026-12-08 (i), approved, OD335).

## The children, in order

| # | Item | What | Size (lines of diff) | Review | Blocked by |
|---|---|---|---|---|---|
| 0a | ORG5 | Census paths for the shared work every call can run (the FP slow save, the slow return, a thread's end, the cleanup and reaps, the memory waits); the burials' `AIA` and `IOMMU` on one path, the quarantine of OD337 | 300-500 | **Fable** | TTB0 |
| 0b | ODV1 | Deferred work (written in the devices plan, built here because ORG1 and the memory epic need it): intrusive items on a lock-free queue, a kernel thread per kind, the help contract, the plan's one prepare-first sleep; device teardown, vector settling and moves off every call tail | 1100-1600 | **Fable** | ORG5 |
| 1 | ORG1 | Destruction without shared lists: the call's dying list, no graveyard, notes and wakes in the call's answer, the peer-close logs as counters | 1200-1800 | **Fable**; **smoke by hand after it** | ODV1 |
| 2 | ORG2 | Creation with slot tickets, tracked objects in the job tree, CPU timers in buckets, observer admission without a table, the port bindings' pairs | 1000-1500 | **Fable** | ORG1 |
| 3 | ORG3 | The collector under `COLLECTOR` alone: atomics for triggers and the lift, prepare-first sleep, grey-only barrier, roots under the epoch, the pressure walk | 800-1200 | **Fable** | ORG2 |
| 4 | ORG4 | The calls without `OBJ0`: the call context, the caller by its header, the wait protocol, the kernel's table as `HtCell` 0, the debug counters | 1500-2200 | **Fable**; the epic gate after it | ORG3 |

**Six children, two over the program's three or four, and why.** The census paths (ORG5) and the worker (ODV1) are plumbing that every area epic after this
one needs before it can delete a row: without ORG5 a kill, a migration, a pending register write or another call's destruction lands `OBJ0` on the path of
whatever call is current, and every later row deletion would come back on some boot of the gate (review B1); ODV1 is the deferred work ORG1, the devices,
memory and lifecycle epics queue to. They are built at the head of the first `OBJ0` area epic rather than as an epic of their own. **The riskiest slice is ORG1** (destruction, the release chains and the cleanup move into the destroyer's context: a lost or doubled reference
is a leak or a use after free that the suite's leak oracle sees only by chance). The one smoke started by hand is after ORG1 merges
(`gh workflow run ci.yml --ref epic/obj0-registry`).

## How each is checked

| Item | Host | Suite | QEMU only |
|---|---|---|---|
| ORG5 | none (no logic changes) | `incidental_work_has_its_own_paths` (with `census_noise()`) | the kernel test `census_paths_restore_the_tag` |
| ODV1 | `workq` (loom, shuttle, Miri), `deferred_model` (loom, shuttle) | `device_teardown_is_off_other_calls`, `iodomain_destroy_terminates` | the kernel test `census_device_worker_has_its_own_path` |
| ORG1 | `dying_list_concurrency` (loom, shuttle), `closed_log` rewritten, `sweep_slices`, `teardown_chunks` | `destruction_cleans_up_in_the_closer` | none |
| ORG2 | `hot_create_concurrency`, `promise_*`, `cpu_clock_concurrency`, `observer_concurrency`, `port_concurrency` | the job, pressure and CPU-timer tests | none |
| ORG3 | `inflight_concurrency`, `sweep_slices`, `collector_sleep` (loom), the lift (shuttle) | `collector_*`, `room_*`, `pressure_*` | none |
| ORG4 | `park_concurrency` with the wait protocol (loom) | `registry_calls_take_no_global_lock`, `lock_census_counts_by_path` changed | none |

## The epic's acceptance (the census, not the report)

When the epic gate's census is green, `docs/reference/LOCK-ALLOW.md` shows (none of the removed rows shows a take; every `*_take_no_global_lock` test of the
epic runs ORG5's `census_noise()` in its window):
- **ORG5:** `OBJ0` rows `THREAD_YIELD`, `THREAD_INTERRUPT`, `THREAD_SUSPEND`, `THREAD_RESUME` gone; the 16 burial rows of `AIA` and the 16 of `IOMMU` gone
  (`CHANNEL_READ`, `HANDLE_CLOSE`, `HANDLE_DUPLICATE`, `JOB_KILL`, `OBJECT_GET_INFO`, `OBJECT_SIGNALS`, `PORT_CREATE`, `PORT_UNBIND`, `PORT_WAIT_MANY`,
  `PROCESS_EXIT`, `PROCESS_KILL`, `PROCESS_MAP`, `PROCESS_SELF`, `collector`, `page_fault_full`, `return_tail`). Added under (j): `OBJ0 fp_slow` (to go:
  OLF2), `OBJ0 thread_end` (to go: OLF3), `OBJ0 object_cleanup` (to go: OLF4), and `AIA object_cleanup`, `IOMMU
  object_cleanup` (`exception 3, OD337`: the quarantine, kept for good).
- **ODV1:** `AIA call_tail_drain` and `IOMMU call_tail_drain` gone; `AIA device_worker`, `IOMMU device_worker` added (exception 3).
- **ORG4:** these `OBJ0` rows gone: `HANDLE_DUPLICATE`, `HANDLE_REPLACE`, `HANDLE_CLOSE`, `OBJECT_SIGNALS`, `OBJECT_WAIT`, `TIMER_CANCEL`,
  `TIMER_TAKE`, `TIMER_CREATE`, `TIMER_SET`, `SOCKET_CREATE`, `SOCKET_SHUTDOWN`, `CHANNEL_CREATE`, `EVENT_CREATE`, `EVENT_SIGNAL`, `PORT_CREATE`,
  `PORT_BIND`, `PORT_UNBIND`, `PORT_REARM`, `MEMORY_PRESSURE_CREATE`, `collector` (20), and the 51 `SYSCALL_n` rows (an unassigned number answers
  `BadSyscall` with no section). The copying calls' rows (`CHANNEL_WRITE`, `CHANNEL_READ`, `CHANNEL_READ_TXID`, `CHANNEL_CALL`, `SOCKET_WRITE`,
  `SOCKET_READ`, `PORT_QUEUE`, `PORT_WAIT_MANY`, `DEBUG_WRITE`, `OBJECT_SET_NAME`) are relabelled `to go: OMM2`: their own pager and fence waits keep
  `OBJ0` until OMM1 and OMM2.
- **Relabelled from `to go: OD326` to the ticket that removes the remaining take** (ORG4, each checked against the census and the inventory):
  `OBJ0 VMO_CREATE` -> `to go: OMM3` (a LARGE `vmo_create`'s `large_section_asking`); `OBJ0 OBJECT_GET_INFO` -> `to go: OLF1` (the PROCESS and THREAD
  topics); `OBJ0 DEBUG_STAT` -> `to go: ODL1` (other areas' selectors); `OBJ0 FUTEX_WAKE` -> `to go: IPF3` (the SHARED key). Every other `OBJ0` row of a
  call that still reaches `object_call`'s section or `process_call`'s is relabelled `to go:` the ticket ORG4 names for its arm (ORG4 section 1).

Beyond rows: `Registry` has no field guarded by `OBJ0` and no `&mut self` method a call reaches; `UserState` has no `objs`, `room_waits`,
`kernel_cleaning` or `next_call`; `CLEANUP_HINT` and the graveyard do not exist; `wait_deadline_registered` takes no lock.

## What the last epic will need from here (group G, LA3 O1)

Not done in this epic; listed so the last epic sweeps them (each reads `UserState` or the registry under `locked_state`/`with_state`/`any_state`):
G1 `init_state` (boot), G2 `backstops`, G3 `reported` (reads ORG4's two atomics), G4 `job_ledger`, G5 `process_count`, G6 `sweep_epoch`, G7
`report_processes`, G8 `report_stall` (walks `Shared::recs`), G9 `try_process_name` (`bkl::try_lock` then `locked_state`), G10 `pager_leftovers`,
G11 `live_objects`, G12 `with_objs` (the IOMMU fault interrupt's door: LA4's caller; after ORG4 it can be `user::objs()` with no section, and the devices
epic should use that), all in `kernel/src/user/mod.rs`; the boot self-tests (`smp_tests.rs` 14, `user_tests.rs` 6, `selftest.rs` 5, `sched_tests.rs` 1
expressions); the section answer `UserState::ans` (ORG1) and `wait_deadline_registered_held` (ORG4), deleted when their last users go; the `boot`
and `other_kernel_thread` `OBJ0` rows.

## Done

Every child merged with its review, the checkpoint smoke after ORG1 green, the epic gate green with the rows above. The manager closes the children
and this item.
