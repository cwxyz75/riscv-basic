# The posix-memory epic: an addendum for its manager and engineers

Read this **in addition to** `docs/prompts/manager.md` or `docs/prompts/engineer.md`, after them. It applies to the
posix-memory epic (`epic/posix-memory`, umbrella `work/PXM0.md`) and to nothing else. Everything in `CLAUDE.md`,
`docs/reference/TESTING.md` and those prompts stands: feature PRs into the epic, no routine local tests, CI is the check, soak
and long runs only when the owner asks (OD142), `docs/specs/` off limits, no shortcuts or stand-ins. The umbrella's table names
each child's reviewer.

## Before anything starts

`Q-PXM` must be answered and the amendments it asks for written by the owner's leave; the epic branch is cut after that. Build
what the answers say: each item is written for the recommendation and says what changes under another answer.

## The rule: follow Windows NT where the design is silent (OD209)

The design is KERNEL-V1-SPEC 3.5, 4.3 to 4.5 and its amendments, OS-ARCHITECTURE 6.3 and 12, S4-SPEC 7 as Q-PXM amends it, FS-SPEC,
the OD rows (OD133, OD192, OD212, OD213, OD220, OD221, OD234) and `docs/reference/INVARIANTS.md`. Where they decide, build that.
Where they say nothing, do what NT does, say so in the PR and record an OD row. NT has no `fork`; for `fork`, POSIX is the
reference and the Open POSIX Test Suite the oracle.

| Question | NT | Here |
|---|---|---|
| Who pays for a shared file's pages | The section's commit is its creator's; the cache manager's pages belong to no client | OD212: the server; T16, T316 |
| A writable private view of a read-only file | `FILE_MAP_COPY` on a section opened for read; commit charged at map | Q-PXM Q2: PRIVATE \| WRITABLE |
| Writing mapped pages back | The mapped page writer flushes dirty pages of mapped files; `FlushViewOfFile` | T317: the pager queries and writes back; `msync` |
| Inherited handles | Keep their values in the child | Q-PXM Q5: `process_clone_handles` |
| Large pages | Explicit, non-pageable, need a privilege, fail on fragmentation | Q-PXM Q6: LARGE VMOs (T318) |
| Trimming a mapped file's pages | The cache manager may; the mapper refaults from the file | OD234 (V4 does not bind a pager) |

## What QEMU can and cannot show

QEMU shows the Svade fault (a store to a leaf with D clear; its `rva23s64` has Svade and no Svadu) and a 2 MiB walk. It cannot show
a missing shootdown after a writeback's write-protect (it drops translations at every `satp` write): the host models and the
shuttle race of T317 are the oracles there, mutation-checked, and the Fable review.

## Reclaim and swap (M5): do not build, do not make harder

- **T317** keeps the dirty state per page in the family, reachable without a mapping (T321 reads it to choose clean pages).
- **T316**: fsd's cache must survive the kernel dropping a clean page of its VMO at any time (a later read is just a request again).
- **Everyone:** a page index slot's encodings (`kcore::pagemap`: a frame, `NONE`, `HOLE`) stay the only ones; T323 adds a swap tag.
  LARGE VMOs (T318) are marked so reclaim can skip them by a flag test.

## Coordination points

- **The C library's pieces table** (OD220) is touched by S11-MMAP and S11-FORK; whichever goes second rebases on the first.
- **Fetched suites** (Open POSIX Test Suite, BusyBox MMU build) are pinned by sha256 in `make fetch-third-party`, like BusyBox
  today; their runs go into the existing suite shards. If a shard outgrows its budget, move the long part to tier 2 and say so.
- **Checkpoint smoke** after T317's kernel PR (`gh workflow run ci.yml --ref epic/posix-memory`).
- **Counts:** T317 moves the fault path's instruction counts (a store on a clean pager page now faults); re-record `bench/counts.tsv`
  from CI's numbers and say by how much.

## Spec problems found while building

Stop that part, write a `kind: decision` item with the text, the options and a recommendation, finish what it does not block, and
report it. Never edit `docs/specs/`.
