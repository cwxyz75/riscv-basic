---
id: IPF0
kind: slice
title: "The ipc-fast epic (umbrella): a reply-and-wait call, channel_call in two lock sections, a port's concurrency limit and LIFO order, shared futexes off the global lock"
area: ipc
horizon: long
complexity: H
change_risk: H
epic: ipc-fast
blocked_by: [OLF0]
refs: [OD275, OD278, OD312, W-SPEC, SCHED-SMP-SPEC, T268, DC1, PQ1, F3, docs/prompts/sync-scale.md]
---

**Purpose.** The fifth and last kernel epic (OD275, OD278; read `docs/prompts/sync-scale.md`, W-SPEC's amendment of 2026-12-04 item 4
and SCHED-SMP-SPEC's amendment (c)). Once the lock is split, this epic builds the fast path:
- a server replies and waits in one call;
- `channel_call` takes at most two lock sections;
- a port wakes its waiters by priority, then most recent first, and may carry an NT-style concurrency limit, with its scheduler
  hook;
- a shared futex's wait and wake leave the global lock, so `rt::ring` doorbells (SIO1) take no lock of one instance.

It starts when `obj0-lifecycle` has landed (OLF0; OD337 (1)'s order: ledger-scale, mem-locks, thread-tables, registry, devices, memory,
lifecycle, then this epic, then `obj0-delete`). When `obj0-delete` lands after it, FZ1 is unblocked by this program.

## The children, in order

| # | Item | What | Size (lines of diff) | Review | Blocked by |
|---|---|---|---|---|---|
| 1 | IPF1 | `channel_call` in two sections; the reply-and-wait call (ABI); `rt::service::run` uses it and `port_wait_many` | 900-1400 | **Fable** | none (the epic starts after OLF0) |
| 2 | IPF2 | A port's waiters by priority then LIFO; the concurrency limit (ABI) and the scheduler hook | 1000-1500 | **Fable**; **smoke by hand after it** | IPF1 |
| 3 | IPF3 | Shared futex wait and wake with no lock of one instance | 500-900 | **Fable** | IPF2 |

## How each is checked

| Item | Host | Suite | QEMU only |
|---|---|---|---|
| IPF1 | `ipc_model` cases for reply-and-wait | `reply_and_wait_*`; `channel_call_takes_two_sections` (KSC1 counters) | none |
| IPF2 | `port_waiters_model` against a reference; `port_hook_concurrency` (loom) | `a_port_wakes_the_most_recent_waiter`, `a_port_limit_*` | none |
| IPF3 | `futex_model` unchanged | `shared_futex_takes_no_global_lock` | none |

## Done

Every child merged with its review, the checkpoint smoke after IPF2 green, and the epic gate green. The manager closes the children
and this item, and removes it from FZ1's `blocked_by`. FZ1 is then blocked by nothing from this program.

**2026-12-06 (OD312).** This epic now starts after `thread-tables` (it was after `obj-split`), and ends with IPF4: the system-wide test that no hot path takes a lock with one instance.

**2026-12-08 (OD330).** IPF4 is folded into ODL3 (the last epic's whole-system check on the census) and closed; this epic ends with IPF3 and starts after `obj0-lifecycle` (OLF0).
