---
id: Q-ICACHE
kind: decision
title: "May a fault on boot-image text skip the all-hart fence.i, which KERNEL-V1-SPEC 2.2 asks for at every first executable mapping in an address space?"
area: kernel
horizon: near
refs: [DL8, OD512]
---

**The cost.** Every fault that maps an executable page runs `fence.i` and SBI `remote_fence_i` on every other online hart (`smp::icache_sync`, INVARIANTS
IC1): once for each faulted 16-page window, by reading the code 20 to 40 times in a dynamic program's start, growing with the hart count. It empties every hart's
instruction cache. QEMU does not show it; hardware does. The fix planned (F4 of the plan for the boot-image family's lock, 2027-01-02)
is to fence once, when the kernel has written and sealed the boot image, and not at the faults on it.

**Why it was not built (2027-01-02).** KERNEL-V1-SPEC 2.2, "Instruction cache": "when a frame is first mapped executable in an address space, the
kernel executes `fence.i` locally and SBI `remote_fence_i` on every other online hart before the mapping is used." F4 maps boot-image frames into a
new address space with no fence, which that sentence does not allow, though what it is for (no hart fetches stale bytes) would still hold.

**Options.**
1. Amend 2.2: the kernel makes every hart's fetches agree with a frame's contents before an executable mapping of it is used; for a frame written once
   and never again, one fence after the write does that for every later mapping. Then build F4 as below.
2. Leave the spec and the fence: the cost stays.
(A per-frame "synced" bit for all frames, Linux's `PG_dcache_clean`, needs the same amendment.)

**What an airtight F4 needs** (looked at in the code; "frozen" alone is not enough).
- Only the kernel's own boot-image VMOs (`ktable_readonly_vmo`), not every `Vmos::frozen` VMO: a program can write a VMO, seal it and map it executable,
  and no hart was fenced since the write.
- Mark the VMO only when every page is committed, after the seal and the fence: a page committed later is a new frame.
- Skip only for frames found in that VMO's own index (`window_lookup` of it or of a child that only shows it), the faulting page included: a page past
  what a child shows is another frame.
- Drop the mark, for good, when a page goes out to swap (`swap_out_page`, `swap_commit`: the boot image is an ordinary root VMO and `swappable`, and a
  swap-in is a new frame written by a device) and when the VMO gets a parent (a SNAPSHOT of it: the hidden node's pages can be swapped and come back).
- Aim the one fence at every **started** hart, not every online one: a hart that comes online runs `fence.i` and only then says it is online, so a hart
  doing that beside the fence could be missed (today's per-fault `smp::icache_sync` aims at online harts and has the same narrow window).
- A fault path that takes no family lock (DL10 F1) must carry the mark in whatever it reads instead.
