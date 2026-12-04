---
id: WOB0
kind: slice
title: "The wake-observers epic (umbrella): each object keeps its own observers; the dirty log goes; wakes after the lock; EDGE bindings"
area: ipc
horizon: long
complexity: H
change_risk: H
epic: wake-observers
blocked_by: [KSC0]
refs: [OD275, OD277, W-SPEC, SCHED-SMP-SPEC, C3, C3b, PK1, PQ1, docs/prompts/sync-scale.md]
---

**Purpose.** The third kernel epic (OD275, OD277; read `docs/prompts/sync-scale.md` and W-SPEC's amendment of 2026-12-04). Wakes are
decided today from a global dirty log committed at the end of every `OBJ` section (`kcore::object` `Registry::dirty`,
`kcore::wait::WaitTable::commit`, `kernel/src/user/wake.rs`). That log holds 256 entries, and when it overflows every waiter in the
system is woken and every port rescanned. A process exit with 256 or more handles is enough to cause that. The epic replaces the log
with an observer list on each object and a stored signal word, the model of Linux, Zircon and NT. It is also the precondition for
`obj-split`: a global commit cannot run under per-object locks. It starts when `kernel-scans` has landed.

## The children, in order

| # | Item | What | Size (lines of diff) | Review | Blocked by |
|---|---|---|---|---|---|
| 1 | WOB1 | `kcore`: observer lists, stored signals, the transaction-id map; models and loom first; no kernel change | 1000-1500 | **Fable** | none (the epic starts after KSC0) |
| 2 | WOB2 | Kernel: every wait and every binding through observers; the dirty log, the commit and the rescan deleted; wakes after the lock | 1200-1800 | **Fable**; **smoke by hand after it** | WOB1 |
| 3 | WOB3 | The EDGE binding mode (ABI) | 500-800 | **Fable** | WOB2 |

## How each is checked

| Item | Host | Suite | QEMU only |
|---|---|---|---|
| WOB1 | `kcore/tests/observer_model.rs` against today's `WaitTable` as the reference; `observer_concurrency.rs` (loom and shuttle) | none | none |
| WOB2 | the models stay green with the kernel's code | `closing_many_handles_wakes_no_bystander`, `a_reply_wakes_only_its_caller`, cost-growth rows `wait_with_waiters_elsewhere` and `close_with_waiters_elsewhere` | none new; the `wait-audit` feature is kept and updated |
| WOB3 | `observer_model` EDGE cases | `an_edge_binding_reports_each_arrival` | none |

## Done

Every child merged with its review, the checkpoint smoke after WOB2 green, and the epic gate green on the pull request into `main`.
The manager closes the children and this item, and removes it from FZ1's `blocked_by`.
