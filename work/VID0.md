---
id: VID0
kind: slice
title: "The VMO ids epic (umbrella): a VMO's place in the kernel's tables is reused, its uid never is, and a boot can make VMOs for ever"
area: kernel
horizon: long
complexity: H
change_risk: H
epic: vmo-ids
blocked_by: []
refs: [OD415, T360, KERNEL-V1-SPEC, INVARIANTS, CNT1, F3, OD130, OD407, KLIM3, MLK3, FZ1]
---

**Purpose.** T360: a VMO's id is `tag(32) | gen(16) | index(16)`. The tag is the family's slot in `klock::famtab` and that slot's
generation, split 20/12 at 4 GiB (KLIM3). CNT1 retires a slot at the end of its generations, so a boot can make only about 2^32
families. At 100,000 VMO creations a second that runs out in about 12 hours, and after that every VMO creation fails, and with it
every process, file and stack. A family's own slots retire after 2^16 uses in the same way. The owner chose T360's option 2 (OD415,
KERNEL-V1-SPEC amendment of 2026-12-16):

- A VMO's place (its family's tag and its slot in the family) is reused, and its generations wrap.
- Every VMO has a **uid**, a `u64` that is never reused.
- Every holder holds a `VmoRef { id, uid }`, and every resolution checks the uid. A holder that outlives its VMO therefore finds
  "gone", never another VMO.

Read OD415 and the spec amendment first. The design is there; the children say how to build it.

## The children, in order

| # | Item | What | Size (lines of diff) | Review | Blocked by |
|---|---|---|---|---|---|
| 1 | VID1 | Every VMO record gets a uid (per-hart blocks of one counter). `VmoRef` replaces the bare id in every holder outside `Vmos`. `MemAccess` resolves only a `VmoRef` and checks the uid. Shared futex keys are (uid, offset). | 1200-1800 (mostly mechanical: signatures and fields) | Fable, own PR | none |
| 2 | VID2 | Generations wrap: famtab tag slots, `FamSlots` and a family's `SlotTable` reuse their slots, and nothing is retired. The in-family split becomes 24-bit index and 8-bit generation. The `ff=` hooks and the smoke's two-hart kernel-only boot run with every place wrapping. | 350-600 | Fable, own PR | VID1 |

VID2 must not land before VID1. Until every holder checks the uid, a wrapped place could be mistaken for the VMO that had it before.
Each child keeps its own feature PR, because both get a Fable review. Feature PRs only build (OD405). The engineer runs each ticket's
new host tests once, targeted. The suite and the boots run at the epic gate.

## Principles that bind both children (`docs/reference/CONCURRENCY.md`)

- **No new lock and no new take of a lock.** The uid counter is an atomic taken once per 1024 creations per hart. A uid check is a
  compare inside a section that is already open. A stale ref resolves through the existing `fam` path, which already takes the
  family's `VMO` lock. If an engineer finds a change needs a new take, it is a design question: stop and ask. Otherwise the
  owner-approved lock census rule applies (`make os-ktest-4` with `OS_CENSUS_OUT`, `scripts/lock_census.py check`, stated in the PR).
- **No retry, no wait.** A ref whose uid does not match answers exactly what an id of a gone VMO answers today. Every caller already
  handles that: a call gets BAD_HANDLE or BAD_STATE as now, a swap write is cancelled, a pager wait finds its page gone, a fence
  sleeper is not on that list. No caller loops on it.
- **No scan.** A uid check is O(1) at the slot the id names. Nothing walks a table to find a VMO by uid. There is deliberately no
  uid-to-VMO index: the id is the index, the uid only confirms.

## Done

Both children merged, and the epic gate green on the pull request into `main`. VID2 puts the wrap into the two-hart kernel-only boot
(`os-ktest-2`), so the smoke's boots at one, two and four harts are its QEMU check. In the closing commit the manager:

- closes VID1, VID2, this item and **T360** (`work.py done`);
- takes T360 out of FZ1's `blocked_by`;
- confirms INVARIANTS CNT1 and F3 and SYSCALLS' futex SHARED paragraph read as VID1 and VID2 left them.
