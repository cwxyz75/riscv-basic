# The tlb-scaling epic: an addendum for its manager and engineers

Read this **in addition to** `docs/prompts/manager.md` or `docs/prompts/engineer.md`, after them. It applies to the
tlb-scaling epic (`epic/tlb-scaling`, umbrella `work/TLB0.md`) and to nothing else. Everything in `CLAUDE.md`,
`docs/reference/TESTING.md` and those prompts stands: feature PRs into the epic, no routine local tests, CI is the check, soak
and long runs only when the owner asks (OD142), `docs/specs/` off limits, no shortcuts or stand-ins. The reviewer rule of
`engineer.md` stands too; the umbrella's table names each child's.

## Before anything starts

No spec question blocks this epic: SCHED-SMP-SPEC 3.10 and OD158 describe what it builds. It is recommended to run it after
the allocator-leaf epic (`work/TLB0.md`, "Order between the epics"); the manager says so to the owner if asked to start it
first, and then T311 (allocator-leaf) rebases onto T312's batch instead.

## The design is written; NT fills the gaps (OD209)

The design is SCHED-SMP-SPEC 3.10 (`ran_on`: a hart sets its bit before it loads `satp`; bits are sticky while the process
lives and cleared when a hart goes offline, KERNEL-V1-SPEC 5.3; an `UnmapBatch` of up to 64 pages, one
`sbi_remote_sfence_vma_asid` per contiguous range, a whole-ASID flush above that; the frames dropped only after the flush,
TLB2), KERNEL-V1-SPEC 5.4 (ASIDs with generations), OD158, T261's plan and `docs/reference/INVARIANTS.md` (TLB1, TLB2, SMP5,
HT1). Build what they say. Where they are silent, follow NT and say so in the PR: NT flushes a page range on the processors in
the address space's active set, falls back to a full flush of that space above a small number of pages, and flushes the
kernel's global mappings on every processor. Do not clear a hart's bit when it switches away: user entries stay cached under
the ASID since L18 (T261's plan, D4, rejected it; NT's active-set clearing assumes no tagged TLB).

## What QEMU cannot show

QEMU drops its translations at every `satp` write, so no boot can show a missing ranged flush, a too-narrow mask, or a stale
translation under a reused ASID (T314). The oracles of this epic are therefore the host models (`kcore/tests/asid_model.rs`,
`ksys/tests/shootdown_model.rs`, the shuttle model of the mask race), each mutation-checked by hand as its item lists, and the
Fable review. A green boot proves the paths run, not that they flush enough: say so in each PR.

## Swap allowances (M5): do not build, do not make harder

M5 ages pages by clearing Accessed bits, which needs a cheap flush of a few pages on the harts that ran the space. T312's batch
takes the kind of change (a removal or a downgrade), so a later aging pass is a downgrade like `process_protect`'s; nothing of
aging is built here. Keep the batch's interface in `kcore` free of the unmap path's specifics.

## Coordination points

- **The memory sections.** If allocator-leaf ran first, T311 has moved `JOBS` and `FRAME` to per-operation holds; T312's batch
  fills under the locks a path already holds and drops frames after the flush. Do not hold a new lock across the firmware call
  beyond what the path holds today (X5: RFENCE is synchronous and reaches a hart spinning with interrupts off).
- **The architecture boundary** (AR1, `scripts/check_docs.py` `check_arch`): T312 puts the ranged RFENCE behind an `arch`
  function; T260's bullet "SBI out of `smp.rs`" keeps the rest of the SBI bodies.
- **Atomics** (C5): `ran_on` is an atomic in `klock`'s address-space cell, the audited layer; the docs check's atomics count
  moves in T261 PR 3.
- **Hart offline** (T260, PM1): a hart that returns starts with a full flush (`thread.rs`, the online path); `ran_on`'s
  correctness for a hart offline while the mask is read rests on it. Keep it.
- **Checkpoint smokes.** After T261 PR 3 and T312 merge, the manager starts the epic gate by hand (`gh workflow run ci.yml
  --ref epic/tlb-scaling`) and waits for it before the next risky child.
- **Counts.** T261 PR 3 and T312 move the instruction counts of the unmap paths: re-record `bench/counts.tsv` from CI's
  numbers and say by how much (T267).
- **The owner's runs at the end** (never started by the builder): the end-of-range counter boot (a soak target, OD158 (2)), the
  negative controls (`fault-skip-shootdown`, `fault-asid-reuse-no-flush`, any new one), the wide-SMP scaling runs at 16 and 32
  harts (overnight) that measure what the epic buys.

## Spec problems found while building

If a child meets spec text that does not fit (for example, a firmware whose RFENCE extension refuses the ASID form, which the kernel has never
used before T312), stop that part, write a `kind: decision` item with the text, the options and a recommendation, finish the parts it
does not block, and say so in the report. Never edit `docs/specs/`.
