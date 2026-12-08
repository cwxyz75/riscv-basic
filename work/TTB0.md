---
id: TTB0
kind: slice
title: "The thread-tables epic (umbrella): one thread table read under the epoch; the user thread records in it under a per-thread lock; priority donation with a lock per thread; TT and PI off every hot path"
area: sched
horizon: long
complexity: H
change_risk: H
epic: thread-tables
blocked_by: [MLK0]
refs: [OD312, OD314, OD315, OD326, OD337, SCHED-SMP-SPEC, LA6, LA7, DN1, PF1, DC1, TR1, PK1, docs/records/notes/2026-12-08-obj0-inventory-lifecycle.md, docs/records/notes/2026-12-08-lock-census.md, docs/prompts/sync-scale.md, docs/prompts/lock-audit.md]
---

**Purpose.** OD312, OD314, OD315 (8), OD326 (3) and (7); SCHED-SMP-SPEC's amendment of 2026-12-06 (e). Read `docs/prompts/sync-scale.md` and
`docs/prompts/lock-audit.md`.

- `TT` (two instances: the kernel's thread table and the scheduler's) is taken **four times on every full-path call** (census gap G2; the four
  sites are three reads of `thread::user_binding` on the return and one on the entry's AB8 check, pinned in TTB1), on every switch (`pick_next`,
  `reap_if_dead`) and every wake (`home_of`): 166 allow-list rows.
- `UserState::threads` (suspend state, pending register writes, interrupt flags, `parked`, the exception state) is under `OBJ0`, and three global
  counts with lock-free mirrors make one thread's pending write or suspend send every thread's return or futex wait the slow way.
- `PI` (one lock) is taken twice per `channel_call` and per PI futex operation: 39 rows.

**It starts when `mem-locks` has landed, before the `OBJ0` area epics** (OD337 (1), which amends OD326 (7)'s order: ledger-scale, mem-locks,
thread-tables, then registry, devices, memory, lifecycle). `OBJ0` still exists while it runs: the user thread records move under their own lock (TTB3)
while many `OBJ0` sections still read them (`OBJ0` before `THREAD` in the order: legal). What the area epics then use from here: the thread's own record
through `PerHart::running_rec` with no lock (TTB1: `own_pid`, the binding), lookups of any record under the epoch with no `TT`, the per-thread interrupt
flag and `stop_owed`/`regs_owed` (TTB3), and the per-thread `PI` node lock (TTB2).

## The children, in order

| # | Item | What | Size (lines of diff) | Review | Blocked by |
|---|---|---|---|---|---|
| 1 | TTB1 | One table (`klock::ttab`) read under the epoch, written under per-shard `Tt`; the binding in the thread's own record; switch, reap, wake and the four per-call takes without `Tt`; the test-only queues deleted | 1300-1900 | **Fable**; **smoke by hand after it** | none (the epic starts after MLK0) |
| 2 | TTB3 | The user thread records into the table; the new per-thread lock `THREAD`; the three global counts and mirrors deleted | 1200-1700 | **Fable** | TTB1 |
| 3 | TTB2 | Donation nodes in the records, a `PI` lock per thread, edges in ascending id, chains walked one lock at a time; the single `PI` deleted | 1200-1800 | **Fable** | TTB3 |

**Riskiest slice: TTB1** (it changes the switch, the reap and the wake on every hart). The epic's one smoke started by hand is after TTB1 merges
(`gh workflow run ci.yml --ref epic/thread-tables`); the epic gate at the end is the other.

## How each is checked

| Item | Host | Suite | QEMU only |
|---|---|---|---|
| TTB1 | `ttab_model`, `ttab_concurrency` (loom, negative control: free without the epoch); `sched2_kernel_walk`, `sched2_smp_model` on the lock-free `home` | `full_path_calls_take_no_thread_table_lock` (`object_signals`, `handle_duplicate`, an unassigned number: zero `TT` per call); `switches_and_wakes_take_no_global_lock` | the checkpoint smoke |
| TTB3 | `suspend_model` with the per-thread flags; `thread_flags_concurrency` (loom) | `a_pending_register_write_slows_only_its_own_thread`; `an_interrupt_reaches_a_quiet_futex_sleeper_on_another_hart`; `thread_calls_take_no_global_lock` | none |
| TTB2 | `donate_model` (today's graph as reference); `donate_concurrency` (loom, shuttle) | `a_call_takes_no_global_lock`; the PI futex and fence suites | none |

## The epic's acceptance (the census when it closes)

- **`TT`**: the class keeps only the rows of the paths that insert or remove a record, allowed by OD315 (8): `THREAD_SPAWN`, `PROCESS_START`,
  `switch_reap`, `boot`, `other_kernel_thread`, `path_200`, `path_201`. Every other `TT` row (159) is gone.
- **`PI`**: out of the covered classes; its 39 rows and Sites row gone.
- **`OBJ0`**: the calls `thread_interrupt`, `thread_suspend`, `thread_resume` take none of their own (TTB3's suite test); their three rows are relabelled
  `to go: ORG5`, not removed, because the slow return, the FP slow save and a killed thread's end still land on whatever call is current until ORG5
  gives them their own census paths (review B1).
- The epic gate's census check passes with that list (a take on a removed row fails a boot).

## Done

Every child merged with its review, the checkpoint smoke after TTB1 green, and the epic gate green. The manager closes the children and this item,
and removes it from FZ1's `blocked_by`.

(blocks: ORG0, ORG5, FZ1)
