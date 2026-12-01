---
id: TLB0
kind: slice
title: The tlb-scaling epic (umbrella): shootdowns only to the harts that ran the space, then by ASID and range; counters that refuse at their end; the system library's data page live
area: kernel
horizon: long
complexity: H
change_risk: H
epic: tlb-scaling
refs: [KERNEL-V1-SPEC, SCHED-SMP-SPEC, OD158, OD209, OD218, OD219, OD220, L18, T205, ALF0, TESTING, docs/prompts/tlb-scaling.md]
---

**Purpose.** M3 of the memory roadmap the owner agreed on 2026-11-30 (M1 memory-finish, done; M2 allocator-leaf, `ALF0`; **M3
tlb-scaling, this epic**; M4 posix-memory; M5 reclaim and swap). Every TLB shootdown today asks every other online hart for a
whole-TLB flush (`smp::shootdown`, SBI RFENCE over every ASID). SCHED-SMP-SPEC 3.10 has each address space keep a `ran_on`
hart mask and flush only those harts, by ASID and by range in batches of 64 pages; OD158 decided to build it in two stages
(by hart, then by ASID and range). M5 needs it: aging pages clears Accessed bits, which is only affordable with cheap,
targeted flushes. The epic also carries the rest of T261's bundle that OD158 answered (the counters that must refuse at their
end, CNT1; the system library's data page made live; a process id that is its object's koid) and the old call shapes OD158
(3) removes.

**The rule** (OD209): where the memory design is silent, follow Windows NT. The addendum `docs/prompts/tlb-scaling.md` says
how; the manager and every engineer read it with `manager.md` and `engineer.md`.

**No spec question.** The epic builds what SCHED-SMP-SPEC 3.10, KERNEL-V1-SPEC 3.1, 3.3, 5.3 and 5.4 and OD158 already say
(checked while writing `Q-ALFTLB`, which holds only allocator-leaf's two). The branch `epic/tlb-scaling` can be cut whenever
the manager starts it; see "Order between the epics".

## The children, in order, and why

| # | Item | What | complexity / change_risk | Review | Why here |
|---|---|---|---|---|---|
| 1 | T261 PR 1 | Counters (`ff=vmogen` for every family and the tag table, koid headroom, FP tokens never repeat, the legacy tid, the end-of-range boot as a soak target), the data page's block sizes from the tree and a live `harts_online`, the ASID width probed on every hart | M / M | default | OD158 (1), (2), (4); CNT1; small, independent edits, one bundle |
| 2 | T261 PR 2 | The process id is the process object's koid; a loader-started process gets a real process object | M / H | **Fable**, own PR | OD158 (5); changes what names a process everywhere (V4, `AsLocks` order, `cur_pid`) |
| 3 | T261 PR 3 | `ran_on` (stage 1): a hart mask per address space, set before every `satp` write; a shootdown goes to `ran_on` and online, not every hart | H / H | **Fable**, own PR; **smoke by hand after** | OD158 (1); TLB2; a too-narrow mask is silent on QEMU |
| 4 | T312 | Stage 2: the 64-page batch, one ranged RFENCE per contiguous range by ASID, every ASID the space ran under, the firmware call behind the architecture boundary | H / H | **Fable**, own PR; **smoke by hand after** | OD158 (1) and (6); T205 items 1 and 3; needs only T261 PR 3 |
| 5 | T313 | No kernel `clock_get`; `port_wait` a library wrapper | M / M | default | OD158 (3); T236's last part; rides with the library work |

T261 is one item with three PRs (it closes after them, OD158 (6)); `blocked_by` on T312 names T261, but T312 needs only PR 3
merged into the epic, and the manager may order PR 3 first. T313 is independent. Rules: PR 3 and T312 each go alone and get
their checkpoint smoke before the next risky child; PR 2 after PR 1 (PR 1's koid headroom gives the refusal PR 2 relies on).

## How each is checked (TESTING rule 8)

| Item | Host (logic) | Suite (syscall behaviour) | QEMU only for the machine |
|---|---|---|---|
| T261 PR 1 | `counters_cnt1.rs`, `fp_model.rs` from `u64::MAX - 3`, `fdt_golden.rs` block sizes and the refusals | `harts_go_offline_and_come_back` reads `harts_online` from the page; the block sizes against a `cbo.zero` probe | the end-of-range boot: a **soak** target (OD158 (2)), one hand boot as the experiment |
| T261 PR 2 | `ksys/tests/create_calls.rs`: pid equals the handle's koid, refusal at the koid end | a child's koid matches what the kernel reports | none new |
| T261 PR 3 | `asid_model.rs` with masked flushes; shuttle of set-bit/install against clear-PTE/read-mask | harts fenced per unmap (a `debug_stat`) for a one-hart and a two-hart process | the existing sibling tests; their controls are soak |
| T312 | `asid_model.rs` with ranged and per-ASID flushes and old ASIDs; batch property test; `shootdown_model.rs` ranged | ranged and whole-ASID flush counts per unmap size | the existing sibling tests |
| T313 | `ksys` moves to `port_wait_many` | the library clock makes no kernel entry; `port_wait` unchanged; `abi-conformance` | none |

No child adds a boot to smoke; T261's end-of-range boot is a soak target (owner-run).

## Order between the epics

Either order works: nothing in this epic needs the leaf allocator, and nothing in allocator-leaf needs `ran_on`. **Recommended:
allocator-leaf first.** T311 rewrites the memory sections that most shootdown call sites sit in (when `FRAME` and `JOBS` are
taken, when frames go back to the allocator after a flush), and T312's batch must hand the frames to free after the flush:
written once against the final shape of those sections, not rebased onto them. If tlb-scaling goes first, T311 rebases onto
the batch instead; T261 PRs 1, 2 and T313 are unaffected either way. The two epics are not run at the same time (they touch the
same unmap paths in `ksys/src/proc.rs` and `kernel/src/user/`).

## What "done" means for the epic

1. Every child merged into `epic/tlb-scaling`, its acceptance met, each reviewed as its row says; the checkpoint smokes after
   T261 PR 3 and T312 green; the closing smoke green (kernel-only boots at one, two and four harts, release, both suite
   shards at four harts, the instruction counts).
2. `docs/reference/INVARIANTS.md` (SMP5 retired into TLB2's wording, TLB1, TLB2, HT1, CNT1, ABI1, K6) and `SYSCALLS.md` (the
   data page, the removed shapes) describe what was built.
3. The manager closes T261 (after its three PRs), T312, T313 and this umbrella in the closing commit, and asks the owner (never
   starts) for: the end-of-range counter boot (soak), the negative controls (`fault-skip-shootdown`, `fault-asid-reuse-no-flush`
   and any new one), the wide-SMP scaling runs at 16 and 32 harts (overnight) that measure what this epic buys (T267).

## Explicitly left out, and where it goes

- **T314** (the ASID-reuse control cannot fail on QEMU): someday, needs hardware.
- **T190 item 4** (the PI futex word and 64-bit tids): T258.
- **T260** (hart power management; its AR1 bullet "SBI out of `smp.rs`"): T312 moves only the RFENCE call it rewrites behind
  `arch`; the rest stays T260's.
- **Aging pages** (clearing Accessed bits for reclaim): M5. T312's batch takes a downgrade kind so aging can use it later;
  nothing of aging is built.

## Closed, merged, moved or struck by this plan (2026-11-30)

- **T261** tagged, corrected against the code (19 call sites; per-family generations for `ff=vmogen`), its PR 4 split out.
- New **T312** (stage 2, with T205 item 3), **T313** (the old call shapes), **T314** (T205 item 2, someday).
- **T190 item 4** moved to **T258**.
