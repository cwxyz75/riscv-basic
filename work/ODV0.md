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
refs: [OD312, OD325, OD326, OD328, OD329, OD335, OD337, Q-TAILDRAIN, IOMMU-SPEC, SCHED-SMP-SPEC, KERNEL-V1-SPEC, T274, docs/prompts/lock-audit.md, docs/records/notes/2026-12-08-obj0-inventory-devices.md, docs/records/notes/2026-12-08-lock-census.md]
---

**Purpose.** OD326's device area (LA4's inventory; the census record's sections 2.3, 2.5 and 4), with the owner's answers of 2026-12-08
(1, 3, 4, 8, 9; `Q-TAILDRAIN` answered by 1). Read `docs/prompts/lock-audit.md` and `docs/prompts/sync-scale.md`. The design decision is
OD332.

The device side's global locks on hot paths (gate run 47982348379):
- every device interrupt takes `AIA` 3.16 times and `OBJ0` 1.44 times;
- every `interrupt_ack` takes `AIA` 1.75 times and `OBJ0` 1.41 times;
- the first wait on a vector takes `OBJ0` and `AIA`;
- the device-domain calls take `OBJ0` for every handle and object step;
- a close of a device domain or a vector makes the next call of any program drain it on its tail (`call_tail_drain`: `IOMMU` 1,487 per
  entry, from fence polls under the lock);
- `iodomain_map` and `iodomain_unmap`, steady state per owner answer 3, take the one `IOMMU` lock per step and per poll.

It starts when `obj0-registry` has landed (ORG0; OD337 (1)'s order: ledger-scale, mem-locks, thread-tables, registry, devices, memory, lifecycle).
Its slices that replace object steps (ODV2, ODV3) use what the registry epic built: ORG5's census paths (the burials' takes on `object_cleanup`),
ODV1's worker, ORG4's `CallCx` and `free_of_obj0`, and `notify` with no cleanup.

## The children, in order

| # | Item | What | Size (lines of diff) | Review | Blocked by |
|---|---|---|---|---|---|
| 1 | ODV1 | **Built at the head of `obj0-registry` (ORG0), which needs it first; listed here because it was planned with this epic; not a child of this epic.** Deferred work (intrusive items, a thread per kind); device teardown, vector settling and moves off every call tail; `TERMINATED` on a device domain | 1100-1600 | **Fable** | ORG5 |
| 2 | ODV2 | The interrupt path: route words read lock-free, `IRQSRC` (a lock per source), notice and ack in one object take, placement by the worker with retry, the fault signal's sequence | 1500-2000 | **Fable**; **smoke by hand after it** | ODV1 (and the epic's start after ORG0) |
| 3 | ODV3 | The device calls with no `OBJ0`: ORG4's `CallCx`, objects made the hot way, the source's owner word as a claim, a grant's object outside `AIA`, the DMA backstop as one reservation, the wired interrupt's cleanup arm | 1200-1700 | **Fable** | ODV2 |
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
    `IODOMAIN_GRANT_VECTOR` (exception 4); `route_work` and `device_worker` (exception 3, added); `object_cleanup` (`exception 3, OD337`: the
    quarantine on the destroyer's path, ORG5 its one owner).
- **`IOMMU`: no row** on `INTERRUPT_ACK`, `OBJECT_WAIT`, `call_tail_drain`.
  - Rows left: `boot`; the six `IODOMAIN_*` calls and `device_interrupt` (exception 3); `DEBUG_STAT`, `HART_SET_ONLINE`,
    `INTERRUPT_DELIVER_HERE` (exception 4, relabelled); `device_worker` (exception 3); `object_cleanup` (`exception 3, OD337`, ORG5).
- **Rates:** `IOMMU` on `IODOMAIN_MAP` and `IODOMAIN_UNMAP` at most 1.0 per entry.
- **Sites:** the `AIA` and `IOMMU` counts in the Sites table are no higher than at the epic's start (20 and 37).

Every device-area `to go:` row is named by a ticket of this list or by ORG5/ODV1; a gate take on a removed row means a PR is not done (no
relabelling at the close).

## Spec amendments it uses (approved)

`IRQSRC` and `IODOM` in SCHED-SMP-SPEC 3.3's order (amendment 2026-12-08 (i)), the IOMMU-SPEC amendment of 2026-12-08 (the deferred completion, the
domain's `TERMINATED`, placement by the worker with a retry, the lock rules of 11), all approved (OD335); the quarantine on the destroyer's path (OD337
(2), IOMMU-SPEC 6.3 unchanged). Nothing in this epic waits for an amendment.

## Done

Every child merged with its review, the smoke after ODV2 green, and the epic gate green with the census above. The manager:
- runs `work.py done` for the children and this item in the epic's closing commit;
- removes `Q-TAILDRAIN` (answered, `work.py done` with the OD332 row);
- updates T274's text: the fence is waited for with no lock since ODV4, and T274 (by its completion interrupt) stays open.
