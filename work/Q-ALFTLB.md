---
id: Q-ALFTLB
kind: decision
title: Spec questions of the allocator-leaf epic (two, both amendments), to settle before it starts; tlb-scaling needs none
area: kernel
horizon: long
refs: [ALF0, TLB0, T271, T311, OD154, OD199, OD209, OD213, OD216, KERNEL-V1-SPEC, SCHED-SMP-SPEC]
---

Written 2026-11-30 while planning the next two memory epics (M2 `allocator-leaf`, umbrella `ALF0`; M3 `tlb-scaling`, umbrella
`TLB0`). Every question here would change spec text, which only the owner may approve, so each is asked before work starts.
Nothing under `docs/specs/` was changed. The rule for what the design leaves open is OD209 (follow Windows NT), but here the
specs speak, so the owner decides.

**The tlb-scaling epic needs no spec change.** Checked against SCHED-SMP-SPEC 3.10 (`ran_on`, the `UnmapBatch` of 64 pages,
one `sbi_remote_sfence_vma_asid` per contiguous range, TLB2), KERNEL-V1-SPEC 3.1, 3.3, 5.3 and 5.4 and OD158 (which answered
T261's six questions): T261's three PRs, T312 (stage 2) and T313 (the old call shapes) build what the text already says.
`docs/reference/INVARIANTS.md` (SMP5, TLB1, TLB2) changes in place with the code.

## Q1. Where the leaf frame allocator's lock sits in the lock order (blocks T271, and with it T311)

**Context.** OD154 decided that the frame allocator is a leaf: its own small lock or per-hart caches, metadata from boot
memory, no allocation of its own, callable by any holder of any lock; the slab layer refills from it; the frame database
(ownership, reference counts) is a layer above. Today the free lists and the reference counts are one structure
(`kcore::frame::FrameDb` over `kcore::buddy::Meta`) under `FRAME`, class 12 of SCHED-SMP-SPEC 3.3 as amended (2026-11-25,
2026-11-30: `OBJ` 1, `AS` 2, `PROCS` 3, `FUTEX` 4, `VMO` 5, `VMOSTORE` 6, `JOBS` 7, `PI` 8, `TT` 9, `RQ` 10, `KSTACK` 11,
`IOMMU` 12, `FRAME` 13, `HEAP` 14, `ENTROPY` 15, `UART` 16 in `klock`'s numbering). Every memory section
(`kernel/src/vmofam.rs` `Session::take_tail`) holds a family lock, `JOBS` and `FRAME` for its whole run, and the code under
them allocates (`FMap`, `Vec`), so the heap runs under `FRAME`. The heap therefore cannot take `FRAME`: it keeps a pool of
frames stocked at safe points and falls back to `linked_list_allocator` (`kernel/src/heap.rs`). A leaf callable from inside
the heap needs a class the heap may take, and the heap is entered with `FRAME` held: there is no place for it in the table
as written.

**Options.**

- **(a) A new leaf class after `HEAP`** (call it `PALLOC`; before `ENTROPY`), taken with interrupts off (the heap allocates
  from interrupt handlers), guarding the free lists and the refill and drain of the per-hart caches. `FRAME` keeps its place
  and guards the frame database's records (reference counts, the IOMMU marks). The heap refills a slab inline under `HEAP`;
  any code may take a frame under any lock. The database layer takes a frame from the leaf and sets its count under
  `FRAME`; a count that falls to zero gives the frame to the leaf under `FRAME`.
- **(b) A new class between `FRAME` and `HEAP`**, and the heap lets `HEAP` go before it asks for a frame (a two-phase slab
  refill: a frame first with only the allocator's lock, then `HEAP` to carve it). Same layering as (a); the heap's refill
  path becomes a retry loop in interrupt context.
- **(c) No new class: `FRAME` itself moves after `HEAP`** and is the one innermost lock for the free lists and the records
  (NT's classic PFN lock, held per operation). This needs every section to stop holding `FRAME` across its work first
  (T311), so T271 could not land before T311's restructuring of every memory path.

**Recommendation: (a).** It is the smallest change to the order (one row added, nothing moves), it keeps the heap's refill
one-phase, and it lets T271 land on its own before T311. It is NT's order: pool expansion calls the memory manager for
pages, so the pool's lock is taken before the lock that hands out pages, and that innermost lock never allocates.

**Spec text it changes** (the owner's amendment, not written here):

1. SCHED-SMP-SPEC 3.3, the table: a row for the new class after `HEAP` (instances one; protects the free frame lists and the
   per-hart caches' refill and drain; IRQ yes; nested same-class no); `FRAME`'s "Protects" cell becomes "the frame
   database's records (reference counts); the free lists are the allocator's (`PALLOC`)".
2. SCHED-SMP-SPEC 3.10, the "Frames" bullet: "refills 16 under `FRAME` when empty ... drains 16 when full" becomes "under the
   allocator's lock".
3. KERNEL-V1-SPEC section 6, first paragraph: the list of changes to 3.3's order gains the new class.
4. Kept true, no change recommended: the SCHED-SMP-SPEC amendment of 2026-11-21 (a cached frame is allocated, reference count
   1, held by the cache) and KERNEL-V1-SPEC 4.1's first bullet ("Its per-frame metadata (reference count, order, list links)
   is an array sized from RAM and taken from boot memory"): the split keeps the records and the list links in arrays carved
   from boot memory. If the owner reads "an array" strictly as one, the bullet would say "arrays".

`docs/reference/INVARIANTS.md` C1 and K5 and `klock`'s class list change in place with the code (T271).

**Blocks:** T271 (both PRs), T311 (which builds on T271).

## Q2. "The job ledger is not reached from a fault at all": the code credits the ledger in a copy-on-write fault (blocks T311)

**Context.** The KERNEL-V1-SPEC amendment of 2026-11-30, item 2 (Q-MEMFINISH Q2, OD213 (2)) withdrew the prepaid page
reservation and says: "the fault path never charges and the job ledger is not reached from a fault at all". The code does
reach it. `kcore::aspace::Vmos::take_over` (reached from `page_found` on a write fault) credits a page to the hidden node's
job when a copy-on-write leaf takes over a frame nobody else sees (OD199 (3): a hidden node is charged the frames it holds,
so the charge moves with the frame), and `put` may charge an index leaf above the VMO's floor. So every fault section takes
`JOBS` (`vmofam::Session::take_tail`), and unrelated families meet at `JOBS` in a fault (OD219 notes it). T311 (narrowing
`JOBS` and `FRAME` out of the fault path, the rest of T204) cannot be finished as the sentence reads without a choice here.
Whether a fault can in fact *charge* (the leaf in `put`) is T311's first measurement; if it can, that is a defect T311
fixes by prepaying at commit, whatever the answer.

**Options.**

- **(a) Amend the sentence to what the design does:** a fault never charges; it reaches the ledger only to credit the charge
  that a copy-on-write takeover or merge gives back, and takes `JOBS` only on that path, briefly. A fault on an ordinary page
  takes no `JOBS` (T311).
- **(b) Keep the sentence; defer the credit out of the fault:** the family records the credits it owes, and the next call
  section of that family (or the dying-VMO drain) settles them under `JOBS`. The ledger audit (J6) gains a term, "credits
  owed", and a job sees its usage fall a little later than the takeover.
- **(c) Keep the sentence; a hidden node's charge does not move at a takeover:** it is credited when the node goes (a merge or
  a destroy), not frame by frame. Closest to NT (a copy-on-write view's commit is charged when the view is mapped and given
  back when it is unmapped; a fault neither charges nor credits), but it changes OD199 (3) (an OD, not a spec) and leaves a
  job charged for frames it no longer holds while a SNAPSHOT parent and child both live: a fork whose child writes every
  page pays for the memory twice until one side goes.

**Recommendation: (a).** The sentence was written to withdraw the reservation (Q-MEMFINISH Q2), and the takeover credit
(OD199 (3)) predates it and keeps "no VMO holds more frames than it is charged for" (COW2) exact. (b) adds an audit term and
a lag for no gain a test can see; (c) over-charges forking programs, the case S11-FORK (M4) will lean on. The cost of (a) is
that a copy-on-write fault still takes `JOBS` for a moment, which is rare next to ordinary faults.

**Spec text it changes:** KERNEL-V1-SPEC, amendment 2026-11-30, item 2, the sentence "so the fault path never charges and the
job ledger is not reached from a fault at all" (options (b) and (c) need no change to it; (c) needs an OD row amending
OD199 (3)).

**Blocks:** T311.
