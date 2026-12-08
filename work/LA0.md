---
id: LA0
kind: slice
title: "The lock-audit epic (umbrella): the per-path lock census, the allow-list in force, and the inventories of the state under OBJ0"
area: sched
horizon: near
complexity: M
change_risk: M
epic: lock-audit
refs: [OD326, OD312, OD316, OD325, SCHED-SMP-SPEC, KSC1, Q-OBJ0, docs/prompts/lock-audit.md]
---

**Purpose.** OD326. `obj-split` landed with `OBJ0` still taken once by about 79 of the 100 system calls, by the rare ways of the
trap paths, and through `irq::without`, whose name does not say it takes the lock. Its acceptance test measured only the calls it
named. This program removes `OBJ0` and every other lock with one instance from the hot paths, and it starts by measuring what is
there and by making the measurement a gate. Read `docs/prompts/lock-audit.md` first.

Two kinds of children:
- **The epic `lock-audit`** (code; feature PRs into `epic/lock-audit`): LA1 and LA2.
- **Four inventories and the census record** (documentation only; each a PR straight to `main`, no epic): LA3 to LA7. LA3 to LA6
  need nothing from the epic and run beside it. LA7 needs the epic's smoke.

When all are done, the owner and the planner write the fix epics from LA3 to LA7, each ticket with its locking design (OD326 (5)).

## The children, in order

| # | Item | What | Size (lines of diff) | Review | Blocked by |
|---|---|---|---|---|---|
| 1 | LA1 | The per-path lock census in the kernel; `irq::without` deleted, its callers on `bkl::section`; the class `PROCS` deleted | 500-800 | **Fable** | none |
| 2 | LA2 | The allow-list and its two checks (the smoke's runtime check, the feature gate's ratchet); the first list from a checkpoint smoke | 400-700 plus the list | default | LA1 |
| 3 | LA3 | Inventory: the registry and handles | record | none (owner reads) | none |
| 4 | LA4 | Inventory: devices (interrupts, `AIA`, `IOMMU`) | record | none | none |
| 5 | LA5 | Inventory: memory (VMO and mapping calls, pagers, swap, faults) | record | none | none |
| 6 | LA6 | Inventory: lifecycle, threads, futexes and the trap paths | record | none | none |
| 7 | LA7 | The census record: the measured matrix, every class with one instance judged, the existing epics' tickets checked against it | record | none | LA2 (after the epic lands) |

## How each is checked

| Item | Host | Suite or kernel test | QEMU only |
|---|---|---|---|
| LA1 | `klock` tests of the census table | `lock_census_counts_by_path`; kernel test `census_path_survives_a_switch` | the epic gate |
| LA2 | `scripts/lock_census.py --self-test` (in `make docs-check`) | none | the checkpoint smoke (makes the list), the epic gate (enforces it), and the negative control |
| LA3-LA7 | `make docs-check` | none | none |

The epic has one smoke started by hand: the checkpoint after LA1, which produces the census from which LA2 writes the list. No
other. The epic gate is the second smoke, and it is the first with the list enforced.

## Which inventory owns which system call

Every system call belongs to exactly one inventory (checked against `abi`'s table on 2026-12-07: 100 calls). Each inventory covers
its calls' full paths, plus the trap paths and background work named in its ticket.

| Owner | Calls |
|---|---|
| none (the hot path; their fall-backs to the full path are LA3's) | `channel_write`, `channel_read`, `channel_read_txid`, `channel_call`, `socket_write`, `socket_read`, `socket_shutdown`, `event_signal`, `port_queue`, `port_wait_many`, `object_wait`, `timer_set`, `channel_create`, `event_create`, `port_create`, `timer_create`, `vmo_create`, `handle_close`, `thread_yield`, `futex_wake` |
| LA3 registry | `handle_duplicate`, `handle_replace`, `object_set_name`, `object_signals`, `object_get_info`, `timer_cancel`, `timer_take`, `socket_create`, `port_bind`, `port_unbind`, `port_rearm`, `memory_pressure_create`, `debug_write`, `debug_stat` |
| LA4 devices | `interrupt_create`, `interrupt_ack`, `interrupt_deliver_here`, `iodomain_create`, `iodomain_map`, `iodomain_unmap`, `iodomain_destroy`, `iodomain_fault_read`, `iodomain_grant_vector`, `vmo_create_dma_in`, `vmo_create_physical`, `resource_dtb` |
| LA5 memory | `vmo_read`, `vmo_write`, `vmo_commit`, `vmo_decommit`, `vmo_set_size`, `vmo_create_child`, `process_map`, `process_unmap`, `process_protect`, `process_sync_icache`, `process_map_info`, `process_clone_region`, `pager_create`, `pager_create_vmo`, `pager_supply`, `pager_fail`, `pager_query_dirty`, `pager_writeback_done`, `pager_writeback_begin`, `resource_swap`, `swap_attach`, `swap_done`, `job_set_nonpaged` |
| LA6 lifecycle and threads | `process_exit`, `process_create`, `process_self`, `process_start`, `process_kill`, `process_suspend`, `process_resume`, `process_clone_handles`, `thread_exit`, `thread_interrupt`, `thread_spawn`, `thread_set_sched`, `thread_suspend`, `thread_resume`, `thread_read_state`, `thread_write_state`, `process_exception_channel`, `job_exception_channel`, `exception_resume`, `job_create`, `job_set_limits`, `job_set_sched`, `job_kill`, `futex_wait` (its full path), `futex_lock_pi`, `futex_unlock_pi`, `futex_requeue`, `system_set_placement`, `hart_set_online`, `hart_info`, `system_suspend` |

## What every inventory contains (LA3 to LA6)

A record `docs/records/notes/2026-12-NN-obj0-inventory-<area>.md`, written by reading the code (no boots, no tests). It describes and
proposes; **it chooses nothing**: the choice of each fix belongs to the fix plan, with the owner. Five sections:

1. **The sections.** Every place in the area that takes `OBJ0`: a call of `bkl::lock`, `try_lock`, `ensure`, `in_trap`,
   `in_trap_uncharged`, `reacquire`, `irq::without` (`bkl::section` after LA1), `with_state`, `any_state`, `locked_state`,
   `with_caller` or `with_caller_opt`, as `file:function` (not line numbers: they move). For each, the paths that reach it (system
   call by name, trap kind, background thread) and the state it reads and writes.
2. **The state.** Every field of `UserState`, `Kobjs` or another `OBJ0`-guarded structure that the area's sections touch. For each:
   its type, its owner if it has one (an object, a process, a thread, a pager, a hart, nothing), every reader and every writer
   (`file:function`, path), the frequency class of each access (per call, per event, per page, per lifecycle event, admin,
   background, boot), and whether it is mostly read.
3. **The two-step pairs.** Every place where state read in one section is acted on in another, or where two sections rely on
   `OBJ0` being held across both (a check then a use, a count then an allocation, a lookup then a mutation, a list walked then an
   element acted on). For each: the two sections, the state, what goes wrong if another hart changes it between them, and the
   candidate fixes: (a) both steps in one hold of the owner's lock, (b) a generation or state word checked again at the second
   step, (c) the second step tolerates the change and says how. Fields that another field's invariant depends on (a count and its
   list) are named together.
4. **Other locks under `OBJ0`.** Which other classes each section takes inside `OBJ0` (`HT`, `OBJ`, `AS`, `JOBS`, ...), so the fix
   plan sees what the section costs once `OBJ0` is gone.
5. **Candidate homes.** For each field, one or two candidate homes (the owner object's `OBJ`, the process's `HT`, a per-pager
   lock, a per-hart list, an epoch-read table with a writer lock, an atomic), each with the paths that would take it and how often,
   and the two-step pairs it closes or leaves. Candidates must obey SCHED-SMP-SPEC amendment 2026-12-06 (e): no lock with one
   instance on a hot path.

The engineer marks anything they could not settle from the code as **open** with the question, rather than guessing.

## Done

LA1 and LA2 merged with their reviews, the checkpoint smoke and the epic gate green (the gate enforcing the list), LA3 to LA7 on
`main`. The manager closes the children and this item.
