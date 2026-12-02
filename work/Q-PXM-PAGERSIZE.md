---
id: Q-PXM-PAGERSIZE
kind: decision
title: A pager's VMO cannot change size (vmo_set_size is ACCESS_DENIED), so fsd's file VMO is made at capacity; should pager_create_vmo take a RESIZABLE flag?
area: kernel
horizon: long
epic: posix-memory
refs: [T316, T317, OD234, OD246, KERNEL-V1-SPEC, S4-SPEC, FS-SPEC, SYSCALLS]
---

**Found by T316 (2026-12-02), building fsd's page cache.** S4-SPEC (amendment of 2026-12-01) and FS-SPEC say a file's VMO follows the file's size (the
server resizes it on `SetSize` and on a write that extends the file). A pager's VMO cannot: the kernel makes it without the resizable mark (T315), and
KERNEL-V1-SPEC's `vmo_set_size` row needs a RESIZABLE VMO, so a call on it is ACCESS_DENIED whatever its handle's rights (the handle carries RESIZE, which
SYSCALLS lists for it, but RESIZE gates the call and the mark gates the VMO). `pager_create_vmo(pager, key, bytes)` takes no flags.

**What T316 did so nothing waits on this (OD246).** fsd makes each file's VMO as large as a file can ever be (`max_file` rounded to pages, capped at the
user address space), commits nothing (a pager VMO charges pages as they arrive), and decides itself which pages exist: a request at or past the file's
length is failed (`pager_fail`, INVALID_ARGS), which a mapper sees as a PAGER fault, the nearest thing to SIGBUS. The size libc reads is the length in the
GetVmo reply, not the VMO's size. Consequences: (1) a mapping may be longer than the file and its tail pages fault instead of reading as zeros (POSIX:
SIGBUS for a page wholly past the end, zeros within the last page, which is what the cache does); (2) `vmo_get_size` of the handle is the capacity, not the
length; (3) a VMO that is a few MiB of address space for a one-byte file is charged nothing, but its page table index may be (per OD192's charge of index
leaves on arrival, not at creation).

**Options.**

1. Keep the interim (fixed-capacity VMO, length gated by fsd). Amend the sentence "follows the file's size" in S4-SPEC and FS-SPEC to say what it does.
2. `pager_create_vmo` takes a flags argument and RESIZABLE (Zircon's `ZX_VMO_RESIZABLE` on `zx_pager_create_vmo`): fsd marks its VMOs resizable and resizes
   on `SetSize`; a shrink under a stranger's mapping is the pager's call (V4's exemption for a pager's decommit extends to it) and pages past the end are
   dropped by the kernel. One syscall argument and one kernel row (KERNEL-V1-SPEC is frozen: an amendment).
3. Every pager VMO is resizable (no flag): simplest, but a pager that does not want its VMO to change size must refuse by never calling.

**Recommendation.** Option 2, in T317's kernel PR, because that PR already changes the pager's calls (dirty tracking) and the spec rows. Until then
option 1 stands and is correct; nothing built on it needs to change when the flag lands (fsd's `Pages` trait gains `resize` and the cache stops gating by
length).

**Spec text that needs an amendment either way (not made: specs are the owner's).** S4-SPEC and FS-SPEC: "the VMO follows the file's size" for a disk file;
KERNEL-V1-SPEC's pager rows (`pager_create_vmo` flags, `vmo_set_size` of a pager's VMO) if option 2 or 3.
