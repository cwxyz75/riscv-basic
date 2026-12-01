---
id: ALF0
kind: slice
title: The allocator-leaf epic (umbrella): the frame allocator becomes a leaf, linked_list_allocator leaves the kernel, class N gets frames, memory sections hold their locks per operation
area: kernel
horizon: long
complexity: H
change_risk: H
epic: allocator-leaf
blocked_by: []
refs: [KERNEL-V1-SPEC, SCHED-SMP-SPEC, OD138, OD154, OD155, OD209, OD213, OD216, OD217, OD219, OD223, MEM0, TLB0, TESTING, docs/prompts/allocator-leaf.md]
---

**Purpose.** M2 of the memory roadmap the owner agreed on 2026-11-30: M1 memory-finish (done, `MEM0`, PR 691); **M2
allocator-leaf (this epic)**; M3 tlb-scaling (`TLB0`); M4 posix-memory (S11-MMAP, S11-FORK, large user pages, dynamic linking);
M5 reclaim and swap (design later). OD154 decided the end state: a physical frame allocator that is a leaf (its own small lock
and per-hart caches, metadata from boot memory, no allocation of its own, callable under any lock), the frame database a layer
above it (the caller charges), the slab layer refilling from it, a reserve for the paths that must not fail, and the first-fit
heap gone. memory-finish built the stages (T255: the heap's frames charged to the commit, the reserve formula, tight frames;
T304: calls that touch no memory take no memory lock; T305: a lock per VMO family). This epic finishes it, and the part of
T204's narrowing that T304 left: a memory section still holds `JOBS` and `FRAME` for its whole run. M5 needs all of it
(reclaim allocates while memory is short; the paths that must not fail need frames that are there).

**The rule** (OD209): where the memory design is silent, follow what Windows NT does. The addendum
`docs/prompts/allocator-leaf.md` says how; the manager and every engineer read it with `manager.md` and `engineer.md`.

**The branch** is `epic/allocator-leaf`, cut from `main` when the owner has answered `Q-ALFTLB` (T271 and T311 wait on it, and
so does this umbrella). T257 does not wait on it and may start first. Every child is a feature PR (or two, where its text says)
into the epic.

## Spec questions for the owner

All in `Q-ALFTLB` (one decision item; the tlb-scaling epic needs none). In short:

| Q | Spec and text | What the epic needs | Recommendation | Blocks |
|---|---|---|---|---|
| 1 | SCHED-SMP-SPEC 3.3 (the lock table), 3.10 "Frames", KERNEL-V1-SPEC 6 | a lock the heap may take while `FRAME` is held | a new leaf class after `HEAP` for the free lists; `FRAME` keeps the database's records (NT: the pool's lock before the page allocator's) | T271, T311 |
| 2 | KERNEL-V1-SPEC amendment 2026-11-30 item 2: "the job ledger is not reached from a fault at all" | the code credits the ledger in a copy-on-write fault (OD199 (3)) | amend to "a fault never charges; it reaches the ledger only to credit what a copy-on-write takeover or merge gives back" | T311 |

## The children, in order, and why

| # | Item | What | complexity / change_risk | Review | Why here |
|---|---|---|---|---|---|
| 1 | T257 | Class N outside the scheduler: the last `nofail` sites that are not the scheduler's, exception delivery prepaid per thread (OD155 (4)), T248's guest scenarios | M / H | **Fable** | Shrinks what the frame reserve of T271 PR B must cover; independent of the questions, so it can start first |
| 2 | T271 A | The leaf allocator and the database split: free lists and per-hart caches under a leaf lock, `FrameDb` over its own records, slabs refilled inline (the pool goes), the heap's charge as headroom | H / H | **Fable**, own PR; **smoke by hand after** | OD154 (1) to (3); the lock order changes (Q1) |
| 3 | T271 B | `linked_list_allocator` leaves the kernel: large requests as frame runs, an early-boot arena, the heap window goes; the class-N reserve becomes frames (OD223) | H / H | **Fable**, own PR; **smoke by hand after** | OD154 (4), (5); KERNEL-V1-SPEC 4.2 as written; closes OD153's "the window never shrinks" gap |
| 4 | T311 | A memory section takes `JOBS` only to charge or credit and `FRAME` per frame operation; a fault on committed memory takes neither | H / H | **Fable**, own PR; **smoke by hand after** | T204's remainder (OD219's "unrelated families still meet at `JOBS` and `FRAME`"); the spec's sentence of Q2 |

`blocked_by` holds the real dependencies: `Q-ALFTLB` (T271, T311, this umbrella), T271 before T311. The rest of the order is the
manager's to change for a reason (`manager.md`), with two rules: each child that changes the lock set or the heap (T271 A, T271
B, T311) goes alone and gets its checkpoint smoke before the next starts; and T257 lands before T271 B if it can, so B sizes
the reserve for what is left.

## How each is checked (TESTING rule 8)

| Item | Host (logic) | Suite (syscall behaviour) | QEMU only for the machine |
|---|---|---|---|
| T257 | `ksys/tests/allocfail.rs` (exception delivery and `request_kill` with zero allocations), `pifutex_noalloc.rs`; the `NOFAIL` docs check | delivery at the job's kernel-bytes limit; the guest scenarios, each run once by hand | none new |
| T271 A | `palloc_noalloc.rs` (zero allocations, the floor), the buddy and cache models moved, a two-layer database model; shuttle: caches and the database on several harts | a frame taken with `FRAME`, `JOBS` and `HEAP` held; inline slab refills counted | the `os-count` instruction counts (existing job) |
| T271 B | the early-boot arena's bound; `commit_kernel.rs` with headroom and the reserve | heap and ledger tests unchanged; a large allocation's frames come back exactly | the whole smoke with the first-fit heap gone; one `os-ktest-exhaust` boot by hand |
| T311 | `vmofam_locks_concurrency.rs` with `JOBS` and `FRAME` as short locks | a fault on committed memory takes no `JOBS` (lock-take counters, `debug_stat` 241 to 243); `unrelated_families_do_not_contend` counts `JOBS` and `FRAME` waits | `os-count` (`page_fault_fresh_page`) |

No child adds a boot to smoke (rule 2).

## What "done" means for the epic

1. `Q-ALFTLB` answered and its amendments made by the owner's leave; every child merged into `epic/allocator-leaf`, its
   acceptance met as its item says, each reviewed as its row says.
2. The checkpoint smokes after T271 A, T271 B and T311 were green (the manager starts them: `gh workflow run ci.yml --ref
   epic/allocator-leaf`), and the closing smoke is green: the kernel-only boots at one, two and four harts, the release boot,
   both suite shards at four harts, the instruction counts.
3. The kernel builds without `linked_list_allocator` (`kernel/Cargo.toml`); `rt` and `home/kernel` keep theirs (OD53, the home
   computer's contract).
4. `docs/reference/INVARIANTS.md` (C1, K5, K6, FC1, J6, LN1, M3's oracles) and `SYSCALLS.md` (the exception calls) describe what
   was built.
5. The manager closes the children with `work.py done` in the epic's closing commit, then this umbrella, and asks the owner
   (never starts) for the runs this epic's tests live in: `os-allocfail` and the guest `kernel_allocation_failure_sweep`
   (overnight), `os-ktest-exhaust` and its control, the negative controls, `os-miri` pieces for the moved `kcore` models.

## Explicitly left out, and where it goes

- **The scheduler's own class N** (T247, T78, T163): T268 (intrusive per-thread links, OD155 (2)). The reserve covers it until
  then.
- **T191, T192** (a process's thread set, quadratic sweeps): moved out of T257 to **T310**, no epic.
- **Swap allowances** (pin counts, an owner word for reclaim, a non-resident PTE encoding, a memory-pressure event): not built
  (no spec calls for them). T271 shapes the frame database's record so a pin count or an owner word is a local addition, and
  keeps the tight-frame marks in one place; the addendum lists what each child must not make harder.
- **TLB work** (`ran_on`, ranged and per-ASID shootdowns, counters): M3, `TLB0`.
- **T265** (intermittent frame and teardown hunts): stays its own item (OD160); T271 B changes the frame oracles it reads (see
  the addendum and T265's note).

## Closed, merged, moved or struck by this plan (2026-11-30)

- Recorded **OD223** (the class-N reserve becomes frames of its own inside the fixed reserve below the commit limit; within
  OD154, OD213 (3), OD216 (3)).
- **T271** re-planned (two PRs) and tagged; now blocked by `Q-ALFTLB` only (T255 and T304 are done).
- **T257** narrowed to class N outside the scheduler and tagged; **T191** and **T192** moved to the new **T310**; the kstack
  free-list room struck as done by T303.
- **T311** made (T204's remainder).
- **Q-ALFTLB** filed (two questions).

## Answers (2026-11-30, OD224)

Q-ALFTLB is answered as recommended: Q1 (a), `PALLOC` after `HEAP`; Q2 (a), a fault credits the ledger only for a
copy-on-write takeover or merge. The spec amendments of 2026-11-30 (Q-ALFTLB) are written; the blocker is lifted.
