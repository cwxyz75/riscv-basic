---
id: ODL0
kind: slice
title: "The obj0-delete epic (umbrella): what the area epics leave, OBJ0 and bkl.rs deleted, the allow-list holds only the exceptions; takes over OSP7 and IPF4"
area: kernel
horizon: long
complexity: H
change_risk: H
epic: obj0-delete
blocked_by: [IPF0]
refs: [OD326, OD329, OD330, OSP7, IPF4, ORG0, ODV0, OMM0, TTB0, OLF0, LA3, LA7, SCHED-SMP-SPEC, docs/records/notes/2026-12-08-lock-census.md, docs/prompts/lock-audit.md, docs/prompts/sync-scale.md]
---

**Purpose.** The last epic of the `OBJ0` program (OD326 (7)). When it closes, `OBJ0` does not exist: `kernel/src/bkl.rs`, `Class::Obj0`,
`user::state()`, `with_state`, `any_state` and `locked_state` are deleted, so a take of the old lock does not compile, and the allow-list
(`docs/reference/LOCK-ALLOW.md`) holds only rows that an exception of SCHED-SMP-SPEC's amendment of 2026-12-06 (e) or an OD allows. It takes over
the unfinished part of OSP7 (deleting the old lock and its accessors; OSP7 is closed into this epic by the plan) and IPF4's whole-system check
(closed into ODL3). It starts when `ipc-fast` has landed (IPF3 removes the SHARED futex key's section, the last call-path take the area epics
relabel). Read `docs/prompts/lock-audit.md` and `docs/prompts/sync-scale.md`.

## The children, in order

| # | Item | What | Review | Blocked by |
|---|---|---|---|---|
| 1 | ODL1 | What the area epics leave: LA3's group G (boot, diagnostics, the self-tests), the kernel-mode trap's pair, `reschedule`'s re-take, the timer probes, `debug_stat`'s selectors | **Fable**; **smoke by hand after it** | IPF0 |
| 2 | ODL2 | `OBJ0` deleted: `bkl.rs`, the class, the accessors; INVARIANTS' lock order and SYSCALLS.md's execution model rewritten | **Fable** | ODL1 |
| 3 | ODL3 | The allow-list audited and pruned; the whole-system check (IPF4) on the census; the cost-growth rows; scaling recorded | **Fable** | ODL2 |

**The riskiest slice is ODL1**: it changes boot and the kernel-mode trap, where a missed reader is a boot hang that only a full smoke shows. The one
smoke by hand is after it (`gh workflow run ci.yml --ref epic/obj0-delete`).

## The epic's acceptance (the census, not the report)

- The allow-list has **no `OBJ0` row** and the class is gone from `klock::Class`, `Class::ALL`, `lock_census.py`'s covered classes and the Sites
  table (the census script refuses the name).
- Every remaining row of a single-instance class names exception 1, 2, 3 or 4 or an OD in `Allowed by`; **no row says `to go:`**.
- The epic gate's census is green over the whole suite.

## Done

Every child merged with its review, the checkpoint smoke after ODL1 green, the epic gate green. The manager closes the children, this item, OSP0
(the obj-split umbrella), T70, and strikes T252 in `work/T267.md` as OSP0 says.

(blocks: FZ1)
