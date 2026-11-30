---
id: Q-MEMFINISH
kind: decision
title: Spec questions of the memory-finish epic (nine: six amendments, two that need none if read as recommended, one limits question), to settle before it starts
area: kernel
horizon: near
epic: memory-finish
refs: [MEM0, KERNEL-V1-SPEC, SCHED-SMP-SPEC, OD152, OD153, OD159, OD192, OD199, OD209, OD210, OD211, OD212]
---

The owner asked (2026-11-30) that every point where building the memory-finish epic (`MEM0`) would change a file under
`docs/specs/`, or where a spec and the code disagree in a way the epic touches, be settled before the epic starts. No
spec has been edited. Each question names the spec text at issue, what the epic needs, the options and a
recommendation; the rule for a gap is OD209 (follow Windows NT where the design is silent). The tickets that wait on an
answer have this item in `blocked_by`. Q1 to Q5 and Q7 need a spec amendment (user-approved, as the 2026-11-29 ones were);
Q6 and Q9 need one only if the owner prefers the option that adds a flag; Q8 needs none.

## Q1. `vmo_decommit` "credits the job" (KERNEL-V1-SPEC 3.5). Blocks T306.

- **Text:** KERNEL-V1-SPEC 3.5, the `vmo_decommit` row: "WRITE. Frees the VMO's own committed pages in the range, removes
  them from every mapping, credits the job."
- **Conflict:** OD199 (2) and OD211 (owner, 2026-11-30): an ordinary VMO keeps its charge through a decommit; only a
  RESERVE VMO's charge is credited. The code and `SYSCALLS.md` already do that; the spec row says every decommit credits.
  The 2026-11-29 amendment (commit accounting) does not mention decommit.
- **Needs:** T306's partial `munmap` gives memory back by decommitting a RESERVE VMO; the row should say which decommit
  credits.
- **Options:** (a) amend the row: "credits the job for a RESERVE VMO; an ordinary VMO keeps its charge until it is
  destroyed (OD211)"; (b) leave the row and treat the 2026-11-29 amendment as overriding it by implication.
- **Recommendation: (a).** It is what OD211 decided and what NT does (`MEM_DECOMMIT` returns the commit of reserved
  private memory; a committed section keeps its commit until it is deleted).

## Q2. The prepaid page reservation (KERNEL-V1-SPEC 4.7, second bullet, and section 6). Blocks T255.

- **Text:** 4.7: "The job ledger is not consulted on every page fault: an address space holds a small prepaid
  reservation of pages from its job (64), refilled and returned in batches, so the ledger lock is taken once per batch.
  J1 holds with reservations counted as usage." Section 6: "the job ledger is reached through reservations (section
  4.7)".
- **Conflict:** OD199 (4): the prepaid pool (`Reservation`) is gone; under commit accounting a fault takes a page that
  was paid for when it was committed, so a fault never charges. The code has no reservation; the spec still describes
  one. (T255's T201 part, the idle return of reservations, is closed as moot by this plan.)
- **Options:** (a) amend 4.7 and section 6: the fault path never charges (memory is charged when committed: the
  2026-11-29 amendment), so there is no reservation; (b) build a reservation again (nothing needs one).
- **Recommendation: (a).** NT charges commit at the call and takes no charge at a fault.

## Q3. Who pays for the kernel heap's own frames (the 2026-11-29 amendment to 4.7, last bullet). Blocks T255.

- **Text:** "Every frame in use is charged to some job: the root services, the programs `init`'s launcher starts, and
  every kernel object." 4.7, first bullet: "... and the slabs backing them by size class."
- **Conflict:** the heap's grown pages, its slab pool and the free room in slabs are charged to no job.
  `docs/reference/INVARIANTS.md` J6 (L4) says so: "the kernel's own memory, the heap above all, is outside the commit
  and is meant to fit in the reserve: nothing enforces that bound". Objects in the heap are charged to their jobs (by
  requested size today; by size class under OD153 Q3, which T254 builds), but the frames the heap holds beyond them are
  nobody's.
- **Needs:** T255 must give the heap's growth a payer or a bound, so a failed growth cannot take the last frame a
  committed page needs.
- **Options:** (a) **as NT's non-paged pool**: the heap's growth is charged against the machine's commit limit as the
  kernel's own charge (a system account in the ledger, not a job), so a commit and a heap growth compete for the same
  limit and neither can take a frame the other was promised. Objects stay charged to their jobs at their size class
  (NT's pool quota), the small fixed reserve below the commit limit serves only the paths that must not fail (class N,
  T257 in M2), and a growth the commit refuses makes the call that needed it fail with NO_MEMORY. The amendment would
  read "every frame in use is charged to some job, or, for the kernel heap's own room, to the kernel's charge against
  the commit limit". (b) Keep the heap outside the commit and enforce J6's bound: the heap may grow only into the
  reserve, and a growth beyond it is refused (the reserve must then be sized for the heap's worst case; the commit limit
  falls). The amendment says the heap is the reserve's. (c) Charge the heap's frames to the root job (no limit, so it
  bounds nothing; rejected in T255's plan).
- **Recommendation: (a).** It is NT's model, it keeps the reserve small and for class N only, and it makes J6's L4 an
  enforced identity rather than a hope.

## Q4. Kernel-half unmaps "stay unbuilt" (SCHED-SMP-SPEC 3.10). Blocks T303.

- **Text:** SCHED-SMP-SPEC 3.10, the shootdown bullet: "Kernel-half unmaps (returning kernel stack slots, T68) stay
  unbuilt." Also its 3.10 table (`MAX` row, "Slots are never unmapped or returned (T68)"), the deferral list in its
  task table ("returning kernel stack slots (T68)") and T-SPEC section 1 ("returning them needs a shootdown and is
  deferred (T68)").
- **Conflict:** OD210 (owner, 2026-11-30): kernel-stack slots are returned, with a shootdown before the frames are
  freed.
- **Options:** (a) amend SCHED-SMP-SPEC 3.10: "Kernel-stack slots above a high mark are trimmed at a safe point with no
  lock held: unmapped under the kernel table's lock, every other online hart flushed, and only then the frames freed
  (TLB2). The table frames under the stack window are never freed (the stale-entry walk relies on it)"; leave the
  table rows and T-SPEC as the history they are. (b) No amendment: treat "stay unbuilt" as the state at the time.
- **Recommendation: (a)**, so the spec describes the end state OD210 chose.

## Q5. An atomic replace flag on `process_map` (KERNEL-V1-SPEC 3.5). Blocks T306.

- **Text:** 3.5, the `process_map` row: "Adds the flag ANYWHERE: ...". No other flag is named.
- **Needs:** POSIX `MAP_FIXED` over an existing mapping is unmap-then-map in the C library today (T208 item 9): a
  failure after the unmap has lost the old range, and a sibling thread touching it in between faults. Atomic replacement
  needs the kernel.
- **Options:** (a) amend 3.5 to add **REPLACE**: the range may be mapped already; whatever is there is unmapped and the
  new mapping made in one call, all or nothing (on any refusal the old mappings are untouched), with the shootdown
  before the old frames can be freed (TLB2). NT's `MapViewOfFile3` and `VirtualAlloc2` with `MEM_REPLACE_PLACEHOLDER`
  replace a placeholder atomically. (b) No kernel flag: the C library keeps unmap-then-map and T208 item 9 is recorded
  as accepted (POSIX allows the loss except for EINVAL).
- **Recommendation: (a).**

## Q6. `COMMIT` opt-in at `vmo_create` (OD159) and the flag list of KERNEL-V1-SPEC 3.5. Blocks T307 (its kernel PR).

- **Text:** 3.5, the `vmo_create` row: "`flags`: RESIZABLE" (the 2026-11-29 amendment adds RESERVE).
- **Needs:** OD159 (T58 item 5): `COMMIT` leaves the default VMO rights and becomes opt-in at `vmo_create`. A new flag
  would be a change to that row.
- **Options:** (a) a new `vmo_create` flag that asks for COMMIT (amend 3.5). (b) **No new flag: RESERVE is the
  opt-in.** Since OD192 an ordinary VMO is paid for whole when it is made, so `vmo_commit` on it only takes frames that a
  touch would take anyway and spends nobody's quota; the right matters only for a RESERVE VMO, where a holder could spend
  the creator's commit. So the handle `vmo_create` returns carries COMMIT only for a RESERVE VMO, `Rights::VMO` loses
  it, and an ordinary VMO's `vmo_commit` (a prefault) needs WRITE only. No spec text changes (3.5 names no rights);
  `SYSCALLS.md` changes in place. (c) Keep the kernel default and narrow in user space (against OD159).
- **Recommendation: (b)**: it meets OD159's intent with no amendment, and matches NT, where committing reserved memory
  is the act that charges and needs the right to the reservation, and committed memory needs none.

## Q7. One lock per VMO family, and the store (KERNEL-V1-SPEC 4.3 and section 6). Blocks T305.

- **Text:** 4.3: "Each family (a VMO and everything created from it by `vmo_create_child`) has one lock; unrelated
  families do not contend. This replaces the single `VMO` lock class of SCHED-SMP-SPEC 3.3 with a class of one instance
  per family, same position in the order, never two held." Section 6: "`VMO` is one instance per family".
- **Needs:** the store has state that belongs to no family: the slot table and its free list, the dying list, the zero
  frame, the copy log, the pager-need slot, the DMA total. Something must guard a slot's allocation and a lookup by id
  while no family lock is held, and `pager_supply` moves frames between two families (an anonymous source and the pager's
  VMO).
- **Options:** (a) a new lock class `VMOSTORE`, a leaf taken inside a family lock (or alone) and before `JOBS`, held
  only for the slot table and the store's lists; a family is reached through its VMO object (the handle's object holds
  the family), so a fault needs no store lock; `pager_supply` is two-phase (the frames leave the source under its family
  lock, are held in transit and counted by the ledger audit, and enter the target under its own), so "never two held"
  stands. This adds a class to the order of SCHED-SMP-SPEC 3.3 and section 6 (and INVARIANTS C1/K5, which change in
  place). (b) The same without a new class: a lock-free slot table (atomic slots with generation checks), so only family
  locks exist; no amendment, much more unsafe-adjacent code. (c) Keep one store lock (no per-family locks): contradicts
  4.3 and needs it amended.
- **Recommendation: (a).** It is the smallest change that builds 4.3 as written; NT likewise keeps a lock per control
  area (a section's family) and separate system-wide locks for the structures no section owns. If (a) is approved, the
  amendment to section 6 names the new class and its position.

## Q8 (no spec change). The kernel-bytes limit is an eighth of the page limit. Blocks T254.

- **Background:** OD152 moves kernel stacks and page tables to `KernelBytes`; T254's Q1 also asked about the fraction,
  which OD152 did not answer. A job's kernel bytes are its page limit times 512 (`kcore::job::KERNEL_BYTES_FRACTION`),
  so after the move a thread costs 20 KiB of kernel bytes (16 KiB of stack and the 4096-byte record): 40 pages of page
  limit per thread, against 4 pages plus 8 today. A job of 64 pages could have one thread.
- **Options:** (a) **a kernel-bytes limit of its own**, set by `job_set_limits` (a new field in the limits record; 0
  keeps today's derived default), as NT's quota limits carry a non-paged-pool limit apart from the page-file limit; (b)
  keep one eighth and retune the jobs and tests that need more threads; (c) a larger fraction (one quarter).
- **Recommendation: (a)**, with the default unchanged. The record and `SYSCALLS.md` change in place (an ABI addition with
  the version bumped as the ABI rules say); no spec names the fraction.

## Q9 (no amendment if read as recommended). What a child that can never be written is charged. Blocks T307 (PR A).

- **Text:** the 2026-11-29 amendment to 4.7: "A writable copy-on-write child (`vmo_create_child`, `process_clone_region`) is
  charged its whole size when it is made, since each of its pages may need a private copy." 3.5's `vmo_create_child` row:
  "READ on the source. `flags` is exactly one of SNAPSHOT or PRIVATE".
- **Needs:** T29 gives each boot-image file a PRIVATE child of the image VMO, made in memfsd's job and handed out read-only.
  Charged whole, memfsd's job pays the size of every file it serves once more (no frames, only commit), against its 32 MiB
  limit (OD195 (4)); the image holds the suite (T262), so that can be most of the limit.
- **Options:** (a) **a child made from a handle without WRITE is not writable**: its handle never carries WRITE, nothing can
  copy into it, and it is charged nothing (only its record, as kernel bytes), as NT charges no commit for a read-only view of
  a section. 3.5 names no rights for the child's handle and the amendment charges only a "writable" child, so this reads the
  text as written and needs no amendment; `SYSCALLS.md` states it. (b) A new `vmo_create_child` flag READ_ONLY: amends 3.5's
  "exactly one of SNAPSHOT or PRIVATE". (c) Charge it whole and raise memfsd's limit.
- **Recommendation: (a).** T263's plan read memfsd's image handle as having no WRITE (2026-11-24); T307 confirms it (or
  narrows the handle first), so its children are read-only by construction.

## Not questions (recorded so nobody asks again)

- Decommit, shrink of kernel stacks, the creator paying for shared VMOs and the NT rule: decided (OD209 to OD212).
- PROT_NONE needs no spec change: KERNEL-V1-SPEC 3.5's `process_protect` row asks only for permissions within
  `max_perms` and never W with X; "read is always implied" is `SYSCALLS.md`'s, which changes in place.
- The per-job region count (T208 item 1): KERNEL-V1-SPEC 2.5 asks that per-process ceilings be the job's quota; PL8 built
  `job_set_region_limit`, and OD201 charges each region's record as kernel bytes, so a job's regions in all its spaces
  are bounded by its kernel bytes. Struck in T208.
