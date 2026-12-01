---
id: PXM0
kind: slice
title: The posix-memory epic (umbrella): fork, file mappings private and shared over the servers' page caches, dirty tracking and writeback, large pages
area: kernel
horizon: long
complexity: H
change_risk: H
epic: posix-memory
blocked_by: [Q-PXM]
refs: [KERNEL-V1-SPEC, OS-ARCHITECTURE, S4-SPEC, FS-SPEC, USER-VIEW-SPEC, OD133, OD141, OD209, OD212, OD213, OD220, OD221, OD234, RCL0, TESTING, docs/prompts/posix-memory.md]
---

**Purpose.** M4 of the memory roadmap the owner agreed on 2026-11-30 (M1 memory-finish, M2 allocator-leaf, M3 tlb-scaling: all
merged): what ported software expects of memory. `fork` (BusyBox `ash`, `dash`, nginx's workers), `mmap` of files private and
shared (every loader, SQLite, nginx), with the file servers' caches as the files' VMOs (OS-ARCHITECTURE 6.3, 12), dirty tracking
and writeback so a writable shared mapping of a disk file reaches the disk, and large pages for user mappings. M5 (`RCL0`) builds
reclaim on this epic's dirty state.

**The rule** (OD209): where the memory design is silent, follow Windows NT. The addendum `docs/prompts/posix-memory.md` says how;
the manager and every engineer read it with `manager.md` and `engineer.md`.

**The branch** is `epic/posix-memory`, cut from `main` when the owner has answered `Q-PXM` and the amendments it asks for are
written by the owner's leave.

**Dynamic linking (DL1) is not in this epic.** Its memory needs (a private mapping of a file's text, a writable private mapping of
its data from a read-only descriptor) are S11-MMAP and T315 here; the rest (the loader, versioned symbols, ELF TLS, its own
USER-VIEW-SPEC amendment) is loader and C-library work. DL1 is now blocked by S11-MMAP too, and stays after the freeze (OD141).

## Spec questions for the owner

All in `Q-PXM` (six). In short:

| Q | Spec and text | Recommendation | Blocks |
|---|---|---|---|
| 1 | OD141 (fork shim and mmap wait for the freeze) | M4 and M5 before FZ1; FZ1 after M5 | everything |
| 2 | KERNEL-V1-SPEC 3.5 `vmo_create_child` flags; OD213 (9) | PRIVATE \| WRITABLE: a writable private child of a read-only source, charged whole (NT's copy-on-write view) | T315, S11-MMAP |
| 3 | S4-SPEC 7 op 15 `GetVmo` (absorbs Q-S4-GETVMO); FS-SPEC 13 | every regular file's own VMO; WRITE only for a writable connection | T16, T316, S11-MMAP |
| 4 | KERNEL-V1-SPEC 4.4 "not part of v1"; FS-SPEC 1, 14 | build the reserved dirty tracking and writeback (Svade-fault based) | T317 (and RCL0's T321) |
| 5 | KERNEL-V1-SPEC 3.5 (a new call) | `process_clone_handles`: a fork child's handles keep their values (NT's inheritance) | T315, S11-FORK |
| 6 | KERNEL-V1-SPEC 1 non-goals, 3.5, 4.3, 4.5 | explicit LARGE VMOs with 2 MiB leaves (NT's large pages), not THP | T318 |

## The children, in order, and why

| # | Item | What | complexity / change_risk | Review | Why here |
|---|---|---|---|---|---|
| 1 | T315 | Kernel: `process_clone_handles`, PRIVATE \| WRITABLE children, strangers' mappings of pagers' VMOs (OD234) | M / H | **Fable**, own PR | Every user-space child below needs one of its three parts |
| 2 | T16 | memfsd's files become VMOs; `GetVmo` for every file | M / M | default | The page cache of the file system every test uses; writable shared mappings need no writeback here |
| 3 | S11-MMAP | The C library's file `mmap`, `msync`; the pieces table learns kinds | M / M | default | The POSIX surface; Open POSIX Test Suite oracle |
| 4 | S11-FORK | The C library's `fork`; BusyBox `ash` (MMU build) | H / M | default | The epic's headline acceptance: software that needs `fork` runs |
| 5 | T316 | fsd's cache is a pager VMO per file; `GetVmo` for disk files; T95 absorbed | H / M | default | Disk files mapped read-only and private; the pager T317 and M5 build on |
| 6 | T317 | Kernel dirty tracking and writeback; fsd writes mapped pages back | H / H | **Fable** (kernel PR), own PR; **smoke by hand after** | Writable shared mappings of disk files; M5's reclaim must know clean from dirty |
| 7 | T318 | Explicit LARGE VMOs mapped with 2 MiB leaves | M / H | **Fable**, own PR | Independent; nothing in the corpus needs it, so last |

`blocked_by` holds the real dependencies (Q-PXM; T315 before S11-MMAP, S11-FORK and T316; T16 before S11-MMAP; T316 before
T317). The rest is the manager's to change for a reason: T16 and S11-MMAP may go as one PR if the engineer finds it simpler (both
user space, one reviewer); S11-FORK may go before S11-MMAP. Each kernel child (T315, T317's kernel PR, T318) goes alone, and T317's
gets a checkpoint smoke before T318 starts.

## How each is checked (TESTING rule 8)

| Item | Host (logic) | Suite (behaviour) | QEMU only for the machine |
|---|---|---|---|
| T315 | `ksys` proc tests (clone, refusals, allocation failures), `vmofamily_model.rs` (writable private children), V1/V4 cases | cloned handle values across processes; a stranger's private write of a read-only file | none new |
| T16 | `memfs` model over both stores; quota counting | the memfs suite; read/write/mapping coherence; unlinked mapped files | none |
| S11-MMAP | the pieces table | **Open POSIX Test Suite** `mmap`/`munmap`/`mprotect`/`msync` (host transcript oracle); SQLite `mmap_size` on memfs | none |
| S11-FORK | the shim's table logic | **Open POSIX Test Suite** `fork`, `pthread_atfork`; **BusyBox ash's own tests** (host oracle); COW across processes; leaks | none |
| T316 | doofs power-cut harness and `fsck.doofs` unchanged; an fsd cache model | read vs mapping coherence; the cap; fsd's death | none |
| T317 | dirty-state model (mutation-checked), a shuttle store-vs-writeback race, the batch | store, `msync`, read elsewhere and after an fsd restart; **SQLite WAL** on doofs | the Svade fault itself |
| T318 | page-table leaves and the batch | table charge of a 64 MiB LARGE mapping; refusals | the 2 MiB walk |

No child adds a boot to smoke (rule 2): the suite's existing disk boot carries the doofs tests. The upstream suites are fetched like
BusyBox (pinned by sha256, `make fetch-third-party`), and their runs go in the suite's existing shards; if a shard outgrows its
budget, the manager moves the long part to tier 2 and says so.

## What "done" means for the epic

1. `Q-PXM` answered and its amendments written by the owner's leave; every child merged into `epic/posix-memory`, its acceptance met
   as its item says, each reviewed as its row says.
2. The checkpoint smoke after T317's kernel PR was green, and the closing smoke is green: the kernel-only boots at one, two and four
   harts, the release boot, both suite shards at four harts, the instruction counts.
3. BusyBox `ash` (MMU build) runs as `sh` for programs in the suite's shell test (T139's spike can then be retired by its own item).
4. `docs/reference/SYSCALLS.md`, `INVARIANTS.md` (V1, V4, a PG row for dirty states, COW rows), `FILE-STATUS.md` and
   `REQUEST-IDS.md` (`GetVmo`, writeback) describe what was built.
5. The manager closes the children with `work.py done` in the epic's closing commit, then this umbrella, and asks the owner (never
   starts) for the runs: the negative controls (`fault-skip-cow-protect` and any new one, such as a writeback that forgets the
   write-protect), the soak targets the new suite tests join.

## Explicitly left out, and where it goes

- **DL1** (above). **SIG3** (asynchronous signals, SIGBUS and SIGSEGV delivery): stays after the freeze; a touch past a file's end
  ends the process until then.
- **Shared futexes** (T74's PR B): its trigger ("S11-MMAP landing shared `mmap` and a ported C program wanting process-shared
  objects") becomes reachable here; it waits for that program, as OD151 says.
- **Per-client cache shares** (T95's remainder): not built; OD212 makes the cache fsd's (NT's system cache likewise).
- **T208 items 2, 3, 6** (`process_map_info`'s seventh word, ANYWHERE's guard gap, W and X at two addresses): unchanged; DL1 or a
  JIT is their trigger.
- **T273** (superpage I/O mappings): the IOMMU's, unchanged.

## Created, merged, moved or struck by this plan (2026-12-01)

- Filed **Q-PXM** (six questions); **Q-S4-GETVMO** merged into its Q3 and closed.
- Made **T315**, **T316**, **T317**, **T318**. Re-planned and tagged **T16**, **S11-MMAP**, **S11-FORK** (their `blocked_by: [FZ1]`
  replaced by this epic's items, which Q-PXM blocks until Q1 is answered). **T95** merged into T316 and closed (OD212). **DL1**
  gains `blocked_by: S11-MMAP` and a note.
- Recorded **OD234** (strangers may map a pager's VMO and a read-only child; V1 and V4 do not bind them: within KERNEL-V1-SPEC 4.4,
  the amendment of 2026-11-29, OD212 and OD221).
