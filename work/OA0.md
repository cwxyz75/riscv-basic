---
id: OA0
kind: slice
title: The owner-answers epic (umbrella): the owner's answers of 2026-11-29 to Q-REVIEWLEFT, built
area: kernel
horizon: near
complexity: H
change_risk: H
epic: owner-answers
refs: [OD184, OD185, OD186, OD187, OD188, OD189, OD190, OD191, OD192, OD193, KERNEL-V1-SPEC, OS-ARCHITECTURE, TESTING]
---

**Purpose.** On 2026-11-29 the owner answered the six questions of Q-REVIEWLEFT (OD184 to OD193). OD184 (SYSCALLS) and OD190 (the
koid) needed no code. This epic builds the rest: refuse a zero priority maximum, a QUOTA status, an account per program on every
file server, commit accounting, and safe retries in every protocol. The specs are already amended (KERNEL-V1-SPEC 4.7 twice,
SCHED-SMP-SPEC 4.9, S9-SPEC, OS-ARCHITECTURE, S4, R and SD, all 2026-11-29, user-approved).

**The branch** is `epic/owner-answers`, cut from `main`; every child is a feature PR into it (TESTING.md, OD144). The manager
and engineers follow `docs/prompts/manager.md` and `docs/prompts/engineer.md` as they are (no addendum).

## The children, in order, and why

| # | Item | What | complexity / change_risk | Why here |
|---|---|---|---|---|
| 1 | T292 | `max_prio` 0 refused, PR1 loses its floor | L / L | Small and alone: warms the epic up |
| 2 | T295 | QUOTA vs NO_MEMORY | M / M | Every later refusal (T294, T297, T293's quota reply) uses the split |
| 3 | T293 | An account per program on memfsd and fsd | M / M | T294's per-account file-bytes quota and T296's id table are charged to accounts |
| 4 | T294 | Commit accounting 1: every frame charged to a job | H / H | Step 2 needs a payer for every frame |
| 5 | T297 | Commit accounting 2: charge at commit, never at touch | H / H | The heart of OD192; needs 2 and 4 |
| 6 | T296 | Timed-out requests: idempotent or a request id, every protocol | H / M | Independent of 4 and 5; needs 3's accounts; last because it is the widest |

T296 may run before T294 if the manager prefers (its only blocker is T293). Kernel slices (T295, T294, T297) get a Fable reviewer
(engineer prompt).

## Done when

1. Every child is merged into `epic/owner-answers`, its acceptance met as its item says.
2. The epic gate (smoke) is green on the epic: the kernel-only boots at one, two and four harts, the release boot, both suite
   shards at four harts; and the epic merges into `main` with a merge commit.
3. T297 changes what every program sees of memory, so the manager asks the owner for a point B run (the soak and overnight
   pieces, two hours each at most) after T297 merges into the epic and before the epic merges into `main`; a red piece is
   "fix next" on the epic.
