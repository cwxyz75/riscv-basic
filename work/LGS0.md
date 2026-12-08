---
id: LGS0
kind: slice
title: "The ledger-scale epic (umbrella): the job ledger as hierarchical atomic counters with per-hart stock; JOBS deleted"
area: kernel
horizon: long
complexity: H
change_risk: H
epic: ledger-scale
blocked_by: [OSP0, LA0]
refs: [OD326, OD312, OD313, OD135, KERNEL-V1-SPEC, SCHED-SMP-SPEC, J1, docs/prompts/sync-scale.md]
---

**Purpose.** OD312 and OD313; KERNEL-V1-SPEC's amendment of 2026-12-06 item 1; SCHED-SMP-SPEC's amendment of 2026-12-06 (e). Read
`docs/prompts/sync-scale.md`.

The job ledger (`kcore::job::Jobs`, `kcore/src/job.rs`) is one lock, `JOBS`, and it sits on hot paths:
- every user copy holds it, through the memory session (`mem.mm()`, `take_tail`; `mem-locks` removes that);
- every message write charges IPC bytes under it, and every read credits them;
- every object create charges objects and kernel bytes under it;
- the heap's headroom top-up takes it.

Each charge walks to the root twice. This epic turns the ledger into hierarchical atomic counters with a per-hart stock (Linux
memcg's model): refusals stay exact and reported usage stays exact. It then moves the machine-wide state out and deletes `JOBS`.

It starts when `obj-split` has landed.

## The children, in order

| # | Item | What | Size (lines of diff) | Review | Blocked by |
|---|---|---|---|---|---|
| 1 | LGS1 | `kcore`: the counters, the stock, drain-before-refuse and the exact report, as a pure model against today's `Jobs`; loom first; no kernel change | 900-1400 | **Fable** | none (the epic starts after OSP0) |
| 2 | LGS2 | The machine-wide state out of `JOBS`: the commit as a per-hart batched counter, the heap's accounts and headroom, the swap slot maps, the pressure cell | 900-1400 | **Fable** | LGS1 |
| 3 | LGS3 | Every charge and credit on the new ledger; deferred credits (`settle`) gone; the job tree under per-job locks; `JOBS` deleted | 1200-1800 | **Fable**; **smoke by hand after it** | LGS2 |

## How each is checked

| Item | Host | Suite | QEMU only |
|---|---|---|---|
| LGS1 | `kcore/tests/ledger_model.rs` against today's `Jobs` as reference; `ledger_concurrency.rs` (loom and shuttle) | none | none |
| LGS2 | commit-counter and heap-headroom models | the pressure, swap and heap suites unchanged | none |
| LGS3 | none new | `ledger_charges_take_no_global_lock`; `a_refusal_is_exact_with_stock_on_other_harts`; `job_usage_is_exact` | the epic gate |

## Done

Every child merged with its review, the checkpoint smoke after LGS3 green, and the epic gate green. The manager closes the children
and this item, and removes it from FZ1's `blocked_by`.
