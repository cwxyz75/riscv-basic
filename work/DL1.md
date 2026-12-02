---
id: DL1
kind: slice
title: A dynamic loader and a dynamically linked C library (follow-on, after the freeze)
area: libc
horizon: long
blocked_by: [FZ1, S11-MMAP]
refs: [KERNEL-V1-SPEC, OD128, USER-VIEW-SPEC, PXM0]
---

Not ordered in plan 4. What OD128 leaves for user space: a loader (`ld.so`: `PT_INTERP`, `DT_NEEDED`, symbol resolution, relocation, `dlopen`, ELF TLS), the C library and `rt` as shared objects with versioned symbols, private file mappings of their text through PRIVATE children of pager-backed VMOs (MM8, MM9, S11-MMAP), and the rule that the server protocols are private behind them. Needs its own spec amendment (USER-VIEW-SPEC) and acceptance check before it starts: a dynamically linked program that keeps running across a change of a server protocol it does not know about.

## Note (2026-12-01, planning posix-memory, PXM0)

**Not part of the posix-memory epic.** Its only memory needs are a private mapping of a file's text and a writable private
mapping of its data from a read-only descriptor, which S11-MMAP and T315 (Q-PXM Q2) build; everything else here is the loader,
the symbol versioning, ELF TLS and the USER-VIEW-SPEC amendment it still needs, none of it memory. It stays a loader and
C-library item, now also blocked by S11-MMAP; OD141 keeps it after the freeze unless the owner moves it.
