---
id: Q-PXM-RESIZE
kind: decision
title: The file VMO handle GetVmo gives a writer can resize and decommit it (S4-SPEC "never COMMIT, RESIZE" has no right to stand on)
area: kernel
horizon: long
epic: posix-memory
refs: [T16, OD235, OD238, S4-SPEC, KERNEL-V1-SPEC]
---

**Found by T16 (2026-12-01), building `GetVmo` for every file.** S4-SPEC section 7 (amendment of 2026-12-01, Q-PXM Q3) says the handle has "READ and MAP
always, WRITE only when the connection has WRITE, and never COMMIT, RESIZE or the right to make it smaller (the server resizes on `SetSize`)". There is no
RESIZE right: `vmo_set_size` and `vmo_decommit` of a RESIZABLE VMO need WRITE only (SYSCALLS), and a writable shared mapping needs WRITE. So a client with a
writable connection can shrink, grow or decommit its file's VMO behind memfsd's back. COMMIT is enforced (memfsd narrows it away).

What T16 did so nothing breaks (OD238 (3)): memfsd caches no size, and a write puts back the pages and the size the file needs; what the client took reads as
zeros. The client harms only the file it may write (it could write zeros), and V4 stops it taking pages another job has mapped. A client that shrinks the VMO of
a file while no other job maps it makes reads of the lost part fail until the next write or truncate (`QUOTA` is the status memfsd answers for a store that
failed).

**Second case, found by T16's review: a child.** `vmo_create_child` needs only READ on its source, a PRIVATE child may be made across jobs, and the kernel
refuses `vmo_set_size` (growth too) of a VMO that has children (BAD_STATE). So a client with a **read-only** connection can `GetVmo`, make a child and keep
it, and from then on no `SetSize` that changes the page count and no write that extends the file into a new page can succeed (the writers get `EBUSY`). S11-MMAP's
`MAP_PRIVATE` makes exactly such a child. The owner may want the kernel to let a VMO with children grow (a child's window does not change), a right that gates
`vmo_create_child`, or a file VMO made at its largest size and cut by `vmo_decommit`.

**Options.**

1. Leave it: the spec's sentence means what the rights allow (a writer may resize its own file's VMO), and memfsd's repair is the end state. Change the sentence
   (the owner's amendment).
2. A new right, RESIZE (bit 18; `ALL` grows), needed by `vmo_set_size` and `vmo_decommit`; `vmo_create`'s handle has it, the handle memfsd gives out does not. A
   kernel change (ABI version, SYSCALLS, `kcore` rights tests, a Fable review). A file server's pager VMO (T316) would want it too.
3. Hand a writer a handle to a pager-like VMO the server controls: no, that is T316's disk design and not the VMO that is the file.

**Recommendation:** 2, with T316 (its VMOs are the same shape). Until answered, memfsd's repair keeps the server correct.
