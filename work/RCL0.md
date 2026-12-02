---
id: RCL0
kind: slice
title: The reclaim epic (umbrella): a pressure signal, the kernel drops clean file pages, a user-space memory policy, then the kernel half of optional swap
area: kernel
horizon: long
complexity: H
change_risk: H
epic: reclaim
blocked_by: [PXM0]
refs: [KERNEL-V1-SPEC, SCHED-SMP-SPEC, OS-ARCHITECTURE, S6-SPEC, FS-SPEC, OD135, OD153, OD187, OD192, OD209, OD216, OD223, OD233, PXM0, TESTING, docs/prompts/reclaim.md]
---

**Purpose.** M5 of the memory roadmap: memory pressure, reclaim, then swap. **The owner decided on 2026-12-01** that swap is in
scope, optional: with no swap device the commit limit is RAM less the kernel's reserve (as today), with one it is that plus the
swap space (NT's page file); the amendment that says so (and lifts "there is no swap" and "the kernel reclaims no pages", the
amendment of 2026-11-29) is this epic's first step, T319, written only with the owner's approval. The remaining design choices are
`Q-RCL` (four).

**The rule** (OD209): follow NT where the design is silent. Addendum: `docs/prompts/reclaim.md`.

**The branch** is `epic/reclaim`, cut from `main` after the posix-memory epic has merged (T321 needs T317's dirty state) and after
T319's amendment is on `main` (T319 is documentation only and goes straight to `main`, OD144).

## Design questions for the owner

All in `Q-RCL`. In short:

| Q | Choice | Recommendation | Spec text | Blocks |
|---|---|---|---|---|
| 1 | Do clean file-cache pages count against the commit? | keep the charge at supply; the kernel drops clean pages under pressure, crediting the pager's job (NT's standby accounting later, measured) | 2026-11-29 amendment's pager bullet; 4.4 | T321 |
| 2 | User-mode swap pager or compression in the kernel | a user-mode swap pager: the only form that can raise a strict commit limit | 2026-11-29 commit sentence; 4.1, 4.3, 4.4; SCHED-SMP-SPEC 3.3, 3.10; OS-ARCH 6.1 | T323-T325 |
| 3 | Device and pinning: attach, remove, NONPAGED jobs, reserve, `swapd`'s death, confidentiality | a partition attached by `volmgr`; not removable; NONPAGED jobs; class-N reserve; death = PAGER exceptions; no encryption yet | new swap text; S6-SPEC; FS-SPEC 6; 3.5/3.6 | T323-T325 |
| 4 | Pressure object and OOM policy | a pressure object; `memd` trims pagers and ends only jobs marked `oom: kill` | 3.5/3.6; 4.7; OS-ARCH 14 | T320, T322 |

## The children, in order, and why

| # | Item | What | complexity / change_risk | Review | Why here |
|---|---|---|---|---|---|
| 0 | T319 | The amendment, drafted from Q-RCL's answers, written by the owner's leave (to `main`) | M / L | owner | Nothing is built against text the owner has not approved |
| 1 | T320 | The memory-pressure object (NORMAL, LOW, CRITICAL) | M / M | **Fable** | T321's idle reclaim and T322's policy read it |
| 2 | T321 | The kernel drops clean pages of pagers' VMOs, oldest first, Accessed-bit aging for mapped ones | H / H | **Fable**, own PR; **smoke by hand after** | The cheapest reclaim; the victim lists and aging the swap tail reuses |
| 3 | T322 | `memd`: pagers trim on LOW, marked jobs end on CRITICAL; `free` and `/proc` | M / M | default | The policy above the kernel; **the reclaim half ends here** |
| 4 | T323 | Swap groundwork: pin counts, swap slots in the page index, NONPAGED jobs | M / H | **Fable**, own PR | Small kernel changes the write-out needs |
| 5 | T324 | Swap in the kernel: write-out, read-back, the commit limit counts swap | H / H | **Fable**, own PR (or two); **smoke by hand after each** | The owner's commit rule with a device |
| 6 | T325 | `swapd` and the optional device, attached by `volmgr` | M / M | default | The device half; the system unchanged without one |

**Split point.** If the epic runs long, it splits after T322: the reclaim half (T319 to T322) lands as `epic/reclaim` with its own
smoke, and T323 to T325 become `epic/swap`, cut from `main` afterwards; the manager retags those three (`epic: swap`) in the
reclaim epic's closing commit and says so. Nothing in the reclaim half depends on the swap half.

## How each is checked (TESTING rule 8)

| Item | Host (logic) | Suite (behaviour) | QEMU only for the machine |
|---|---|---|---|
| T320 | the level function (monotone, hysteresis; mutation-checked) | levels rise and fall with commits; the resource gate | none |
| T321 | list-and-aging model (a dirty page never dropped; mutation-checked), shuttle drop-vs-fault-vs-store | a full machine drops cache before refusing; dirty mapped pages kept; aging refaults | the Svade fault from a cleared A |
| T322 | victim choice | only a marked hog ends; fsd trims on LOW; `free` and `/proc` | none |
| T323 | frame audit with pins, page-index tags, NONPAGED | the flag needs the resource | none |
| T324 | swap model (one of frame, slot, in transit; mutation-checked), shuttle, commit model with slots | commit beyond RAM survives on swap; `swapd`'s death; fork child on swap | device I/O and refault |
| T325 | slot allocator, signature | the swap tests on the existing disk boot's partition; no area changes nothing | none new |

No child adds a boot to smoke: the swap partition rides on the disk the existing disk boot attaches (the image builder adds it), and
a smaller-RAM run, if one is needed to reach pressure fast, uses the small-RAM boot OD153 already allowed as one targeted boot.

## What "done" means for the epic

1. `Q-RCL` answered; T319's amendment on `main` by the owner's leave; every child merged into the epic, its acceptance met, reviewed
   as its row says.
2. The checkpoint smokes after T321 and T324 green; the closing smoke green (kernel-only boots at one, two and four harts, the
   release boot, both suite shards at four harts, the counts).
3. With no swap partition the system behaves exactly as before (the commit limit, `debug_stat`); with one, a job can commit beyond
   RAM and read every page back.
4. `SYSCALLS.md`, `INVARIANTS.md` (pins, page states, the audit with slots, PG rows for `swapd`), `TEST-TOOLS.md` describe what was
   built.
5. The manager asks the owner (never starts) for the runs: a long pressure soak (fill, reclaim, swap, kill, repeat), the negative
   controls (a write-out that frees before the acknowledgement, a dropped dirty page), wide-SMP aging cost.

## Explicitly left out, and where it goes

- **NT's standby accounting** (clean file pages outside the commit): Q-RCL Q1 (b), a later decision after measurement.
- **Compression** as a tier in front of the swap device: Q-RCL Q2 (c)'s second half; later, an optimisation of T324's write-out.
- **Swap encryption**: Q-RCL Q3 point 6 (b), the hardening step.
- **Removing a swap area online**, **`mlock`**, **working-set quotas per process**: not built (NT-like refinements with no user yet).

## Created by this plan (2026-12-01)

Filed **Q-RCL**; made **T319** to **T325** and this umbrella.

## Answers and scope (2026-12-01, OD236)

`Q-RCL` is answered and the amendments are written (KERNEL-V1-SPEC, SCHED-SMP-SPEC, S6-SPEC, OS-ARCHITECTURE of 2026-12-01), so T319
is done. **The swap implementation is deferred** (the owner: when the work returns to I/O and the file system, with the swap area a
file on doofs whose extents are resolved at attach): **T325 leaves this epic**, and T324 is tested against a fake swap backend in the
suite. The epic's last child is T324. `FZ1` (the freeze) follows this epic (OD235 (1)).
