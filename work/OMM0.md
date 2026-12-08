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
refs: [OD326, OD312, OD316, OD327, OD328, OD329, OD333, LA5, SCHED-SMP-SPEC, KERNEL-V1-SPEC, docs/records/notes/2026-12-08-obj0-inventory-memory.md, docs/records/notes/2026-12-08-lock-census.md, docs/prompts/lock-audit.md, docs/prompts/sync-scale.md]
---

**Purpose.** OD326 (1) and (7), for LA5's area: every `OBJ0` take of the memory calls (`vmo_read`, `vmo_write`, `vmo_commit`,
`vmo_decommit`, `vmo_set_size`, `vmo_create_child`, `process_map`, `process_unmap`, `process_protect`, `process_sync_icache`,
`process_map_info`, `process_clone_region`, `pager_create`, `pager_create_vmo`, `pager_supply`, `pager_fail`,
`pager_query_dirty`, `pager_writeback_begin`, `pager_writeback_done`, `resource_swap`, `swap_attach`, `swap_done`,
`job_set_nonpaged`), of the user page-fault path (quiet and full), of the reclaim and swap passes, of the pager and fence waits, of
the copy sync, of the room waits and of the pager's and VMO's destruction. The census charges LA5's area 11.7 million `OBJ0` takes,
52 percent of the class (census record, section 4). Read `docs/prompts/lock-audit.md` and the inventory first.

**Blocked by.** `mem-locks` (MLK0; owner decision D6: this epic is designed on MLK1 to MLK4: atomic frame records, frames from the
caches, the store's epoch lookup and atomic pins, per-thread need slots); the registry epic's umbrella (its id is the registry
planner's: lock-free typed lookups over the shared slot cells, the `ipc_hot` creation pattern, the kernel table's accessor, `notify`'s
cleanup and the dispatcher's own take off `OBJ0`); and the devices epic's ticket that builds the deferred-work kernel thread (`ODV0`
names its umbrella here; the interface this epic assumes: a static item with an atomic queued flag, queued with no lock and no
allocation, run by the thread with no lock held, under the locks the item names).

**No new lock class.** A pager's state, and a swap area's, are under the pager object's own `OBJ` (amendment 2026-12-06 (e):
"pagers ... under their own objects' locks"; owner answer 4); the fence's state is under the fenced VMO's family `VMO`. Waiters of both
live on their own kernel stacks in a new intrusive list (`klock::waitlist`).

## The children, in order

| # | Item | What | Size (lines of diff) | Review | Blocked by |
|---|---|---|---|---|---|
| 1 | OMM1 | Pagers and swap areas out of `UserState`; waiters on their stacks; the request claimed and written once; a pager's death on the deferred thread; `AsCell::ending`, the thread's interrupt flag atomic | 1500-2200 | **Fable** | MLK0, ODV0, the registry umbrella |
| 2 | OMM2 | The walks' fence in the fenced VMO's family | 600-900 | **Fable** | OMM1 |
| 3 | OMM3 | The memory calls and the user page-fault path with no `OBJ0` | 1500-2500 | **Fable**; **smoke by hand after it** | OMM2 |
| 4 | OMM4 | The passes; the drop's hold with interrupts off; drain and notices on the deferred thread; room waits; the ledger's read | 800-1200 | **Fable** | OMM3 |

**The riskiest slice is OMM3** (the trap's fault branch with no lock, every memory call's resolve, the order of `HT` and `AS` with no
lock above them). The epic's one hand-started smoke runs after OMM3 merges: `gh workflow run ci.yml --ref epic/obj0-memory`.

## How each is checked

| Item | Host | Suite | QEMU only |
|---|---|---|---|
| OMM1 | `pager_waitlist` (loom, shuttle), `klock::waitlist` (Miri, loom), `aslock` ending | `pager_request_once_per_page_on_four_harts`, `pager_death_runs_off_the_call_tail` | none |
| OMM2 | `fence_model` (loom, shuttle) | `fenced_writers_wake_at_the_walks_end_on_four_harts`, `killed_fence_sleeper_leaves_the_family_list` | none |
| OMM3 | none new (the resolvers' existing host tests over cells) | `memory_calls_take_no_obj0`, `pager_faults_take_no_obj0`, `snapshot_faults_take_no_obj0`, `vmo_write_after_close_is_linearised_at_lookup` | the fault branch (the smoke) |
| OMM4 | none new | `refused_commit_helps_the_drain`, `close_returns_before_the_drain`, `notices_run_off_the_call_tail`, `passes_take_no_obj0` | none |

## Acceptance of the epic (the census, not the reports)

At the epic gate's census (`scripts/lock_census.py check` on every smoke boot), these 24 `OBJ0` rows are **gone from
`docs/reference/LOCK-ALLOW.md`** and the gate passes without them: `VMO_READ`, `VMO_WRITE`, `VMO_COMMIT`, `VMO_DECOMMIT`,
`VMO_SET_SIZE`, `VMO_CREATE_CHILD`, `PROCESS_MAP`, `PROCESS_UNMAP`, `PROCESS_PROTECT`, `PROCESS_MAP_INFO`, `PROCESS_CLONE_REGION`,
`PROCESS_SYNC_ICACHE`, `PAGER_CREATE`, `PAGER_CREATE_VMO`, `PAGER_SUPPLY`, `PAGER_FAIL`, `PAGER_QUERY_DIRTY`,
`PAGER_WRITEBACK_BEGIN`, `PAGER_WRITEBACK_DONE`, `SWAP_ATTACH`, `SWAP_DONE`, `RESOURCE_SWAP`, `JOB_SET_NONPAGED`,
`page_fault_quiet`. Two of LA5's rows stay with a new label, each naming the one site left and the lifecycle epic's ticket: `idle`
(LA6's `hart_idle_step`, unless that epic has landed first) and `page_fault_full` (`trap.rs:raise_fault`'s exception delivery, M32).
`call_tail_drain` disappears as a path with whichever of OMM4 and the devices epic's drain ticket lands second. The `OBJ0` entry
points `range_section`, `reclaim_section`, `copy_section` and `enter@kernel/src/user/fence.rs` leave the Sites table, and its count
is lower by every take the four PRs deleted.

No allow-list row of any class is added by this epic.

## Done

Every child merged with its review, the checkpoint smoke after OMM3 green, and the epic gate green with the rows above gone. The
manager closes the children and this item in the epic's closing commit.
