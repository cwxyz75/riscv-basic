---
id: ASF0
kind: slice
title: "The as-scale-2 epic (umbrella): the limits as-scale left: the walker's step budget, the kernel-stack window sized at boot, the 64-bit PI lock word"
area: kernel
horizon: near
complexity: M
change_risk: H
epic: as-scale-2
refs: [OD289, OD281, OD287, T335, T216, KW1, CNT1, F5, OD270, KERNEL-V1-SPEC, SCHED-SMP-SPEC, docs/prompts/sync-scale.md]
---

**Purpose.** A short follow-up to `as-scale` (T335, merged at `ae39d9b1`). That epic lifted the process backstop to RAM / 1 MiB but left three
limits that the program's rule calls defects ("a mechanism that is fine because there are only N is a defect", `docs/prompts/sync-scale.md`). The
owner decided the spec questions up front on 2026-12-04 (OD289; the SCHED-SMP-SPEC and KERNEL-V1-SPEC amendments of 2026-12-04, "the PI lock word is
64 bits; the kernel-stack window is sized at boot", user-approved). Read `docs/prompts/sync-scale.md` with `manager.md` or `engineer.md`.

## The children

They are independent; run them in this order (the ABI change last, so the earlier two land on a stable ABI).

| # | Item | What | Size (lines of diff) | Review | Blocked by |
|---|---|---|---|---|---|
| 1 | ASF1 | The walker's step budget: `MapperWalk::next` does bounded work per hold (KW1) | 300-600 | **Fable** | none |
| 2 | ASF2 | The kernel-stack window sized at boot: threads up to RAM / 64 KiB | 400-800 | **Fable** | none |
| 3 | ASF3 | The 64-bit PI lock word; thread ids refuse at 2^62 - 1 | 600-1000 | **Fable** | none |

Engineers run on Sonnet (`manager.md`); one review per PR and the re-review rule of `engineer.md`'s "Reviews". No smoke by hand: the epic's pull
request into `main` runs the epic gate. The manager closes the children and this item in the closing commit, removes ASF0 from FZ1's `blocked_by`,
and stops and reports to the owner.
