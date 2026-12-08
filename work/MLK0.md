---
id: MLK0
kind: slice
title: "The mem-locks epic (umbrella): frame records atomic, user frames from per-hart caches, user copies under the address space alone, the VMO store off the hot paths, per-hart caches for large allocations, stack slots and entropy"
area: kernel
horizon: long
complexity: H
change_risk: H
epic: mem-locks
blocked_by: [LGS0]
refs: [OD312, OD315, KERNEL-V1-SPEC, SCHED-SMP-SPEC, FC1, M1, M3, docs/prompts/sync-scale.md]
---

**Purpose.** OD312 and OD315 (1) to (7); SCHED-SMP-SPEC's amendment of 2026-12-06 (e); KERNEL-V1-SPEC's amendment of 2026-12-06 item 2.
Read `docs/prompts/sync-scale.md`.

The memory side's global locks on hot paths:
- `FRAME` is held for the whole of every user copy, through the memory session, and taken per frame allocation and per last
  reference;
- user pages and page-table frames take `PALLOC` each, because they skip the per-hart frame caches;
- `VMOSTORE` is taken twice by every `vmo_read`, `vmo_write`, `vmo_create` and map;
- kernel allocations over 2 KiB take `HEAP` and `PALLOC` each time;
- thread creation takes `KSTACK` 0 twice;
- process creation draws from `ENTROPY`.

It starts when `ledger-scale` has landed, so `JOBS` is already gone from the memory session.

## The children, in order

| # | Item | What | Size (lines of diff) | Review | Blocked by |
|---|---|---|---|---|---|
| 1 | MLK1 | Frame records by compare-and-swap; `FRAME` on no hot path; the audit and the leak oracle by pausing harts; the memory session takes only what it uses | 1000-1500 | **Fable** | none (the epic starts after LGS0) |
| 2 | MLK2 | User pages and user page-table frames from the per-hart frame caches | 600-1000 | **Fable** | MLK1 |
| 3 | MLK3 | The VMO store: lookup by id under an epoch, atomic pins, lock-free queues to the background consumers, family tags from per-hart caches | 1000-1500 | **Fable**; **smoke by hand after it** | MLK2 |
| 4 | MLK4 | Per-hart caches: kernel runs up to 64 KiB, kernel-stack slots, an entropy generator per hart | 700-1100 | **Fable** | MLK3 |

## How each is checked

| Item | Host | Suite | QEMU only |
|---|---|---|---|
| MLK1 | `frame_model` with concurrent CAS operations (loom); the audit under pause | `user_copies_take_no_global_lock` | none |
| MLK2 | `fcache_model` with user frames | `faults_take_palloc_only_per_batch` | none |
| MLK3 | store model (loom): lookup against destroy, pin against drain | `vmo_calls_take_no_global_lock` | none |
| MLK4 | run-cache and slot-cache models; generator rekey test | `large_messages_and_spawns_take_pools_only_per_batch` | none |

## The epic's acceptance (the census when it closes)

Every row labelled `to go: MLK1`, `MLK2`, `MLK3` or `MLK4` has left `docs/reference/LOCK-ALLOW.md`, except the named ones each child keeps with its
label: for each of `FRAME`, `PALLOC`, `VMOSTORE`, `HEAP` and `KSTACK`, its `idle` and `collector` rows (exception 2: background threads; `FRAME idle`
is the debug ledger audit, `KSTACK idle` the trim) and its `DEBUG_STAT` row (exception 4); `PALLOC IODOMAIN_CREATE` (exception 4, MLK2);
`VMOSTORE call_tail_drain` (to go: OMM4); `VMOSTORE reclaim_pass` and `OBJ0 reclaim_pass` (added by MLK3: exception 2 and to go: OMM4). ODL3 prunes
any kept row the gate never shows. The epic gate's census
passes with that list.

## Done

Every child merged with its review, the checkpoint smoke after MLK3 green, and the epic gate green with the census above. The manager closes the children
and this item, and removes it from FZ1's `blocked_by`.
