---
id: LGS0
kind: slice
title: "The ledger-scale epic (umbrella): the job ledger as hierarchical atomic counters with per-hart stock; JOBS deleted"
area: kernel
horizon: long
complexity: H
change_risk: H
epic: ledger-scale
blocked_by: []
refs: [OD326, OD330, OD312, OD313, OD135, KERNEL-V1-SPEC, SCHED-SMP-SPEC, J1, docs/prompts/sync-scale.md, JBO1, JBO2, OD336]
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

It also makes a job one kernel object (the owner's answer to Q-JOBEXC, (b), 2026-12-08; OD336): JBO1 and JBO2 come first, so that LGS3 builds the per-job records with no exception channel in them. **Five children, one over the program's three or four**: the job-object change is small and must land before LGS3, and a separate epic would make LGS3 move the channel twice.

## The children, in order

| # | Item | What | Size (lines of diff) | Review | Blocked by |
|---|---|---|---|---|---|
| 1 | JBO1 | A job is one kernel object: one object per job (the root's made once), its lifetime held by its processes and child jobs, the job heads, NO_PROCESSES through them | 700-1000 | **Fable** | none |
| 2 | JBO2 | The job's exception channel end in the job object under its `OBJ`; `Jobs::exc` deleted; delivery and spawns read the heads | 400-700 | **Fable** | JBO1 |
| 3 | LGS1 | `kcore`: the counters, the stock, drain-before-refuse and the exact report, as a pure model against today's `Jobs`; loom first; no kernel change | 900-1400 | **Fable** | none |
| 4 | LGS2 | The machine-wide state out of `JOBS`: the commit as a per-hart batched counter, the heap's accounts and headroom, the swap slot maps, the pressure cell | 900-1400 | **Fable** | LGS1 |
| 5 | LGS3 | Every charge and credit on the new ledger; deferred credits (`settle`) gone; the job tree under per-job locks; NO_PROCESSES lock-free; `JOBS` deleted | 1200-1800 | **Fable**; **smoke by hand after it** | LGS2, JBO2 |

## How each is checked

| Item | Host | Suite | QEMU only |
|---|---|---|---|
| JBO1 | job_head_concurrency (loom, shuttle); job_calls: one object, lifetime | the job and quota tests | none |
| JBO2 | exception_calls: the end in the object, the channel outliving the handles; allocfail scenarios | a_job_channel_outlives_the_job_handles | none |
| LGS1 | `kcore/tests/ledger_model.rs` against today's `Jobs` as reference; `ledger_concurrency.rs` (loom and shuttle) | none | none |
| LGS2 | commit-counter and heap-headroom models | the pressure, swap and heap suites unchanged | none |
| LGS3 | none new | `ledger_charges_take_no_global_lock`; `a_refusal_is_exact_with_stock_on_other_harts`; `job_usage_is_exact` | the epic gate |

## Done

Every child merged with its review, the checkpoint smoke after LGS3 green, and the epic gate green. The manager closes the children
and this item, and removes it from FZ1's `blocked_by`.
