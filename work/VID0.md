---
id: VID0
kind: slice
title: "The VMO ids epic (umbrella): a VMO's place is reused and its uid never is, so a boot can make VMOs for ever; a copy-on-write chain has no depth limit"
area: kernel
horizon: long
complexity: H
change_risk: H
epic: vmo-ids
blocked_by: []
refs: [OD415, OD416, OD399, T360, T361, T363, KERNEL-V1-SPEC, INVARIANTS, CNT1, F3, COW3, KW1, OD130, OD407, KLIM3, MLK3, FZ1]
---

**Purpose.** Two limits on VMOs that FZ1 must not freeze in:

- **T360, the lifetime of VMO ids.** A VMO's id is `tag(32) | gen(16) | index(16)`. The tag is the family's slot in `klock::famtab`
  and that slot's generation, split 20/12 at 4 GiB (KLIM3). CNT1 retires a slot at the end of its generations, so a boot can make
  only about 2^32 families. At 100,000 VMO creations a second that is about 12 hours, and after it every VMO creation fails. A
  family's own slots retire after 2^16 uses in the same way. The owner chose option 2 (OD415, KERNEL-V1-SPEC amendment of 2026-12-16):
  - a VMO's place (its family's tag and its slot in the family) is reused, and its generations wrap;
  - every VMO has a **uid**, a `u64` that is never reused;
  - every holder holds a `VmoRef { id, uid }`, and every resolution checks the uid. A holder that outlives its VMO finds "gone",
    never another VMO.
- **T361, the depth of a copy-on-write chain.** `MAX_FAMILY_DEPTH` 64 refuses a parent's 64th or so live `fork` child. It is also
  the only bound on every walk through a family. OD399 (3) promised to lift it before FZ1. The owner accepted (OD416,
  KERNEL-V1-SPEC amendment of 2026-12-16 (second)):
  - walks are bounded per slice instead (a subtree cursor, the copy log by thread, one budgeted climb primitive);
  - a family's **shape counter** makes a resumed climb start again if the family changed. After two restarts the climb finishes in
    one hold;
  - a SNAPSHOT of a source with at most 16 pages of its own copies them, so a forking parent's chain stays short.

- **T363, the 1 ms cap on timer slack** (VID6): Linux has no cap, and a thread today cannot set its own slack at all. It rides on this
  epic as a small kernel tidy item; it has nothing to do with VMOs.

Read OD415, OD416 and the two amendments first. The design is there; the children say how to build it.

## The children, in order

| # | Item | What | Size (lines of diff) | Review | Blocked by |
|---|---|---|---|---|---|
| 1 | VID1 | Every VMO record gets a uid (per-hart blocks of one counter). `VmoRef` replaces the bare id in every holder outside `Vmos`. `MemAccess` resolves only a `VmoRef` and checks the uid. Shared futex keys are (uid, offset). | 1200-1800 (mostly mechanical: signatures and fields) | Fable, own PR | none |
| 2 | VID2 | Generations wrap: famtab tag slots, `FamSlots` and a family's `SlotTable` reuse their slots, and nothing is retired. The in-family split becomes 24-bit index and 8-bit generation. The `ff=` hooks and the smoke's two-hart kernel-only boot run with every place wrapping. | 350-600 | Fable, own PR | VID1 |
| 3 | VID3 | The mapwalk's subtree is a pre-order cursor over ordered child sets (`FSet`), with no slot scan and no climb per node. The copy log is indexed by thread, with a node-to-threads index for the merge's retarget. | 600-900 | Fable, own PR | VID1 |
| 4 | VID4 | One budgeted climb primitive for every walk up a chain; the family's shape counter with a debug oracle; restart twice, then one hold; `pager_above` replaces a climb. `MAX_FAMILY_DEPTH`, `TooDeep`, `height` and `depth` go. | 900-1400 | Fable, own PR, **lock census** | VID3 |
| 5 | VID5 | A SNAPSHOT of a source with at most 16 own pages copies them in the unfence section and hangs the child beside the source: no new hidden node. | 400-650 | Fable, own PR | VID4 |
| 6 | VID6 | Timer slack has no maximum (T363), and a thread can set its own: `thread_set_sched`'s SLACK flag, the THREAD topic's `timer_slack`, `prctl(PR_SET_TIMERSLACK)`, inherited at creation. | 150-300 | default | none |

VID2 must not land before VID1. Until every holder checks the uid, a wrapped place could be mistaken for the VMO that had it before.
VID3 waits for VID1 because its cursor holds a `VmoRef` and both rewrite much of `kcore/src/aspace.rs`. VID6 is independent of all the others and may go at any point. VID3 and VID2 are independent:
a manager may run them in either order, but not in parallel worktrees on `aspace.rs`. Each child keeps its own feature PR, because all
get a Fable review. Feature PRs only build (OD405). The engineer runs each ticket's new host tests once, targeted. The suite and the
boots run at the epic gate.

## Principles that bind every child (`docs/reference/CONCURRENCY.md`)

- **No new lock and no new take of a lock** in VID1, VID2, VID3 and VID5. The uid counter is an atomic taken once per 1024 creations
  per hart. A uid check is a compare inside a section that is already open. The shallow snapshot's copy is made in a section the
  fence already holds. **VID4 changes the fault path's lock pattern** (a fault ends its family section and opens it again), so it runs
  the owner-approved lock census before its PR. Any other ticket that finds it needs a new take stops and asks.
- **No retry, no wait.** A ref whose uid does not match answers exactly what an id of a gone VMO answers today. A resumed climb whose
  family changed starts again **inside the kernel**, at most twice, and then finishes in one hold bounded by the family's nodes (KW1's
  backstop clause). No call returns RETRY, and no thread waits for another's walk. The design that deferred merges behind a fence was
  rejected for this reason (OD416 (4)).
- **No scan.** A uid check is O(1). There is no uid-to-VMO index: the id is the index, the uid only confirms. The subtree cursor
  moves by ordered-set searches. The copy log is found by thread. `pager_above` is a bit.

## Figures that stay, and why

| Figure | Where | Why it stays |
|---|---|---|
| `FAMILY_MAX_VMOS` 2^24 - 1 (VID2) | `kcore/src/aspace.rs` | encoding: the index half of an id. 16 M records is more than 60 GiB of heap, so the quota binds first |
| family slot generation 8 bits, tag generation 6 to 12 bits | `aspace.rs`, `kcore::vmofam` | encoding; they wrap, and the uid makes reuse correct |
| uid block 1024 (VID1) | the kernel's per-hart cursor | a tuning figure: one shared `fetch_add` per block |
| `WALK_BUDGET` 128 | `kcore/src/mapwalk.rs` | a bound on one slice's work (KW1) |
| restarts before one hold: 2 (VID4) | the climb's callers | a bound on retries inside the kernel |
| `SHALLOW_COPY_PAGES` 16 (VID5) | `aspace.rs` | a bound on one call's work: a 64 KiB copy |

## Done

Every child merged, and the epic gate green on the pull request into `main`:

- VID2 puts the wrap into the two-hart kernel-only boot (`os-ktest-2`), so the smoke's boots at one, two and four harts are its QEMU
  check;
- VID4's and VID5's suite tests (a chain of 1,000 SNAPSHOT children, 200 live fork children, a fork while writing) run there too.

In the closing commit the manager:

- closes VID1 to VID6, this item, **T360**, **T361** and **T363** (`work.py done`);
- takes T360 and T361 out of FZ1's `blocked_by`;
- confirms that INVARIANTS CNT1, F3, COW3 and KW1, and SYSCALLS' futex SHARED, `vmo_create_child` and `process_clone_region` text, read
  as the children left them.
