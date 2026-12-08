---
id: ORG0
kind: slice
title: "The obj0-registry epic (umbrella): the object registry, the handle calls, the cleanup, the collector, the kernel's own table and the waits off OBJ0"
area: kernel
horizon: long
complexity: H
change_risk: H
epic: obj0-registry
blocked_by: [MLK0]
refs: [OD326, OD312, OD316, OD329, OD331, LA3, LA7, Q-TAILDRAIN, SCHED-SMP-SPEC, docs/records/notes/2026-12-08-obj0-inventory-registry.md, docs/records/notes/2026-12-08-lock-census.md, docs/prompts/lock-audit.md, docs/prompts/sync-scale.md]
---

**Purpose.** OD326 (7)'s first `OBJ0` area epic, planned from LA3's inventory and LA7's census (sections 4 and 5.1). The registry's own fields
(K1-K22, K25, K26) and the `UserState` fields LA3 lists (U1, U4's `call`, U5, U9, U13's `next_call`, U16-U19) leave `OBJ0`; the fourteen calls LA3 owns
and the full path of the twenty hot calls (their fall-backs) run without it, apart from takes that belong to other epics' state (named per row below).
In this mix LA3's calls and the hot fall-backs are 7.3 million `OBJ0` takes, a third of the matrix's 22.4 million. Read `docs/prompts/lock-audit.md`
and `docs/prompts/sync-scale.md`. The epic starts when `ledger-scale` and `mem-locks` have landed (`JOBS`, the deferred credits K5 and the memory session's
global locks are gone).

The design choices are in OD331 (the decision-log row of this epic, NOTES (d)); a new lock class `CPUTIMERS` needs the owner's amendment before ORG2.

## The children, in order

| # | Item | What | Size (lines of diff) | Review | Blocked by |
|---|---|---|---|---|---|
| 0 | ODV1 | The deferred-work worker (written in the devices plan, built here first because ORG1 and the memory epic need it): one kernel thread per kind of work, a lock-free doorbell; device teardown, vector settling and moves off every call tail | 900-1300 | **Fable** | MLK0 |
| 1 | ORG1 | Destruction without shared lists: the call's dying list, no graveyard, notes and wakes in the call's answer, the peer-close logs as counters | 1200-1800 | **Fable**; **smoke by hand after it** | ODV1 |
| 2 | ORG2 | Creation with slot tickets, tracked objects in the job tree, CPU timers in buckets, observer admission without a table, the port bindings' pairs | 1000-1500 | **Fable** | ORG1 |
| 3 | ORG3 | The collector under `COLLECTOR` alone: atomics for triggers and the lift, prepare-first sleep, grey-only barrier, roots under the epoch, the pressure walk | 800-1200 | **Fable** | ORG2 |
| 4 | ORG4 | The calls without `OBJ0`: the call context, the caller by its header, the wait protocol, the kernel's table as `HtCell` 0, the debug counters | 1500-2200 | **Fable**; the epic gate after it | ORG3 |

**Five children, one over the program's three or four**: the worker (ODV1) is generic infrastructure the registry, devices and memory epics all use, so it is built at the head of the first of them rather than as an epic of its own. **The riskiest slice is ORG1** (destruction, the release chains and the cleanup move into the destroyer's context: a lost or doubled reference
is a leak or a use after free that the suite's leak oracle sees only by chance). The one smoke started by hand is after ORG1 merges
(`gh workflow run ci.yml --ref epic/obj0-registry`).

## How each is checked

| Item | Host | Suite | QEMU only |
|---|---|---|---|
| ODV1 | `deferred_model` (loom, shuttle) | `device_teardown_is_off_other_calls`, `iodomain_destroy_terminates` | the kernel test `census_device_worker_has_its_own_path` |
| ORG1 | `dying_list_concurrency` (loom, shuttle), `closed_log` rewritten, `sweep_slices`, `teardown_chunks` | `destruction_cleans_up_in_the_closer` | none |
| ORG2 | `hot_create_concurrency`, `promise_*`, `cpu_clock_concurrency`, `observer_concurrency`, `port_concurrency` | the job, pressure and CPU-timer tests | none |
| ORG3 | `inflight_concurrency`, `sweep_slices`, `collector_sleep` (loom), the lift (shuttle) | `collector_*`, `room_*`, `pressure_*` | none |
| ORG4 | `park_concurrency` with the wait protocol (loom) | `registry_calls_take_no_global_lock`, `lock_census_counts_by_path` changed | none |

## The epic's acceptance (the census, not the report)

When the epic gate's census is green, **these 26 `OBJ0` rows of `docs/reference/LOCK-ALLOW.md` are gone** (none of them shows a take):
`HANDLE_DUPLICATE`, `HANDLE_REPLACE`, `OBJECT_SIGNALS`, `OBJECT_SET_NAME`, `TIMER_CANCEL`, `TIMER_TAKE`, `TIMER_CREATE`, `TIMER_SET`, `SOCKET_CREATE`,
`SOCKET_WRITE`, `SOCKET_READ`, `SOCKET_SHUTDOWN`, `CHANNEL_CREATE`, `CHANNEL_WRITE`, `CHANNEL_READ`, `CHANNEL_READ_TXID`, `EVENT_CREATE`, `EVENT_SIGNAL`,
`PORT_CREATE`, `PORT_BIND`, `PORT_UNBIND`, `PORT_REARM`, `PORT_QUEUE`, `MEMORY_PRESSURE_CREATE`, `DEBUG_WRITE`, `collector`. **And ODV1's rows** (as ODV1 lists them): `AIA` and `IOMMU` on `call_tail_drain`, their takes now on the worker's own path.

And these stay, **re-labelled from `to go: OD326` to the epic that owns the remaining take** (the manager checks each against the census and the
inventory): `HANDLE_CLOSE` (the cleanup arm of an exception's, pager's, interrupt's or domain's last close: devices / memory / lifecycle),
`OBJECT_WAIT`, `PORT_WAIT_MANY`, `CHANNEL_CALL` (the exact kill and interrupt check after a disturbed wait: lifecycle), `OBJECT_GET_INFO` (PROCESS and
THREAD topics: lifecycle), `VMO_CREATE` (LARGE: lifecycle), `DEBUG_STAT` (other areas' selectors: the last epic). `FUTEX_WAKE` and `THREAD_YIELD` are
LA6's (lifecycle). The `AIA`/`IOMMU` burial rows of calls that close nothing (16 paths each) go in ORG1 (named there).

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

Every child merged with its review, the checkpoint smoke after ORG1 green, the epic gate green with the 26 rows gone. The manager closes the children
and this item.
