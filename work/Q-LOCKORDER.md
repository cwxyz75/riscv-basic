---
id: Q-LOCKORDER
kind: decision
title: "Approve the fix plan's spec amendments: seven lock classes' places in SCHED-SMP-SPEC 3.3, IOMMU-SPEC's deferred destruction and lock rules, the census reading for moved work, and a LARGE VMO's 2 MiB blocks"
area: sched
horizon: near
refs: [OD330, OD331, OD332, OD333, OD334, ORG2, ORG4, ODV1, ODV2, ODV4, TTB3, OLF1, MLK2, SCHED-SMP-SPEC, IOMMU-SPEC]
---

**Question.** The fix plan's tickets (OD331 to OD334) need spec text that only the owner may approve (CLAUDE.md: an agent never edits a spec).
Each ticket named below is blocked until its part is approved and written as a dated amendment. The planner's recommendation is **yes to all**.

**1. SCHED-SMP-SPEC 3.3, the order** (as amended on 2026-12-04 (b), 2026-12-06 (e), 2026-12-07 (f) and 2026-12-08 (h)). New classes, none
with one instance, each with its place (the classes in between keep their relative order):

`OBJ0 < COLLECTOR < HT < `**`PROC`**` < `**`THREAD`**` < AIA < `**`IRQSRC`**` < OBJ < PORTQ < TIMERQ < `**`CPUTIMERS`**` < AS < `**`PROCS`**` < FUTEX < VMO < VMOSTORE <
(per-job, LGS3) < PI < TT < RQ < KSTACK < `**`IODOM`**` < IOMMU < SLOTGROW < FRAME < HEAP < PALLOC < ENTROPY < UART < SLOTLIST`

| Class | Instances | Protects | IRQ | Two at once | Ticket |
|---|---|---|---|---|---|
| `PROC` | per process | the process record's body (`live_tids`, `stacks`, `stack_hint`, `exc_channel`, `kernel_end`, `vmos`) | no | no | OLF1 (Q-b5) |
| `THREAD` | per user thread | its user part (suspend state, `parked`, `exc_pending`, `initial_regs`, `pending_regs`, `exc_room`, the FP and vector records) | no | no | TTB3 (Q-b6) |
| `IRQSRC` | per interrupt source | the source's route word, and its aim, unmask and mask at the APLIC as one step | yes | no | ODV2 |
| `CPUTIMERS` | 64 buckets by a hash of the subject | the CPU-clock timer list | yes (timer) | no | ORG2 |
| `PROCS` | per shard of the process table | insert and remove (the epoch reads it); the 2026-12-04 (b) row "unused" and the base table's one-instance row are superseded | no | no | OLF1 |
| `IODOM` | per device domain | its page table, I/O address allocator, mapping lists, fault ring, state, vector slots and MSI table | yes (fault) | no | ODV4 |

Changed rows, in the same amendment:
- **`HT`**: also the kernel's own handle table, as instance 0, first when taken with a process's (ORG4).
- **`AIA`**: the writers' lock of the route table only; a device interrupt, a notice, an acknowledgement and a first wait read the route words with no
  lock. The sentence of (f) "under it a vector's grant and notice reach their objects' `OBJ`" becomes "a grant's" (ODV2).
- **`IOMMU`**: one instance per IOMMU unit; it protects the unit only (device directory, command and fault queues, soft-context ids, the domain slot
  directory); never taken per fence poll or per page (ODV4, OD330 (2)).
- **`TT`** per shard and **`PI`** per thread (two at once, ascending thread id) restated in the table, as (e) already says in words (TTB1, TTB2).
- **The 2026-12-04 (b) table's row 1** (what was under `OBJ0`) is withdrawn: (e) superseded it.
- **The page-fault path** is among the paths that take no object lock (amendment 2026-11-22 Part c's "repeats the fault under the big lock" is
  superseded; OMM3).

**2. IOMMU-SPEC** (ODV1, ODV2, ODV4; OD330 (1), (3)):
- **6.3**: steps 2 to 4 of a destruction that a handle close or a teardown began are completed by the kernel's device worker, a background kernel
  thread that the close wakes; the close returns once step 1 (the quarantine) is done. `iodomain_destroy` completes steps 2 to 4 of its own domain
  before it returns; its vectors' retirement, files and credit follow in the worker.
- **4.1 and 4.5**: a device domain gains the signal **TERMINATED** (bit 3, level): the destruction has completed (quarantined, every mapping
  released, every vector retired, every charge credited).
- **8.5**: a vector's placement is asked by the first `object_wait` or `interrupt_ack` and made by the worker after the call returns; a failed
  placement is asked again by the next wait or acknowledgement after its next fire (Q-b3; a fire in IRQ context cannot know the waiter's hart).
  `interrupt_deliver_here` stays synchronous. A wired acknowledgement's move is the worker's too; the unmask stays on the call.
- **11.1 and 11.2**: the lock rules of item 1 (route words read with no lock, `AIA` for writers, `IRQSRC`, `IODOM`, `IOMMU` for the unit, fences
  waited for with no lock), replacing "identities and routes under `OBJ`" and the single `IOMMU` instance over the domain store.

**3. The census rule (g), read for moved work.** (g) says a row is added "only for a take that the code already made and a run had not yet reached,
never for a new one". ODV1 and ODV2 move takes the code already makes (from `call_tail_drain` and `device_interrupt`) to paths of their own
(`device_worker`, `route_work`), as #913 and #914 did for `switch_reap` and `call_tail_drain`. The plan reads (g) as allowing the moved rows, each
labelled with its exception (2 for the worker, 3 for a route change). If the owner reads it otherwise, ODV1 and ODV2 cannot land as written.

**4. A LARGE `vmo_create`'s 2 MiB blocks (MLK2; the memory planner's Q-OMM-1).** A LARGE VMO commits 512 contiguous frames per block with one take of
`PALLOC` each (`kcore/src/aspace.rs:2719`), on an ordinary user call. (i) **Allowed as a batch** (exception 1: one take per 512 frames; the row
relabelled), recommended: a per-hart cache of 2 MiB blocks would hold 2 MiB idle on every hart. (ii) Not allowed: a per-hart cache of blocks.

**Why it matters.** Without item 1 the per-instance locks the plan's designs name have no place in the order; the engineer would have to choose
one, which OD326 (5) forbids. Items 2 to 4 are where the design changes what a spec promises.

Written by the fix plan (2026-12-08).
