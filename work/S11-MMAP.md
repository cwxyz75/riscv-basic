---
id: S11-MMAP
kind: slice
horizon: long
blocked_by: [T315, T16]
area: libc
title: mmap of files, private and shared, in the C library and the file servers
complexity: M
change_risk: M
epic: posix-memory
refs: [PXM0, Q-PXM, OD212, OD220, OD234, KERNEL-V1-SPEC, USER-VIEW-SPEC]
---

S11 (compatibility): `mmap` private and shared; pager-backed VMOs. Who pays when a client dirties pages of a server's file mapped writable was deferred here by slice V (likely private copy-on-write pages to the mapper's job, shared pages to the VMO's owner).

## Note (2026-11-18, plan 4: the v1 kernel)

Q-OS4 is decided (OD133): the kernel half (pager-backed VMOs, blocking faults, PRIVATE children) is MM9 and MM8 in plan 4. This item is what remains in user space, after the freeze: `fsd` and `memfsd` as pagers of their file caches, the `GetVmo` reply as a pager-backed VMO, `mmap(MAP_PRIVATE)` as a PRIVATE child and `MAP_SHARED` as the VMO itself, and, when shared writable mappings matter, the reserved dirty-tracking extension. Who pays: private copies are charged to the mapper's job (COW2); shared pages to the server's.

## Plan (2026-12-01, the posix-memory epic, PXM0)

The FZ1 blocker is replaced by T315 and T16 (Q-PXM Q1 asks the owner to run M4 before the freeze; until answered, Q-PXM blocks
T315 and T16, so this item stays blocked). Who pays is settled: OD212 (a shared VMO is its creator's, the server's, whoever maps
it) and COW2 (a private copy is the mapper's). The servers' halves moved to their own items: memfsd to **T16**, fsd's cache to
**T316**, dirty tracking and writeback to **T317**. What is left here is the C library.

**What.** `mmap` of a file descriptor: `GetVmo` on the descriptor's connection (Q-PXM Q3), then `MAP_SHARED` maps the file's VMO
itself at the requested protection (writable only from a writable descriptor: `EACCES` otherwise; on a doofs file a writable
shared mapping needs T317 and answers `ENODEV` until it lands, which this item says in its PR), and `MAP_PRIVATE` maps a PRIVATE
child of it (`PRIVATE | WRITABLE` when `PROT_WRITE` is asked, T315 part 2, charged whole to the caller's job at the call: `ENOMEM`
when it cannot pay). Offsets are page aligned (`EINVAL`); a mapping may reach past the end of the file (a touch past the VMO's end
ends the process, which is SIGBUS's place until SIG3 delivers it). The mapping pieces table of T306 (OD220) records the kind
(anonymous or file, private or shared) and the VMO handle, so `munmap`, `mprotect`, `MAP_FIXED` over it and S11-FORK treat each
right (a file's VMO is never decommitted by a client: its piece just unmaps). `msync` (`MS_SYNC`, `MS_ASYNC`, `MS_INVALIDATE` as
no-op) goes to the server (T317; a no-op for memfs). Anonymous `MAP_SHARED` stays one RESERVE VMO but is recorded as shared, so a
`fork` child shares it (S11-FORK; nginx's shared zones).

**Acceptance, written first.** Independent oracle: the Open POSIX Test Suite's `mmap`, `munmap`, `mprotect` and `msync`
conformance tests (the ones that need no signals beyond SIG3's state; the list of those run and those skipped goes in the PR),
built for the host and for the OS, the transcripts compared (the method of `libc/tests/c/signals.c`, OD119). Suite: a C test
of private and shared mappings of a memfs file across two processes (shared stores seen through `read`; private stores never
seen); a writable private mapping of an `O_RDONLY` file; SQLite's own test with `PRAGMA mmap_size` on `/tmp` (memfs). Host:
the pieces table's new kinds in `libc`'s host tests.

**Invariants.** COW1, COW2, V1 as OD234, M2 (W^X per mapping).

**Review:** default reviewer.

(fixes when done: nothing left: T16 is now its own ticket)
