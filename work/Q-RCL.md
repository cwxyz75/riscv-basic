---
id: Q-RCL
kind: decision
title: Design questions of the reclaim epic (reclaim, then optional swap), to settle before it starts
area: kernel
horizon: long
refs: [RCL0, PXM0, Q-PXM, OD135, OD153, OD187, OD192, OD209, OD212, OD216, OD223, OD233, KERNEL-V1-SPEC, SCHED-SMP-SPEC, OS-ARCHITECTURE]
---

Written 2026-12-01 while planning M5 `reclaim` (umbrella `RCL0`). **Settled by the owner (2026-12-01), not asked here:** swap is
in scope; the system can use swap and never requires it (with no swap device the commit limit is RAM less the kernel's reserve,
as today; with one it is that plus the swap space, as NT's commit limit is RAM plus the page files); the kernel may reclaim pages.
The spec amendment that says so is a step of the epic (T319), drafted from the answers below and written only with the owner's
explicit approval. Below are only the design choices left. Nothing under `docs/specs/` was changed. Where the design is silent the
rule is OD209 (follow NT).

Facts checked (no code run): the amendment of 2026-11-29 says "there is no swap" and, in the pager bullet, "The kernel reclaims
no pages"; KERNEL-V1-SPEC 4.7 keeps "no kernel out-of-memory killer". RVA23S64 requires Svade and QEMU 11.1.3's `rva23s64` has no
Svadu (`dumpdtb`): Accessed and Dirty bits are kept by software (a leaf with A or D clear faults; the kernel writes every leaf
with both set today, `kcore/src/pagetable.rs`), so aging a page costs a downgrade (OD233's batch carries the kind) and, if the
page is used again, one extra fault. The frame record (`kcore::frame::Record`: `refs`, `io`, `run`) was shaped by T271 for a pin
count. A page of a pager's VMO is never mapped for a device (`kcore/src/aspace.rs`, WRONG_TYPE), so dropping clean pager pages
needs no pin; swapping anonymous pages does (a page under write-out). Memory is VMO-centric (OS-ARCHITECTURE 6.2, KERNEL-V1-SPEC
4.5: a fault asks the family for the page), so **a swapped page's location belongs in the VMO's page index, not in a non-present
page-table entry**: a page goes to swap only after every mapping of it is removed (the decommit path), and the fault asks the VMO
as it does for a pager's page. The brief's "reserved encoding for non-resident PTEs" is not needed.

## Q1. Do clean pages of a pager's VMO (the file cache) count against the commit? (blocks T321)

**Context.** Today a pager's VMO is charged page by page as `pager_supply` delivers (amendment of 2026-11-29), to the pager's
job and against the machine's commit. So the file cache (M4: T316) takes commit that RAM-hungry programs then cannot get, and
dropping a clean page credits it.

**Options.** (a) **Keep the charge at supply**; reclaim drops clean, unmapped-first pages of pagers' VMOs (a kernel-made
decommit of the page: the next touch asks the pager again), crediting the pager VMO's job, when a commit is refused (one reclaim
pass, one retry: OD153's rule for reservations) and in the idle loop down to a mark. (b) **NT's standby list**: a clean pager
page is not charged against the machine's commit at all (only, if anything, to the pager's job quota); clean pages are free
memory that a commit may promise away and a fault on committed memory repurposes; dirty pager pages stay charged until written.
(c) No kernel reclaim of pager pages: pagers trim their own caches on the pressure signal (Q4).

**Recommendation: (a)** for this epic. It keeps every ledger invariant as it is (J6, "every frame in use is charged to some
job", COW2) and changes one sentence; (b) is NT's exact model and the better end state for a large cache, but it rewrites the
commit invariant ("a fault on committed memory always finds its frame" would rest on clean pages being repurposable at fault time,
under the family locks) and should be its own decision after measurement; (c) leaves the kernel unable to recover from a slow or
stuck pager.

**Text it changes:** the amendment of 2026-11-29, its pager bullet: "The kernel reclaims no pages." becomes (a) "Under
pressure the kernel may drop a clean page of a pager's VMO, crediting its job; the next touch asks the pager again" (or (b)'s
text, which also changes the commit paragraph). KERNEL-V1-SPEC 4.4 gains the same sentence.

## Q2. Swap: a user-mode swap pager or compression in the kernel (blocks T323, T324, T325)

**Context.** Swap here must raise the **commit limit** (the owner's rule: RAM plus swap, as NT), because every page a program
uses is committed and a fault on committed memory must find its frame (amendment of 2026-11-29). Compressed pages have no
guaranteed size: an incompressible page saves nothing.

**Options.** (a) **A user-mode swap pager** (the microkernel shape): the kernel writes out anonymous pages through a channel to
`swapd`, which owns a swap area on a block device; each swap slot `swapd` registers raises the commit limit by one page; the kernel
keeps, per VMO page, the slot it went to. (b) **Compression in the kernel** (Zircon's answer): pages are compressed into a kernel
store; no device and no user server on the reclaim path; but it cannot raise a commit limit safely, so under this design it only
frees room for the file cache, and "RAM plus swap" would have no swap to add. (c) Both: (a) for commit, compression as a tier in
front of the device later (Windows 10 has both).

**Recommendation: (a).** It is the only option that gives the owner's commit rule a real number (NT's page file: the commit
limit counts its size exactly), and it is the microkernel's shape (NT's modified page writer writes through the storage stack;
here the stack is user mode). The cost is the pinning rules of Q3. Compression ((c)'s second half) can be added later as an
optimisation of the write-out path without changing the commit rule.

**Text it changes** (drafted in T319): the amendment of 2026-11-29, "The machine's commit limit is its RAM frames less the
kernel's own reserve; there is no swap" becomes "... less the kernel's own reserve, plus the slots of the swap areas attached";
KERNEL-V1-SPEC 4.4 (a kernel-held pager for anonymous memory, or a new section 4.8 "Swap"); 4.3 (an anonymous page may be out on
swap; its family knows the slot; COW2 unchanged); 4.1 (the frame record's pin count); SCHED-SMP-SPEC 3.3 (a leaf lock class for
the swap slot map, after `VMOSTORE` and before `JOBS`, if the slot map is not under the family lock: T324 says which) and 3.10
(write-out and aging shootdowns are downgrades and removals in the existing batch); OS-ARCHITECTURE 6.1 (layers: the swap
pager).

## Q3. The swap device and the swap path's own memory: attach, remove, pin, die (blocks T323, T324, T325)

**Context.** With (a) of Q2 the reclaim path runs through `swapd`, `blkd` (and the device's interrupt and DMA path). If any of
their pages could be swapped out, writing a page out could need a page in: the classic deadlock. NT never pages the code and data
on the page-file write path (non-paged pool, locked drivers).

**Options and recommendations, one per point:**

1. **Attach.** (a) A swap area is a whole block device or a partition with a swap signature, attached at runtime by `volmgr`
   from the mount table (`/etc/mounts` gains a `swap` kind, FS-SPEC 6), which starts `swapd` for it; `swapd` registers it with a
   new call on a **swap resource** (a child of the root resource, held only by `volmgr`'s line of trust). (b) A swap *file* on
   doofs (then `fsd` and its cache are on the write path too). **Recommend (a)** (NT allows page files on any volume, but its file
   system is in the kernel; here (b) puts a whole file server on the reclaim path).
2. **Remove.** (a) Not supported while running (NT cannot remove a page file online either); (b) removable when the commit
   would still fit without it, after paging everything back in. **Recommend (a)** for this epic.
3. **Pinned jobs.** A job flag **NONPAGED** (set by a holder of the swap resource) makes every page of the job's processes
   unswappable; `swapd`, `blkd` and `devmgr` run in such jobs (the manifest says so). Pinned memory is charged as today and
   simply never chosen. **Recommend** this; the alternative, pinning page by page (`mlock`), stays for a later `mlock`.
4. **Reserve.** The kernel's write-out path takes nothing it cannot take from the class-N reserve (OD223) and holds a fixed
   number of pages in flight (pinned by the new pin count); `swapd` pre-commits its buffers at start (RESERVE VMOs committed).
   **Recommend** this (no new reserve).
5. **Death of `swapd`.** (a) As a pager's death (KERNEL-V1-SPEC 4.4): a page that is out on swap fails, the faulting thread gets a
   PAGER exception (no handler: the process ends), and the commit limit falls by the area's slots (a commit that no longer fits is
   refused from then on; nothing already committed is taken away); `supervise` restarts `swapd`, which may re-attach only a fresh
   area. (b) Halt the machine. **Recommend (a)**: NT raises an in-page error to the process for a user page it cannot read back.
6. **Confidentiality.** Swapped pages of every process pass through `swapd` and sit on the device. (a) Accept it, as `blkd`
   already sees every disk block (NT does not encrypt the page file by default); (b) the kernel encrypts each page with a per-boot
   key before handing it out. **Recommend (a)** now, with (b) recorded as the hardening step.

**Text it changes:** the new swap section of T319 (all six points); S6-SPEC (the swap resource, next to the root resource's other
children); FS-SPEC 6 (the mount table's `swap` kind); KERNEL-V1-SPEC 3.5 (the swap calls) and 3.6 or `job_*` text for NONPAGED.

## Q4. The pressure signal and who acts on it (blocks T320, T322)

**Context.** KERNEL-V1-SPEC 4.7 keeps "no kernel out-of-memory killer" (NT has none either: a commit is refused). A program
can only see pressure by being refused. NT gives anyone a **memory resource notification** (low and high, from the available
pages); Fuchsia's memory monitor and Android's `lmkd` act on such levels from user space.

**Options.** (a) A kernel object made by `memory_pressure_create(resource)` (the root resource's line, like the swap resource)
with level signals NORMAL, LOW and CRITICAL, computed from the free commit (limit less committed) and free frames, with
hysteresis, and thresholds derived from RAM (KERNEL-V1-SPEC 2.5); a user service `memd` holds it with the root job: on LOW it
asks pagers to trim (a message on a channel they register) and logs; on CRITICAL it kills the largest job the manifest marks
`oom: kill`, never a job not so marked. (b) As (a) with no killing (signals and trimming only; the machine refuses commits, as
NT). (c) Per-job signals only (a job near its own limit), no machine-wide one.

**Recommendation: (a)**, with the kill limited to marked jobs (so the default system behaves as NT and today: refusals, no
deaths); the kernel stays without a killer.

**Text it changes:** KERNEL-V1-SPEC 3.5 or 3.6 (the call and the object's signals) and 4.7's third bullet (as amended
2026-11-29: "There is still no kernel out-of-memory killer" stays, gains "a pressure object tells user space the level");
OS-ARCHITECTURE 14 (the `memd` service).
