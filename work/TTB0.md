---
id: TTB0
kind: slice
title: "The thread-tables epic (umbrella): thread records found with no lock; switch, reap and wake without Tt; priority donation with per-thread locks"
area: sched
horizon: long
complexity: H
change_risk: H
epic: thread-tables
blocked_by: [MLK0]
refs: [OD312, OD314, OD315, SCHED-SMP-SPEC, DN1, PF1, DC1, TR1, PK1, docs/prompts/sync-scale.md]
---

**Purpose.** OD312, OD314 and OD315 (8); SCHED-SMP-SPEC's amendment of 2026-12-06 (e). Read `docs/prompts/sync-scale.md`.

Every context switch takes the kernel thread table (`Tt` 0) twice: `pick_next` and `reap_if_dead` (`kernel/src/thread.rs` about
lines 1133 and 1201). Every wake takes the scheduler's table (`Tt` 1) in `home_of` (`kcore/src/sched_smp.rs` about line 1499).
Every `channel_call` and PI futex operation takes the one donation lock `PI` (`thread.rs` about line 1834; `kcore/src/donate.rs`).
This epic makes thread records findable with no lock and gives donation a lock per thread.

It starts when `mem-locks` has landed.

## The children, in order

| # | Item | What | Size (lines of diff) | Review | Blocked by |
|---|---|---|---|---|---|
| 1 | TTB1 | Thread records under an epoch; the home hart an atomic in the record; switch, reap, wake and user binding without `Tt` | 1200-1800 | **Fable**; **smoke by hand after it** | none (the epic starts after MLK0) |
| 2 | TTB2 | Donation with per-thread locks and a hand-over-hand chain walk; `PI` deleted | 1200-1800 | **Fable** | TTB1 |

## How each is checked

| Item | Host | Suite | QEMU only |
|---|---|---|---|
| TTB1 | `sched2_kernel_walk` and `sched2_smp_model` with lock-free lookups; a loom model of lookup against reap | `switches_and_wakes_take_no_global_lock` | the checkpoint smoke |
| TTB2 | `donate_model` against today's graph as reference; loom chain walk against edge removal | `a_call_takes_no_global_lock`; the PI futex suites | none |

## Done

Every child merged with its review, the checkpoint smoke after TTB1 green, and the epic gate green. The manager closes the children
and this item, and removes it from FZ1's `blocked_by`.
