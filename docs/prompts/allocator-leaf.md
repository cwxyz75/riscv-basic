# The allocator-leaf epic: an addendum for its manager and engineers

Read this **in addition to** `docs/prompts/manager.md` or `docs/prompts/engineer.md`, after them. It applies to the
allocator-leaf epic (`epic/allocator-leaf`, umbrella `work/ALF0.md`) and to nothing else. Everything in `CLAUDE.md`,
`docs/reference/TESTING.md` and those prompts stands: feature PRs into the epic, no routine local tests, CI is the check, soak
and long runs only when the owner asks (OD142), `docs/specs/` off limits, no shortcuts or stand-ins. The reviewer rule of
`engineer.md` stands too; the umbrella's table names each child's.

## Before anything starts

T271 and T311 wait for the owner's answers to `work/Q-ALFTLB.md` (two questions, both spec amendments only the owner may
approve). T257 does not, and may be built first on the epic branch. The manager cuts `epic/allocator-leaf` when it starts T257
or when `work.py decisions` no longer lists `Q-ALFTLB`, whichever comes first, and starts no blocked child before its answer.
If an answer differs from the recommendation, the child is built as the answer says; if it needs a child re-planned (Q1 (b) or
(c) reshape T271 PR A; Q2 (b) or (c) reshape T311 and, for (c), need an OD amending OD199 (3)), the manager says so to the
owner instead of guessing.

## The rule: follow Windows NT where the design is silent (OD209)

The design is the specs (KERNEL-V1-SPEC 4.1, 4.2, 4.7 and its amendments; SCHED-SMP-SPEC 3.3, 3.10 and their amendments), the
OD rows (OD138, OD153, OD154, OD155, OD213, OD216, OD217, OD219, OD223) and `docs/reference/INVARIANTS.md`. Where they decide,
build what they say, even where NT differs (KERNEL-V1-SPEC 4.2's large requests are physically contiguous runs; NT's large
pool allocations are virtually contiguous). Where they say nothing, do what NT does, say so in the PR and record an OD row.
The NT behaviours this epic leans on:

| Question | NT | Here |
|---|---|---|
| Who may allocate pages | Pool expansion asks the memory manager for pages: the pool's lock comes before the lock that hands out pages, and nothing allocates pool under that innermost lock | Q-ALFTLB Q1 (a): a leaf class after `HEAP` (T271 A) |
| How long the page lock is held | The PFN lock is held for each page operation, never across a fault's work | T311: `FRAME` per frame operation |
| Commit at a fault | A fault charges no commit; commit is charged when memory is committed | OD187, OD192, OD213 (2); T311 (Q-ALFTLB Q2 for the copy-on-write credit) |
| Pool charged to the commit | Non-paged pool consumes system commit | OD216 (1); T271 A keeps it as charged headroom the inline refill draws from |
| Allocations that must not fail | Later NT has no must-succeed pool: callers handle failure | Class N shrinks (T257, then T268); what is left takes the reserve of frames (OD223) |
| Pinned pages | The PFN entry's reference count (I/O, locked pages) beside the share count | Not built; T271's database record is shaped so a pin count is a local addition (M5) |
| Low memory | A low-memory event signalled from the page lists' thresholds | Not built; the tight-frame marks stay in one place, the leaf (M5) |

When NT's behaviour is unclear to you, say so in the PR rather than inventing it, and pick the shape that keeps the recorded
design's invariants.

## Swap allowances (M5): do not build, do not make harder

M5 (reclaim and swap) will allocate while memory is short, pin frames under I/O, find a frame's owner, age pages by clearing
Accessed bits, and keep a swapped page's location in a non-present page-table entry. None of it is built in this epic (no spec
calls for it). What each child must not make harder:

- **T271:** the frame database's per-frame record is a type of its own, sized by a constant the boot carve-out reads, reached
  only through methods: a pin count or an owner word is then a change to the record and its methods. The leaf allocator never
  needs to know a frame's owner. The reserve (OD223) is the pool reclaim will draw from while it frees memory.
- **T311:** per-operation `FRAME` is what lets a future reclaim pass take frames from one family while faults run in others.
- **Everyone:** `kcore::pagetable`'s leaf entries are written with A and D set (Svade is required, `kcore::isa`); keep the rule
  "an invalid entry is never followed" in one place (`PageTableFormat::is_valid`, and the stale-entry walk's `RamOnly`), so a
  later non-zero invalid entry (a swap location) is a format change, not a hunt.

## Coordination points

- **The ledger audit is the oracle of the whole epic.** `debug_stat` 230 (`kernel/src/ledger.rs`, INVARIANTS J6) must answer 0
  throughout the suite after every child. T271 A changes L7 (headroom), T271 B changes L1's heap term, L4 and the reserve's
  account (OD223), T311 moves where the families' totals are published: each changes the audit and J6 in the same PR.
- **T265 stays open outside the epic** (intermittent frame and teardown hunts, OD160). Keep its diagnostics exact and printed:
  T271 A removes the pool's `IN_TRANSIT` bracket, T271 B the heap window, its walk oracle and its Kani proof (`kwindow`).
  Update them in the same PR. A frame or leak check that fails in this epic is TESTING rule 11's business: investigate it as
  your own defect first; record it in T265 only after five failed reproductions.
- **The home computer and the runtime keep `linked_list_allocator`** (`home/kernel/`, `rt/`, OD53): only `kernel/Cargo.toml`
  loses it. The workspace profile entry stays.
- **Checkpoint smokes.** After T271 A, T271 B and T311 merge, the manager starts the epic gate by hand (`gh workflow run ci.yml
  --ref epic/allocator-leaf`, TESTING rule 5) and waits for it before the next risky child; a red one goes to a fixer
  (`engineer.md`, fixer mode) at once.
- **Counts.** T271 A and T311 move the instruction counts (the slab refill path; the fault path's locks). Re-record
  `bench/counts.tsv` from CI's numbers in the PR that moves them, and say by how much (T267 owns the tolerance).
- **The tlb-scaling epic comes after this one** (`work/TLB0.md`, "Order between the epics"): T311 settles the shape of the
  memory sections the shootdown call sites sit in. Do not reshape the shootdown calls here beyond what T311 needs.
- **The owner's runs at the end** (never started by the builder): `os-allocfail` and the guest `kernel_allocation_failure_sweep`
  (overnight), `os-ktest-exhaust` and its control `os-ktest-exhaust-neg`, the negative controls, the Miri pieces of the moved
  `kcore` models. The manager lists them in the closing report as requests.

## Spec problems found while building

If a child meets spec text that the answers in `Q-ALFTLB` did not cover (KERNEL-V1-SPEC 4.1's "an array", 4.2's runs, the
2026-11-21 amendment's cached frame with reference count 1), stop that part, write a `kind: decision` item with the text, the
options and an NT-based recommendation, finish the parts it does not block, and say so in the report. Never edit
`docs/specs/`.
