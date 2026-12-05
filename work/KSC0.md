---
id: KSC0
kind: slice
title: The kernel-scans epic (umbrella): lock-take counters, per-process attention, futex teardown by index, indexed scans, hart sets
area: kernel
horizon: long
complexity: H
change_risk: H
epic: kernel-scans
refs: [OD275, OD279, T267, T258, KERNEL-V1-SPEC, SCHED-SMP-SPEC, docs/prompts/sync-scale.md]
---

**Purpose.** The second kernel epic of the IPC and synchronisation program (OD275; read `docs/prompts/sync-scale.md`). It removes
the kernel paths that visit everything, where the fix does not depend on the locking model: kill and stop IPI every hart; futex
teardown walks every bucket; a notify scans every pager; a close scans every job's exception channel; a sweep runs in full on every
creating call near the cap; hart masks are 64-bit words. It also builds the lock-take counters that every later epic's acceptance
reads. It starts when `as-scale` (T335) has landed on `main`.

## The children, in order

**First: Q-SWEEP** (owner, 2026-12-04). How the kernel collects unreachable objects at scale is decided before any child starts;
KSC1 is blocked by it, and KSC4 item 4 is rewritten to fit the answer.

**Also: T339** (filed 2026-12-05 at the owner's request): the scheduler's pull, push and placement still scan a run-queue level thread by thread
under the source hart's lock; it rides with KSC2.

| # | Item | What | Size (lines of diff) | Review | Blocked by |
|---|---|---|---|---|---|
| 1 | KSC1 | Per-class lock-take counters, and the per-syscall total time beside `OBJ`'s wait (T252's M1) | 400-700 | default | Q-SWEEP (the epic starts after T335) |
| 2 | KSC2 | Attention per process: kill, stop and suspend reach only the harts running that process | 500-800 | **Fable** | KSC1 |
| 3 | KSC3 | Futexes: buckets sized at boot, no 64-bucket mask, a process's sleepers and a thread's PI keys found by index | 800-1200 | **Fable**; **smoke by hand after it** | KSC2 |
| 4 | KSC4 | Indexed scans: pager ends, job exception channels, per-table growth, sweep hysteresis, a channel's queued bytes | 500-800 | default | KSC3 |
| 5 | KSC5 | Hart sets sized at boot, at most 4096 (OD279) | 900-1400 | **Fable** | KSC4 |

## How each is checked (TESTING rule 8)

| Item | Host | Suite | QEMU only |
|---|---|---|---|
| KSC1 | `klock` counter tests | `lock_takes_are_counted_per_class` | none |
| KSC2 | model of the attention words | `killing_one_process_leaves_other_harts_quiet` | none |
| KSC3 | `futex_model` and `pifutex_model` extended; loom and shuttle for teardown against requeue | cost-growth rows `futex_sleepers_elsewhere` and `pi_keys_elsewhere` | none |
| KSC4 | unit tests per index | cost-growth rows for notify, close and create | none |
| KSC5 | property tests of the set type; `sched2_smp_model` and `sched2_kernel_walk` at 128 and 4096 harts | existing hart tests | boots at 1, 2 and 4 harts (the epic gate) |

## Done

Every child is merged into `epic/kernel-scans` with its review. The checkpoint smoke after KSC3 is green, and the epic's pull request
into `main` passes the epic gate. The manager then closes the children and this item, and removes it from FZ1's `blocked_by`.
