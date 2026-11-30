---
id: MEM0
kind: slice
title: The memory-finish epic (umbrella): finish v1's memory contract and clear the memory debt, following Windows NT where the design is silent
area: kernel
horizon: long
complexity: H
change_risk: H
epic: memory-finish
refs: [KERNEL-V1-SPEC, OD152, OD153, OD154, OD159, OD187, OD192, OD199, OD200, OD201, OD203, OD209, OD210, OD211, OD212, TESTING, docs/prompts/memory-finish.md]
---

**Purpose.** v1's memory contract (KERNEL-V1-SPEC section 4 and its 2026-11-29 amendments) is built in its large parts: the
buddy and slab allocators (MM2, MM4), copy-on-write families (MM8), pagers (MM9), VMOs without caps (MM6), and since T294 and
T297 a commit ledger on Windows NT's model with no swap (OD187, OD192, OD199 to OD203). What is left is mostly debt: the
charging rules the owner decided but nobody built (OD152, OD153), stand-ins for spec text (one VMO lock for the store, the three
memory locks on every call), mapping semantics the C library fakes, two authority gaps, and tests that wait on deadlines. This
epic finishes those. It is the first of the memory roadmap the owner agreed on 2026-11-30: **M1 memory-finish (this epic)**;
M2 allocator-leaf (T271, T257); M3 tlb-scaling (T261); M4 posix-memory (S11-MMAP, S11-FORK, large user pages, dynamic linking);
M5 reclaim and swap (design later).

**The rule** (OD209): where the memory design is silent, follow what Windows NT does. The addendum
`docs/prompts/memory-finish.md` says how; the manager and every engineer read it with `manager.md` and `engineer.md`.

**The branch** is `epic/memory-finish`, cut from `main` when the owner has answered `Q-MEMFINISH` (every child that changes a
spec's subject waits on it, and so does this umbrella). Every child is a feature PR (or two, where its text says) into the epic.

## Spec questions for the owner

All in `Q-MEMFINISH` (one decision item, so the epic starts when it is answered). In short:

| Q | Spec and text | What the epic needs | Recommendation | Blocks |
|---|---|---|---|---|
| 1 | KERNEL-V1-SPEC 3.5, `vmo_decommit` "... credits the job" | only a RESERVE VMO's decommit credits (OD199 (2), OD211; built, `SYSCALLS.md`) | amend the row (NT's `MEM_DECOMMIT`) | T306 |
| 2 | KERNEL-V1-SPEC 4.7 bullet 2 and 6: "a small prepaid reservation of pages (64) ..." | none exists since OD199 (4); a fault never charges | amend: no reservation | T255 |
| 3 | 2026-11-29 amendment: "Every frame in use is charged to some job" | the heap's own frames have no payer (J6 L4 says so) | charge heap growth to the machine's commit as the kernel's own charge (NT's non-paged pool); amend the sentence | T255 |
| 4 | SCHED-SMP-SPEC 3.10: "Kernel-half unmaps (returning kernel stack slots, T68) stay unbuilt" | OD210 returns them | amend 3.10 | T303 |
| 5 | KERNEL-V1-SPEC 3.5 `process_map`: only ANYWHERE | an atomic REPLACE for `MAP_FIXED` | add REPLACE (NT's `MEM_REPLACE_PLACEHOLDER`) | T306 |
| 6 | KERNEL-V1-SPEC 3.5 `vmo_create` flags | OD159's `COMMIT` opt-in | no new flag: RESERVE is the opt-in (no amendment) | T307 B |
| 7 | KERNEL-V1-SPEC 4.3 and 6: one lock per family, "never two held" | a guard for the store's own state; `pager_supply` spans two families | a leaf class `VMOSTORE` (amend 6 and the order), `pager_supply` two-phase | T305 B |
| 8 | (no spec) kernel bytes are an eighth of the page limit | after OD152 a thread costs 40 pages of limit | a settable kernel-bytes limit, default unchanged (NT's separate pool quota) | T254 |
| 9 | 2026-11-29 amendment: "A writable copy-on-write child ... is charged its whole size" | T29's read-only child of the boot image | a child made from a handle without WRITE is not writable and costs nothing (no amendment) | T307 A |

## The children, in order, and why

| # | Item | What | complexity / change_risk | Review | Why here |
|---|---|---|---|---|---|
| 1 | T308 | Ledger checks wait on an event; the large-mapping tests fit Miri | M / M | Fable if a credit or signal moves in the kernel, else default | Every later child changes credits that these waits read; events make a slow credit name itself. First so the epic's own checkpoints are clear. Miri: the owner's `os-miri-2` piece did not finish |
| 2 | T254 | Kernel stacks and page tables in `KernelBytes` (inside the machine's commit); record sizes from the types; slab slack by size class | M / H | **Fable** | OD152 (1), OD153 Q3, OD195/OD201's measured constants; the ledger resource every later child reads |
| 3 | T255 | Frames under pressure: the heap's growth has a payer, the reserve is enforced, no frame stranded in a hart's cache, one small-RAM exhaustion boot | H / H | **Fable** | T81/T203/T200; under commit accounting a stranded cached frame breaks "a committed fault always finds its frame". After T254 (same admission code) |
| 4 | T304 | Lock narrowing: calls that touch no memory take none of the three memory locks; the `kmem` guards hand out no public references | H / H | **Fable**, own PR; **smoke by hand after** | T204 (and T199 (2), T253 (3), T225 from T256): every syscall's lock set. Stage toward T271 |
| 5 | T303 | Kernel-stack slots returned: a trim at a safe point, a shootdown before the frames are freed | H / H | **Fable**, own PR; **smoke by hand after** | OD210 (T68); the first unmap of kernel mappings. After T254 |
| 6 | T305 | The VMO store: free list in fixed chunks (PR A); one lock per family (PR B) | H / H | A default; **B Fable**, own PR; **smoke by hand after B** | OD203's leftover; KERNEL-V1-SPEC 4.3 (T199 (1) from T256). B after T304 (it replaces the `VMO` part of the guards) |
| 7 | T306 | PROT_NONE, an atomic REPLACE for `MAP_FIXED`, a partial `munmap` that gives memory back, a split thread stack freed whole | M / H | **Fable** | T208 (4), (7), (9), (10); OD211's decommit rule put to use by the C library |
| 8 | T307 | A boot-image file's VMO is that file (PR A); `vmo_write` all or nothing and `COMMIT` opt-in (PR B) | M / M | A default; **B Fable** | T263's T29 and T58 (3) to (5): memory authority |

`blocked_by` holds the real dependencies: `Q-MEMFINISH` (T254, T255, T303, T305, T306, T307), T254 before T255 and T303, T304
before T305. The rest of the order is the manager's to change for a reason (`manager.md`), with two rules: a child that changes
the lock set (T304, T303, T305 B) goes alone and gets its checkpoint smoke before the next risky one starts; and T306 and T307
B, which both change `kcore::aspace`'s VMO paths, go after T305 B so they are written against per-family locks, not rebased onto
them.

## How each is checked (TESTING rule 8)

| Item | Host (logic) | Suite (syscall behaviour) | QEMU only for the machine |
|---|---|---|---|
| T308 | Miri file timings (experiments) | `a_jobs_credit_follows_its_terminated_signal`, the job signal, every converted wait | none new |
| T254 | spawn and map charge in kernel bytes and commit; `charged_bytes` against the slab classes; record sizes by a counting allocator | the charging tests read kernel bytes; `kernel_records_are_charged_for_what_they_hold`; the ledger audit | none new |
| T255 | commit model with the kernel's charge (L4 as an identity); `fcache` tight mode, cross-hart free (shuttle), misuse; the `klock` cell (Miri-ready) | none new | the one small-RAM (or lowered-commit) exhaustion boot, OD153 |
| T304 | the narrow functions run with no `Mm` | `handle_calls_take_no_memory_lock` (a per-hart lock-take count) | the `os-count` instruction counts (existing job) |
| T303 | `SlotSet` model; Kani on the stack formula with holes | 500 threads, join, idle: frames fall, audit holds | negative control `fault-kstack-trim-no-shootdown` (soak tier, owner-run) |
| T305 | free-list block size; loom/shuttle of two families and two-phase `pager_supply` | `unrelated_families_do_not_contend` at four harts | none new |
| T306 | region model with no-access regions; REPLACE model, all or nothing; allocation-failure sweep | guard page, atomic replace, partial `munmap` gives back, split stack freed | none new; the C transcript is the independent oracle |
| T307 | `bootimg` page alignment; `write_is_all_or_nothing` in the reference models; rights | `memfsd_gives_each_file_its_own_vmo` | none new |

No child adds a boot to smoke (rule 2) except what the owner decides about T255's exhaustion boot (OD153 Q5).

## What "done" means for the epic

1. `Q-MEMFINISH` answered and its amendments made by the owner's leave; every child merged into `epic/memory-finish`, its
   acceptance met as its item says, each kernel or security slice reviewed as its row says.
2. The checkpoint smokes after T304, T303 and T305 B were green (the manager starts them: `gh workflow run ci.yml --ref
   epic/memory-finish`), and the closing smoke is green: the kernel-only boots at one, two and four harts, the release boot,
   both suite shards at four harts, the instruction counts.
3. `docs/reference/SYSCALLS.md` and `INVARIANTS.md` (J1, J2, J6, C1/K5, TLB2, V2, the `KSTACK` and `VMO` rows) describe what
   was built.
4. The manager closes the children with `work.py done` in the epic's closing commit, then this umbrella, and asks the owner
   (never starts) for the soak pieces this epic's tests live in: `os-miri-2` (T308's verification), the negative controls
   (T303's), `os-allocfail` (T306's sweep), and whatever the owner wants beyond.

## Explicitly left out, and where it goes

- **T271** (the leaf frame allocator, OD154) and **T257** (class N outside the scheduler): M2, allocator-leaf. T271 is blocked
  by T255 and T304.
- **T261** (`ran_on` shootdowns, counters, ASIDs) including **T189 (3)** (the `ff=vmogen` name): M3, tlb-scaling. T189 (3) stays
  there because its test is the shared end-of-range counter boot (T261's plan A5); T305 A only keeps retired slots off the free
  list.
- **S11-MMAP, S11-FORK**, large user pages, dynamic linking, T138 step 2 (a program in memory once): M4, posix-memory.
- **Reclaim and swap**: M5, to be designed.
- **T265** (T227, T278, T270): stays its own item (intermittent hunts close on a named cause, OD160); see its 2026-11-30 note
  and T308.
- **T208** items 2, 3 and 6, **T256**'s other parts, **T263**'s other parts: not memory debt of v1's contract.

## Closed, merged, moved or struck by this plan (2026-11-30)

- Recorded **OD209** (follow NT where the design is silent), **OD210** (kernel-stack slots returned, T254 Q2), **OD211**
  (decommit credits only a RESERVE VMO), **OD212** (the creator pays for a shared VMO).
- **T254** re-scoped: T68 moved to **T303**; T202's exactness struck as built by T297 (OD200); its unit kept, with slab slack
  and record sizes from T255.
- **T255** re-scoped to frames under pressure: **T249** struck (built, PR 542), **T201** struck (moot since OD199 (4)), T200's
  routing struck as overtaken (its findings kept), **T204** moved to **T304**.
- **T256**: T199 item 1 moved to **T305**; T199 item 2, T253 item 3 and T225's `Kmem` half moved to **T304**.
- **T208**: item 1 struck (PL8 and OD201), item 8 struck (T297), items 7, 9, 10 and the stack half of 4 moved to **T306**.
- **T263**: T29 and T58 (3) to (5) moved to **T307**; T58 (1) struck (OD159), T58 (2) struck (built by T297).
- **T271**: now also blocked by T304. **T265**: a coordination note; not moved.

## Answers (2026-11-30, OD213)

The owner answered Q-MEMFINISH as recommended, with one tweak to Q9 (a read-only child is not charged its own size, but a SNAPSHOT's hidden node is still charged for the frames it holds). The amendments are made: KERNEL-V1-SPEC and SCHED-SMP-SPEC, amendments of 2026-11-30. Where this item says "waits for Q-MEMFINISH" or "recommended", read the recommended option as decided.
