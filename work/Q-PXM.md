---
id: Q-PXM
kind: decision
title: Spec questions of the posix-memory epic (six), to settle before it starts
area: kernel
horizon: long
refs: [PXM0, OD126, OD141, OD133, OD209, OD212, OD213, OD221, KERNEL-V1-SPEC, S4-SPEC, FS-SPEC, OS-ARCHITECTURE, SCHED-SMP-SPEC]
---

Written 2026-12-01 while planning M4 `posix-memory` (umbrella `PXM0`) and M5 `reclaim` (`RCL0`, whose questions are
`Q-RCL`). Every question here changes spec text or an owner's OD row, so each is asked before work starts. Nothing under
`docs/specs/` was changed. Where the design is silent the rule is OD209 (follow Windows NT); here the specs speak, so the
owner decides. Absorbs `Q-S4-GETVMO` (2026-12-01): its paragraph of S4-SPEC is the one Q3 changes.

What was checked to write these (no code run): `libc/src/compat.rs` (`mmap` is anonymous only: a file mapping is
`ENOSYS`), `libc/src/spawn.rs` (`vfork` and `posix_spawn`, no `fork`), `init/src/bin/memfsd.rs` (`GETVMO` serves image files
only; file data is in the `memfs` tree on memfsd's heap, T16), `init/src/bin/fsd.rs` (`GETVMO` is `BAD_REQUEST`: "a disk file
has no VMO to give until the cache exists"), `ksys/src/proc.rs` `map_admit` (V1: a stranger's VMO must be committed over the
range, so a client cannot map a pager's VMO today), `kcore/src/isa.rs` (Svade required), QEMU 11.1.3's `rva23s64` device tree
(`dumpdtb`: Svade, Svnapot, Svpbmt, Svinval; **no Svadu, no Svvptc**), `kcore/src/pagetable.rs` (leaves are written with A and
D set; `map_block` is kernel-only), SYSCALLS.md (`pager_query_dirty` and `pager_writeback_done` answer NOT_SUPPORTED).

What the corpus needs (USER-VIEW-SPEC 3, T134, T139, S9-SPEC 5.10): BusyBox `ash` (MMU build) and `dash` need `fork`; nginx
(tier C) needs anonymous `MAP_SHARED` that survives `fork`; SQLite uses read-only shared mappings (`mmap_size`) and, in WAL
mode, a writable shared mapping of its `-shm` file; every dynamic loader (DL1) maps text `MAP_PRIVATE` read-only and `.data`
`MAP_PRIVATE` **writable from a read-only descriptor**; GNU tar and coreutils need nothing here (`posix_spawn`/`vfork`
suffice); the Rust `std` uses anonymous mappings, guard pages (`PROT_NONE`, built) and `posix_spawn`. Nobody in the corpus
asks for large pages.

## Q1. M4 and M5 run before the freeze (FZ1)? (blocks every child of PXM0 and RCL0)

**Context.** OD141 (plan 4) parks "the dynamic loader, the `fork` shim and the Rust `std` port" until the kernel is frozen, and
OD126 rejected ordering the `fork` shim in the v1 work; S11-MMAP, S11-FORK, DL1 and SIG3 are `blocked_by: [FZ1]`. The roadmap
of 2026-11-30 puts M4 and M5 next, and both change the kernel (Q2, Q4, Q6 here; the reclaim and swap of `Q-RCL`).
KERNEL-V1-SPEC 9: after the freeze "a kernel change needs a reason recorded as a decision, and may only add to the system
library".

**Options.** (a) M4 and M5 before FZ1: v1 grows to include them (the amendments below reopen the sections they touch, as the
2026-11-29 amendments did), the FZ1 blockers of S11-MMAP and S11-FORK are lifted (DL1 and SIG3 keep theirs); FZ1 follows M5.
(b) FZ1 first, then M4 and M5 as post-v1 changes, each with its decision row. (c) M4's user-space parts now, its kernel parts
after FZ1.

**Recommendation: (a).** The freeze's cost is three owner-started soak and tier-3 runs and a whole-kernel review: doing them
before two epics that change the memory system means doing them twice. (c) splits tickets whose kernel and library halves are
tested together.

**Text it changes:** no spec text (KERNEL-V1-SPEC 9 is unchanged; the freeze simply comes later). A new OD row amending OD141
for the `fork` shim and `mmap`.

## Q2. A writable PRIVATE child of a read-only source (blocks T315, S11-MMAP)

**Context.** OD213 (9) (Q-MEMFINISH Q9, the owner's tweak): a child made from a handle without WRITE is never writable and
is charged nothing for its size. A file's VMO reaches a client read-only (memfsd: `FILE_VMO_RIGHTS`, OD221; any `O_RDONLY`
descriptor), so `mmap(PROT_WRITE, MAP_PRIVATE)` of it is impossible, and that is how every loader maps `.data` and how POSIX
says a private mapping of a read-only file behaves. The rule was about charging, not authority: a PRIVATE child's writes
never reach its parent (COW1).

**Options.** (a) A child flag **WRITABLE**, with PRIVATE only: the child is writable from a source handle with READ, charged its
whole size to the child's job when it is made (as any writable child, OD192), its writes private; without the flag OD213 (9)
holds as now. (b) The C library reads the file into an anonymous mapping for a writable private mapping of a read-only
descriptor (no kernel change; a copy of every page at `mmap`, no sharing of clean pages, "later changes to the file are
visible in pages not written" is lost, which POSIX leaves unspecified). (c) Make every PRIVATE child writable.

**Recommendation: (a).** It is NT's: a section opened for read may be mapped copy-on-write (`FILE_MAP_COPY`), and the view's
commit is charged when it is mapped. (b) costs every loaded library a copy of its whole data; (c) undoes the owner's Q9
choice for the read-only case it was made for.

**Text it changes:** KERNEL-V1-SPEC 3.5, the `vmo_create_child` row: "`flags` is exactly one of SNAPSHOT or PRIVATE" becomes
"exactly one of SNAPSHOT or PRIVATE, and with PRIVATE optionally WRITABLE: a child writable whatever the source handle's WRITE,
charged whole to its job". A new OD row amending OD213 (9). `SYSCALLS.md` changes with the code.

## Q3. `GetVmo` for every file, and a writable handle for a writable connection (blocks T16, T316, S11-MMAP)

**Context.** S4-SPEC section 7, op 15: `GetVmo` is "for every boot-image file ... a read-only handle to the *whole* boot
image VMO, `a` = the file's offset ...; any other file is `BAD_REQUEST`". OS-ARCHITECTURE 6.3 and 12 already say the server's
cache *is* the file's VMO, handed out by this request, and that `MAP_SHARED` maps it directly. T307 A built one read-only VMO
per image file with `a` = 0 (OD221) and filed `Q-S4-GETVMO` for the stale sentence (absorbed here).

**Options.** (a) `GetVmo` answers for every regular file: a handle to **the file's own VMO** (the server's cache of it, OD212:
the server pays), `a` = 0, the payload its length; the handle has READ and MAP always, WRITE only when the connection has
WRITE (for `MAP_SHARED, PROT_WRITE`), never COMMIT, RESIZE or the right to make it smaller (the server resizes on
`SetSize`). A directory or a symlink stays `BAD_REQUEST`. (b) As (a) but read-only always; writable shared mappings are not
offered by the file protocol (Q4 moot). (c) Leave the protocol as written (image files only); no file mappings.

**Recommendation: (a)** (and Q-S4-GETVMO's (a) with it): it is what OS-ARCHITECTURE 6.3 and 12 describe, and NT's: a section
for a file is one object shared by every mapper and the cache manager, its access bounded by the file handle's.

**Text it changes:** S4-SPEC section 7, the `15 GetVmo` sentence (as quoted), and section 3's "16-byte aligned data" (now
page-aligned, zero-padded: OD221 (1)); FS-SPEC 13's shortcut "`GetVmo` on a disk file read-only or copied until Q4" (it ends).

## Q4. Dirty tracking and writeback: writable shared mappings of disk files (blocks T317; M5's T321 builds on it)

**Context.** KERNEL-V1-SPEC 4.4: "Dirty-page tracking and writeback are **not part of v1**. Their place is reserved (a request
kind and two call names)". FS-SPEC 1 lists "writable shared mappings of disk files (needs Q4)" as a non-goal. For memfs the VMO
*is* the file, so a writable shared mapping needs nothing (T16). For a doofs file, fsd (the pager) cannot see a store through
a mapping, so it can never write it back; and M5's cheapest reclaim (dropping clean pages of a pager's VMO) cannot tell clean
from dirty without the same state. RVA23S64 requires **Svade** (a store to a leaf with D clear faults; QEMU's `rva23s64` has no
Svadu), so tracking is: map a pager's page with D clear, the first store faults, the kernel marks the page dirty and sets D.

**Options.** (a) Build the reserved extension in M4: a page of a pager's VMO is clean when supplied; a store through a mapping
(the Svade fault) or a `vmo_write` makes it dirty; `pager_query_dirty` reports dirty ranges; a writeback is begun by a call
that write-protects the range and marks it clean-in-transit (with the downgrade shootdown of OD233), and
`pager_writeback_done` ends it (a page stored to meanwhile is dirty again); request kind 2 tells the pager a VMO has dirty pages
(Zircon's shape; NT's mapped page writer does the same work in the kernel). fsd writes mapped pages back on its commit interval,
`msync` and `fsync`. (b) No dirty tracking in M4: writable `MAP_SHARED` on memfs only, a doofs file refuses it (`ENODEV`), and
M5's reclaim drops only pager pages that no writable mapping or `vmo_write` has touched since supply (a conservative bit).
(c) (b) now, (a) in M5.

**Recommendation: (a).** One mechanism serves `MAP_SHARED` on every file system and M5's reclaim (a dirty page is not
discardable; the swap tail's modified-page writer is the same idea for anonymous pages); the reserved names exist for it; (b)
refuses a regular file, which POSIX does not allow (`ENODEV` is for unsupported file *types*).

**Text it changes:** KERNEL-V1-SPEC 4.4, the bullet "Dirty-page tracking and writeback are **not part of v1**. Their place is
reserved (a request kind and two call names) so adding them changes nothing that exists." (replaced by the description);
KERNEL-V1-SPEC 3.5's `pager_create ...` row (the two calls named); FS-SPEC 1's non-goal "writable shared mappings of disk files
(needs Q4)" and 14's risk "writeback of mapped files (Q4)"; OS-ARCHITECTURE 6.3 already says "later: a pager protocol with
dirty-page tracking and writeback (`msync`)" (no change).

## Q5. How a `fork` child gets its handles (blocks T315, S11-FORK)

**Context.** KERNEL-V1-SPEC 3.5 gives a `fork` shim `process_clone_region` and says no VMO handle is exposed; S11-FORK's note
plans to "duplicate the handle table by role". A handle is a slot plus a generation (3.2), so a child given duplicates gets
**other values**, while its memory (a copy of the parent's) holds the parent's: every handle `rt` and the C library keep (the
namespace table, the descriptor table, the cached `process_self`, the spawn channel, the `mmap` table's VMOs) would have to be
found and rewritten in the child. OS-ARCHITECTURE 6.3 lists "handle-table duplication with rights masking" as part of the room
left for `fork`. SCHED-SMP-SPEC 5.9 keeps `fork` of a multi-threaded process refused (no question: the shim refuses it).

**Options.** (a) By role, no kernel change: the shim sends the child duplicates over its bootstrap channel and the library
re-initialises every place that holds a handle (a registry of them in `rt` and `libc`). (b) A kernel call
`process_clone_handles(source, target)` (MANAGE on both, same job, the target's table empty): every handle of the source that
has DUPLICATE is copied into the **same slot** of the target with the same rights (and generation), the others leave the slot
empty; the shim then closes in the child the few that name the parent itself (its process and thread handles) and gives
connections that carry per-process state a fresh `Clone`.

**Recommendation: (b).** NT's handle inheritance keeps handle values (an inheritable handle has the same value in the child),
which is what makes its `CreateProcess` inheritance safe for libraries that cache handles; (a) is a hunt for every cached value,
and one missed is a child acting on its parent's object. It adds no authority: the parent could already duplicate and send each
handle with DUPLICATE, and the child is in its job.

**Text it changes:** KERNEL-V1-SPEC 3.5 (a row for the call next to `process_clone_region`; that row's "The primitive a `fork`
shim loops over" gains "with `process_clone_handles`"). `SYSCALLS.md` and the ABI version change with the code.

## Q6. Large pages for user mappings (blocks T318)

**Context.** KERNEL-V1-SPEC 1 lists "large pages for user mappings" among the non-goals of v1. Sv39 has 2 MiB and 1 GiB
leaves (`kcore::pagetable::map_block`, kernel use only today); RVA23S64 also has Svnapot (64 KiB groups of sixteen 4 KiB
entries; QEMU's `rva23s64` has it; the kernel's `REQUIRED_EXTENSIONS` does not list it). The roadmap said "THP-like".

**Options.** (a) **Explicit, NT's large pages**: a `vmo_create` flag LARGE: the VMO's size is a multiple of 2 MiB and it is
committed at once in physically contiguous 2 MiB blocks (refused NO_MEMORY when none are free, as NT's `MEM_LARGE_PAGES`
fails on fragmented memory); a mapping of it at a 2 MiB-aligned address and offset uses 2 MiB leaves; it is never reclaimed or
swapped (NT: large pages are non-pageable), a protect or unmap must cover whole 2 MiB blocks, children of it are refused
(NOT_SUPPORTED); a job may make them only within a new limit (NT needs `SeLockMemoryPrivilege`). (b) **Transparent (Linux
THP)**: the fault path maps a 2 MiB leaf where an aligned 2 MiB of an ordinary VMO can be backed by an order-9 block, and splits
it on a partial unmap, protect, copy-on-write or decommit; reclaim and swap must split or skip them. (c) Svnapot 64 KiB groups,
transparent. (d) Not in M4 (after M5, or never).

**Recommendation: (a)**, last in M4. It is NT's model (OD209), it touches no copy-on-write or reclaim path (non-pageable,
no children), and its benefit is checkable (no level-0 tables, so the job's charged table bytes fall). (b) adds a split path to
every range operation and to M5's reclaim and the swap tail. Since nothing in the corpus needs it, (d) is a fair choice too.

**Text it changes:** KERNEL-V1-SPEC 1, the non-goals sentence (drop "large pages for user mappings"); 3.5's `vmo_create` row
(`flags`: RESIZABLE, RESERVE, LARGE); 4.3 (children of a LARGE VMO refused); 4.5 (a fault in a LARGE mapping maps the whole
2 MiB leaf); the amendment of 2026-11-29 (a LARGE VMO is committed and charged whole at `vmo_create`, as an ordinary one).
For (c), also 2.1's extension list (Svnapot).

## Spec text out of step (no question; recorded here, not changed)

- FS-SPEC F5: "the block cache is charged to `fsd`'s own job with a cap until pager-backed VMOs (Q4) allow per-client
  charging". OD212 (owner, 2026-11-30) made the creator-pays rule the end state for a shared VMO; the cache stays fsd's (T95
  closed into T316 on that basis). An amendment saying so would be the owner's.
- S4-SPEC section 7 op 15 and section 3's layout sentence: Q3 (and the absorbed Q-S4-GETVMO).
