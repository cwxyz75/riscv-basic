---
id: OMM0
kind: slice
title: "The obj0-memory epic (umbrella): pagers, swap areas and fences in their own homes, the memory calls and the page-fault path with no OBJ0, the passes, drain and notices off it"
area: kernel
horizon: long
complexity: H
change_risk: H
epic: obj0-memory
blocked_by: [ODV0]
refs: [OD326, OD312, OD316, OD327, OD328, OD329, OD333, OD335, OD337, LA5, SCHED-SMP-SPEC, KERNEL-V1-SPEC, docs/records/notes/2026-12-08-obj0-inventory-memory.md, docs/records/notes/2026-12-08-lock-census.md, docs/prompts/lock-audit.md, docs/prompts/sync-scale.md]
---

**Purpose.** OD326 (1) and (7), for LA5's area: every `OBJ0` take of the memory calls (`vmo_read`, `vmo_write`, `vmo_commit`,
`vmo_decommit`, `vmo_set_size`, `vmo_create_child`, `process_map`, `process_unmap`, `process_protect`, `process_sync_icache`,
`process_map_info`, `process_clone_region`, `pager_create`, `pager_create_vmo`, `pager_supply`, `pager_fail`,
`pager_query_dirty`, `pager_writeback_begin`, `pager_writeback_done`, `resource_swap`, `swap_attach`, `swap_done`,
`job_set_nonpaged`), of the user page-fault path (quiet and full), of the reclaim and swap passes, of the pager and fence waits, of
the copy sync, of the room waits and of the pager's and VMO's destruction. The census charges LA5's area 11.7 million `OBJ0` takes,
52 percent of the class (census record, section 4). Read `docs/prompts/lock-audit.md` and the inventory first.

**Blocked by** the devices epic (ODV0), after `mem-locks`, `thread-tables` and `obj0-registry` (OD337 (1)). What it uses: MLK1 to MLK4 (atomic frame
records, frames from the caches, the store's epoch lookup and atomic pins, per-thread need slots, the store's lock-free dying queue; MLK3's
`reclaim_pass` census path); TTB1 and TTB3 (the own record through `running_rec`, the per-thread interrupt flag, no `TT` per call; the fence fields in
`UserState::fence_links`); ORG4 (`CallCx`, `free_of_obj0`, the typed lookups over the shared slot cells, the `ipc_hot` creation pattern, the kernel
table's accessor, `AsCell::killed`/`exit_code`/`ending()` and the lock-free `killed_now`); ORG1 (the dead-peer counters reported by `Dying::step`);
ORG5 (its census paths); ODV1 (`deferred::MEMORY`, its items and help contract, `thread::wait_prepared`).

**No new lock class.** A pager's state, and a swap area's, are under the pager object's own `OBJ` (amendment 2026-12-06 (e):
"pagers ... under their own objects' locks"; owner answer 4); the fence's state is under the fenced VMO's family `VMO`. Waiters of both
live on their own kernel stacks in a new intrusive list (`klock::waitlist`).

## The children, in order

| # | Item | What | Size (lines of diff) | Review | Blocked by |
|---|---|---|---|---|---|
| 1 | OMM1 | Pagers and swap areas out of `UserState`; waiters on their stacks; the request claimed and written once; pagers listed per payer job; a pager's death on the memory worker | 1500-2200 | **Fable** | ODV0 |
| 2 | OMM2 | The walks' fence in the fenced VMO's family | 600-900 | **Fable** | OMM1 |
| 3 | OMM3 | The memory calls and the user page-fault path with no `OBJ0` | 1500-2500 | **Fable**; **smoke by hand after it** | OMM2 |
| 4 | OMM4 | The passes; the drop's hold with interrupts off; drain and notices on the deferred thread; room waits; the ledger's read | 800-1200 | **Fable** | OMM3 |

**The riskiest slice is OMM3** (the trap's fault branch with no lock, every memory call's resolve, the order of `HT` and `AS` with no
lock above them). The epic's one hand-started smoke runs after OMM3 merges: `gh workflow run ci.yml --ref epic/obj0-memory`.

## How each is checked

| Item | Host | Suite | QEMU only |
|---|---|---|---|
| OMM1 | `pager_waitlist` (loom, shuttle), `klock::waitlist` (Miri, loom), `dead_pager_scan` (shuttle) | `pager_request_once_per_page_on_four_harts`, `pager_death_runs_off_the_call_tail` | none |
| OMM2 | `fence_model` (loom, shuttle) | `fenced_writers_wake_at_the_walks_end_on_four_harts`, `killed_fence_sleeper_leaves_the_family_list` | none |
| OMM3 | none new (the resolvers' existing host tests over cells) | `memory_calls_take_no_obj0`, `pager_faults_take_no_obj0`, `snapshot_faults_take_no_obj0`, `vmo_write_after_close_is_linearised_at_lookup` | the fault branch (the smoke) |
| OMM4 | none new | `refused_commit_helps_the_drain`, `close_returns_before_the_drain`, `notices_run_off_the_call_tail`, `passes_take_no_obj0` | none |

## Acceptance of the epic (the census, not the reports)

At the epic gate's census (`scripts/lock_census.py check` on every smoke boot; every "takes no `OBJ0`" test runs ORG5's `census_noise()`), these rows are
**gone from `docs/reference/LOCK-ALLOW.md`** and the gate passes without them:
- **OMM3** (26 `OBJ0` rows): `VMO_READ`, `VMO_WRITE`, `VMO_COMMIT`, `VMO_DECOMMIT`, `VMO_SET_SIZE`, `VMO_CREATE_CHILD`, `VMO_CREATE` (LARGE, ORG4's
  relabel), `PROCESS_MAP`, `PROCESS_UNMAP`, `PROCESS_PROTECT`, `PROCESS_MAP_INFO`, `PROCESS_CLONE_REGION`, `PROCESS_SYNC_ICACHE`, `PAGER_CREATE`,
  `PAGER_CREATE_VMO`, `PAGER_SUPPLY`, `PAGER_FAIL`, `PAGER_QUERY_DIRTY`, `PAGER_WRITEBACK_BEGIN`, `PAGER_WRITEBACK_DONE`, `SWAP_ATTACH`, `SWAP_DONE`,
  `RESOURCE_SWAP`, `JOB_SET_NONPAGED`, `page_fault_quiet`. (The reclaim and swap passes a refused call runs are on MLK3's `reclaim_pass` path, so they
  no longer keep the `VMO_*` rows.)
- **OMM2** (10 `OBJ0` rows ORG4 relabelled `to go: OMM2`): the copying calls `CHANNEL_WRITE`, `CHANNEL_READ`, `CHANNEL_READ_TXID`, `CHANNEL_CALL`,
  `SOCKET_WRITE`, `SOCKET_READ`, `PORT_QUEUE`, `PORT_WAIT_MANY`, `DEBUG_WRITE`, `OBJECT_SET_NAME`, whose own pager waits leave `OBJ0` in OMM1 and fence
  waits in OMM2.
- **OMM4**: `OBJ0 reclaim_pass`, and `call_tail_drain` with every class's row (the path is deleted).
- **Relabelled**, each naming its one remaining site and ticket: `OBJ0 page_fault_full` -> `to go: OLF2` (`trap.rs:raise_fault`'s exception delivery,
  M32; OMM3); `OBJ0 idle` -> `to go: OLF4` (`hart_idle_step`'s `forget_hart`; OMM4, once the passes take none).
- **Added** (moved takes, amendment (j)): `VMOSTORE memory_worker` (exception 2: the drain and the notices moved from `call_tail_drain`, OMM4). OMM1's
  `PAGER_DEATHS` adds none (its takes are `OBJ`, a family's `VMO` and refills). A helper's takes are on `memory_worker` (ODV1 1.4).
The `OBJ0` entry points `range_section`, `reclaim_section`, `copy_section` and `enter@kernel/src/user/fence.rs` leave the Sites table, and its count is
lower by every take the four PRs deleted.

## Done

Every child merged with its review, the checkpoint smoke after OMM3 green, and the epic gate green with the rows above gone. The
manager closes the children and this item in the epic's closing commit.
