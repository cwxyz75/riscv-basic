---
id: OSP0
kind: slice
title: "The obj-split epic (umbrella): per-process handle tables with lock-free lookup, per-object locks, a residual global lock, epoch-based reclamation (T70)"
area: sched
horizon: long
complexity: H
change_risk: H
epic: obj-split
blocked_by: [ODL0]
refs: [OD275, OD276, OD312, OD316, OD149, T70, T267, SCHED-SMP-SPEC, KERNEL-V1-SPEC, SW1, K1, K5, K6, C1, X3, X7, docs/prompts/sync-scale.md]
---

**Purpose.** The fourth kernel epic (OD275, OD276; read `docs/prompts/sync-scale.md` and SCHED-SMP-SPEC's amendment of 2026-12-04 (b)).
One lock, `OBJ`, covers every handle table, object, wait and port. `channel_call` measured 0.93 times one hart's throughput at four
harts (T252). The epic builds the split OD149 chose, with OD276's lookups:
- each process's handle table gets its own lock (`HT`);
- each object gets its own lock (`OBJ` per instance), plus a port leaf lock (`PORTQ`) and a per-hart timer queue lock (`TIMERQ`);
- **no residual global lock (OD316, 2026-12-06):** what OD276 left under a residual `OBJ0` gets an owner. In this epic's tickets `OBJ0` names the old global `OBJ` instance while it still exists; OSP5 and OSP7 remove it;
- handle and process lookups take no lock, inside epoch read sections.

T70's plan (sections 1, 3 and 5: the current state, the order of PRs, the invariants and the seven hazards) is the background.
Its "Rejected" row for lock-free lookup is superseded by OD276. It starts when `wake-observers` has landed: observers per object
are what make a per-object commit possible.

## The children, in order

| # | Item | What | Size (lines of diff) | Review | Blocked by |
|---|---|---|---|---|---|
| 1 | OSP1 | Pure refactor: one `resolve`, two-object signatures in `ObjId` order, `UserState` grouped by lock domain; a source check | 800-1500 | default | none (the epic starts after WOB0) |
| 2 | OSP2 | `klock`: the epoch module and the new classes, with models; no kernel caller | 800-1200 | **Fable** | OSP1 |
| 3 | OSP3 | Handle tables under `HT`, lookups under an epoch, slots and chunks retired by epoch | 1200-1800 | **Fable**; **smoke by hand after it** | OSP2 |
| 4 | OSP4 | Per-object locks for channels, sockets, events, ports and timers; copies and allocation outside them | 1500-2200 | **Fable**; **smoke by hand after it** | OSP3 |
| 5 | OSP5 | No `OBJ0` for objects: slots from per-hart caches, atomic koids, the process table by epoch, pagers, interrupt objects and exception channels under their own locks (OD316) | 1200-1800 | **Fable** | OSP4 |
| 6 | OSP6 | The collector looks only at the in-flight graph (OD297, layer 3); the holder inventory; the whole-graph sweep as oracle; its state under its own lock | 1200-1800 | **Fable** | OSP5 |
| 7 | OSP7 | The entry, return, switch and interrupt paths take no object lock; the old global `OBJ` instance and the `&'static mut` accessors deleted; the epic's structural acceptance; docs | 900-1400 | **Fable** | OSP6 |

## How each is checked

| Item | Host | Suite | QEMU only |
|---|---|---|---|
| OSP1 | a docs/clippy-gate source check; existing models unchanged | none new | none |
| OSP2 | `klock/tests/order.rs` for the new classes; `klock/tests/epoch_concurrency.rs` (loom and shuttle) with negative controls | none | none |
| OSP3 | `handle_model` driven from two threads under shuttle; `sweep_slices` with a concurrent insert | `a_handle_closed_by_a_sibling_mid_call_is_bad_handle` at 2 and 4 harts | the smoke checkpoint |
| OSP4 | the observer models under per-object locks (loom); timer model with expiry against set and close | `pairs_on_different_harts_share_no_lock` (KSC1 counters) | the smoke checkpoint |
| OSP5 | slot-cache and process-table models (loom) against a reference | `object_create_and_close_take_no_global_lock` | none |
| OSP7 | none new | `object_calls_take_no_global_lock` (the classes this epic removes); cost-growth rows; scaling printed and recorded | the epic gate |
| OSP6 | the oracle (whole-graph sweep vs in-flight collector after random operations); loom/shuttle of send, receive, table copy, close, kill against a pass, with negative controls; error-path count model | a cycle collected while unrelated objects are many (cost-growth row `collect_with_live_objects`) | the epic gate |

## Done

Every child merged with its review, both checkpoint smokes green, and the epic gate green on the pull request into `main`. The manager
closes the children, this item and **T70** (`work.py done T70 "built by the obj-split epic" <PR>`), strikes T252 in `work/T267.md` (or
closes T267 if T223 is also done), and removes this item from FZ1's `blocked_by`.

**2026-12-06 (OD312, OD316).** Revised: the owner's rule is that no single-instance lock is taken on a hot path. This epic removes the object side completely (OSP5, OSP7). The other global classes on the hot paths (`JOBS`, `FRAME`, `PALLOC`, `HEAP`, `VMOSTORE`, `Tt`, `PI`, `KSTACK`, `ENTROPY`) are removed by `ledger-scale`, `mem-locks` and `thread-tables`, which follow. So this epic's structural tests count only the classes it removes, and must not be made to fail by takes of those.

**2026-12-08 (OD330).** OSP7's unfinished part (deleting `OBJ0` and the old accessors) is the last epic's, `obj0-delete` (ODL0); OSP7 is closed into it. This umbrella closes when ODL0 does.
