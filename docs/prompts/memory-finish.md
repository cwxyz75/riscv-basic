# The memory-finish epic: an addendum for its manager and engineers

Read this **in addition to** `docs/prompts/manager.md` or `docs/prompts/engineer.md`, after them. It applies to the
memory-finish epic (`epic/memory-finish`, umbrella `work/MEM0.md`) and to nothing else. Everything in `CLAUDE.md`,
`docs/reference/TESTING.md` and those prompts stands: feature PRs into the epic, no routine local tests, CI is the check, soak
and long runs only when the owner asks (OD142), `docs/specs/` off limits, no shortcuts or stand-ins. The reviewer rule of
`engineer.md` stands too (Fable for H complexity or change risk and for kernel or security code; the umbrella's table names
each child's).

## Before anything starts

The epic waits for the owner's answers to `work/Q-MEMFINISH.md` (nine questions; six need a spec amendment, which only the
owner may approve). The manager does not cut `epic/memory-finish` until `work.py decisions` no longer lists it. If an answer
differs from the recommendation, the child it blocks is built as the answer says; if an answer needs a child re-planned, the
manager says so to the owner instead of guessing.

## The rule: follow Windows NT where the design is silent (OD209)

The memory design is the specs (KERNEL-V1-SPEC section 4 and its amendments), the OD rows (OD133, OD135, OD152 to OD154,
OD187 to OD203, OD209 to OD212) and `docs/reference/INVARIANTS.md`. Where they decide, build what they say, even if NT does
otherwise. Where they say nothing, do what NT does, and say so in the PR and in an OD row (engineer's choice within OD209,
recorded for the owner). The NT behaviours this epic leans on:

| Question | NT | Here |
|---|---|---|
| When is memory charged | Commit is charged at `VirtualAlloc(MEM_COMMIT)` or section creation, never at a fault; no overcommit | OD187, OD192 (built) |
| What `MEM_DECOMMIT` gives back | The commit of reserved private memory; a committed section keeps its commit until it is deleted | OD211: a RESERVE VMO's decommit credits; an ordinary VMO keeps its charge |
| Who pays for shared memory | The section's creator, for its life | OD212 |
| Kernel pool | Non-paged pool consumes system commit; each process pays pool quota by allocation (rounded to the pool's block size) | T254 (slab classes), T255 (the heap's growth charged to the commit, Q-MEMFINISH Q3) |
| Separate quotas | `QUOTA_LIMITS` has a non-paged-pool limit apart from the page-file limit | Q-MEMFINISH Q8 |
| Kernel stacks | Freed (or kept on a small dead-stack list) when a thread goes; the TLB is flushed before the page is reused | OD210, T303 |
| No access | `PAGE_NOACCESS`: the range stays reserved, any touch faults | T306 (PROT_NONE) |
| Atomic replacement | `MEM_REPLACE_PLACEHOLDER` (`VirtualAlloc2`, `MapViewOfFile3`) | T306 (REPLACE, Q-MEMFINISH Q5) |
| Read-only views | A read-only view of a section charges no commit | Q-MEMFINISH Q9, T307 |
| Locks | A lock per section's control area, separate locks for system-wide structures | T305 (Q-MEMFINISH Q7) |
| A job's processes are gone | The job object reports "active process count zero" | T308 (a job signal) |

When NT's behaviour is unclear to you, say so in the PR rather than inventing it, and pick the shape that keeps the recorded
design's invariants.

## Coordination points

- **The ledger audit is the oracle of the whole epic.** `debug_stat` 230 (`kernel/src/ledger.rs`, INVARIANTS J6) must answer 0
  throughout the suite after every child. A child that adds a term (the kernel's charge for the heap, stacks in kernel bytes, a
  frame in transit between two families) changes the audit and J6 in the same PR.
- **T265 stays open outside the epic** (intermittent frame and teardown hunts, OD160). Keep its diagnostics exact and printed
  (the walk oracle and its Kani proofs, the extra terms of the frame check, `leak: dying`, `leak: settle`). T303 changes the
  stack window's shape: update the walk oracle and the proof in the same PR. A frame or leak check that fails in this epic is
  TESTING rule 11's business: investigate it as your own defect first; record it in T265 only after five failed reproductions.
- **Stages toward T271** (OD154, the next epic): T255 and T304 note in their PRs what they leave for the leaf frame allocator,
  and choose shapes that keep the frame allocator callable under any lock and allocation-free.
- **Checkpoint smokes.** After T304, T303 and T305's PR B merge, the manager starts the epic gate by hand (`gh workflow run
  ci.yml --ref epic/memory-finish`, TESTING rule 5) and waits for it before the next risky child; a red one goes to a fixer
  (`engineer.md`, fixer mode) at once, while the change is fresh.
- **Counts.** T304 moves the instruction counts down; T254 and T255 may move them a little. Re-record `bench/counts.tsv` from
  CI's numbers in the PR that moves them, and say by how much (T267 owns the tolerance).
- **The owner's runs at the end** (never started by the builder): `os-miri-2` (T308), the negative controls (T303's new one),
  `os-allocfail` (T306's sweep). The manager lists them in the closing report as requests.

## Spec problems found while building

If a child meets spec text that the answers in `Q-MEMFINISH` did not cover, stop that part, write a `kind: decision` item with
the text, the options and an NT-based recommendation, finish the parts it does not block, and say so in the report. Never edit
`docs/specs/`.
