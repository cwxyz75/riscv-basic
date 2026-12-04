---
id: KSC5
kind: slice
title: "kernel-scans 5: hart sets sized at boot from the device tree, at most 4096 (OD279)"
area: sched
horizon: long
complexity: H
change_risk: H
epic: kernel-scans
blocked_by: [KSC4]
refs: [KSC0, OD279, KERNEL-V1-SPEC, SCHED-SMP-SPEC, TLB1, TLB2, HT1, HT2, ID1, GP1, docs/prompts/sync-scale.md]
---

**What.** Specs: KERNEL-V1-SPEC amendment of 2026-12-04 item 1, and SCHED-SMP-SPEC amendment of 2026-12-04 (d).
- One hart-set type, `kcore::harts::HartSet` (or the module that already holds hart masks; one type), sized once at boot from the
  device tree's hart count.
- It replaces every `u64` hart mask:
  - the scheduler's `online`, `idle`, `overloaded`, poke and transit sets (`kcore/src/sched_smp.rs` about lines 31 and 261,
    `sched2.rs`);
  - `kcore::ranon`;
  - shootdown targets (`kernel/src/smp.rs`, `kcore::unmapbatch`);
  - the IMSIC and AIA routing where it holds a mask;
  - the data page's online count stays a count.
- Every per-hart static array of 64 becomes a table allocated at boot from the count.
- A device tree with more than 4096 harts is refused at boot with a message; never truncated.
- Atomic sets (`ran_on`'s set-before-`satp`, the poke bits) keep their ordering contracts word by word: TLB1's fence argument
  holds per word. Write down why in INVARIANTS.
- `MAX_HARTS` (or the existing constant) becomes the 4096 backstop.

**Acceptance, written first.**
- Property tests of `HartSet` against a `BTreeSet<u32>` reference at 1, 64, 65, 128 and 4096 harts.
- `sched2_smp_model.rs` and `sched2_kernel_walk.rs` parameterised to run at 4, 65 and 128 harts (GP1, ID1, PK2, TR1 audits
  unchanged); `ran_on_concurrency` (loom) with a set spanning two words.
- Negative control: a set that drops bits above 63 fails the 65-hart walk.
- A host test of the boot sizing: a device tree with 4097 harts is refused.
- QEMU stays at 1, 2 and 4 harts (the epic gate); no boot above the host's cores (TESTING rule 6).
- INVARIANTS TLB1, TLB2, HT1, ID1 and the hart rows in place.

**Review.** **Fable** (scheduler, TLB), in this PR. **PR.** One PR into `epic/kernel-scans`.
