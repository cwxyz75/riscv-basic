---
id: ODV0
kind: slice
title: "The obj0-devices epic (umbrella): deferred device work in a background thread, the interrupt path and the device calls with no global lock, a lock per source and per device domain, fence waits with no lock"
area: kernel
horizon: long
complexity: H
change_risk: H
epic: obj0-devices
blocked_by: [ORG0]
refs: [OD312, OD325, OD326, OD328, OD329, Q-TAILDRAIN, IOMMU-SPEC, SCHED-SMP-SPEC, KERNEL-V1-SPEC, T274, docs/prompts/lock-audit.md, docs/records/notes/2026-12-08-obj0-inventory-devices.md, docs/records/notes/2026-12-08-lock-census.md]
---

**Purpose.** OD326's device area (LA4's inventory; the census record's sections 2.3, 2.5 and 4), with the owner's answers of 2026-12-08
(1, 3, 4, 8, 9; `Q-TAILDRAIN` answered by 1). Read `docs/prompts/lock-audit.md` and `docs/prompts/sync-scale.md`. The design decision is
OD332 (NOTES (d)).

The device side's global locks on hot paths (gate run 47982348379):
- every device interrupt takes `AIA` 3.16 times and `OBJ0` 1.44 times;
- every `interrupt_ack` takes `AIA` 1.75 times and `OBJ0` 1.41 times;
- the first wait on a vector takes `OBJ0` and `AIA`;
- the device-domain calls take `OBJ0` for every handle and object step;
- a close of a device domain or a vector makes the next call of any program drain it on its tail (`call_tail_drain`: `IOMMU` 1,487 per
  entry, from fence polls under the lock);
- `iodomain_map` and `iodomain_unmap`, steady state per owner answer 3, take the one `IOMMU` lock per step and per poll.

It starts when `mem-locks` has landed (`MLK0`). Its slices that replace object steps (ODV2, ODV3) assume the registry epic has made
`notify` and the burials free of `OBJ0`. See the order in NOTES (e).

## The children, in order

| # | Item | What | Size (lines of diff) | Review | Blocked by |
|---|---|---|---|---|---|
| 1 | ODV1 | **Built at the head of `obj0-registry` (ORG0), which needs it first; listed here because it was planned with this epic.** The deferred-work worker (one kernel thread per kind, a lock-free doorbell); device teardown, vector settling and moves off every call tail; `TERMINATED` on a device domain | 900-1300 | **Fable** | MLK0 |
| 2 | ODV2 | The interrupt path: route words read lock-free, `IRQSRC` (a lock per source), notice and ack in one object take, placement by the worker with retry, the fault signal's sequence | 1500-2000 | **Fable**; **smoke by hand after it** | ODV1 |
| 3 | ODV3 | The device calls with no `OBJ0`: the caller view, objects made the hot way, the source's owner word as a claim, a grant's object outside `AIA`, the DMA backstop as one reservation | 1200-1700 | **Fable** | ODV2, and the registry epic's room path |
| 4 | ODV4 | `IODOM` (a lock per device domain), the IOMMU unit's lock only to submit and for faults, fence waits with no lock | 1500-2200 | **Fable** | ODV3 |

**The riskiest slice is ODV2**: lock-free reads on the interrupt path in IRQ context, a new class taken there, and the vector file protocol
moved from two locks to one object take. The one hand-started smoke of the epic (`gh workflow run ci.yml --ref epic/obj0-devices`) runs after
ODV2 merges into the epic. No other smoke is started by hand.

## How each is checked

| Item | Host | Suite | QEMU only |
|---|---|---|---|
| ODV1 | `deferred_model` (loom, shuttle: no lost post; the look-before-prepare negative control) | `device_teardown_is_off_other_calls`, `iodomain_destroy_terminates` | the kernel test `census_device_worker_has_its_own_path` |
| ODV2 | `iovec_notice_loom` (answers LA4 Q1; the split-takes negative control), `msiid_words`, `iodomain_fault_seq` | `interrupt_path_takes_no_global_lock`, `vector_placement_retries` | the hart offline and online tests at two and four harts |
| ODV3 | `irqown_claim` (loom), `dma_budget` (loom), `iodomain_calls` over a view | `device_calls_take_no_global_lock` | none |
| ODV4 | `cmdq_seen` (property, loom; the head-first negative control), `iodomain_cells` (loom), `iodomain_calls` lock counts | `iommu_unit_lock_per_submission` | none |

## The epic's acceptance: the census when it closes

The epic gate's census (smoke, kernel-only boots at one, two and four harts) and `LOCK-ALLOW.md` in the closing PR show:
- **`OBJ0`: no row** on `device_interrupt`, `INTERRUPT_ACK`, `INTERRUPT_DELIVER_HERE`, `INTERRUPT_CREATE`, `IODOMAIN_CREATE`,
  `IODOMAIN_MAP`, `IODOMAIN_UNMAP`, `IODOMAIN_DESTROY`, `IODOMAIN_FAULT_READ`, `IODOMAIN_GRANT_VECTOR`, `VMO_CREATE_DMA_IN`,
  `VMO_CREATE_PHYSICAL`, `RESOURCE_DTB` (13 rows removed), and none on the new paths `device_worker` and `route_work`.
  - `OBJ0 call_tail_drain` stays until the memory epic moves `drain_dying` and `send_notices` to their own workers.
- **`AIA`: no row** on `device_interrupt`, `INTERRUPT_ACK`, `OBJECT_WAIT`, `call_tail_drain`.
  - Rows left: `boot` (OD328); `DEBUG_STAT`, `HART_SET_ONLINE`, `INTERRUPT_CREATE`, `INTERRUPT_DELIVER_HERE`, `IODOMAIN_DESTROY`,
    `IODOMAIN_GRANT_VECTOR` (exception 4); `route_work` and `device_worker` (exception 3, added).
  - Plus the burial's rows, on the path the registry epic gives burials.
- **`IOMMU`: no row** on `INTERRUPT_ACK`, `OBJECT_WAIT`, `call_tail_drain`.
  - Rows left: `boot`; the six `IODOMAIN_*` calls and `device_interrupt` (exception 3); `DEBUG_STAT`, `HART_SET_ONLINE`,
    `INTERRUPT_DELIVER_HERE` (exception 4, relabelled); `device_worker` (exception 3).
  - Plus the burial's rows, as above.
- **Rates:** `IOMMU` on `IODOMAIN_MAP` and `IODOMAIN_UNMAP` at most 1.0 per entry.
- **Sites:** the `AIA` and `IOMMU` counts in the Sites table are no higher than at the epic's start (20 and 37).

If a gate run shows a device-area row that the registry epic's burial move should have taken, the row stays with
`to go: <that ticket>`, and the closing PR names it.

## Spec amendments it needs (owner-approved; NOTES (a) and (b))

ODV1 needs the IOMMU-SPEC text for the deferred completion and the domain's `TERMINATED` signal before it merges. ODV2 and ODV4 need
SCHED-SMP-SPEC 3.3's order with `IRQSRC` and `IODOM`, and IOMMU-SPEC 11's new lock rules, before they merge. The manager asks the owner for
those amendments when the epic starts. An agent does not write them.

## Done

Every child merged with its review, the smoke after ODV2 green, and the epic gate green with the census above. The manager:
- runs `work.py done` for the children and this item in the epic's closing commit;
- removes `Q-TAILDRAIN` (answered, `work.py done` with the OD332 row);
- updates T274 (NOTES (e)).
