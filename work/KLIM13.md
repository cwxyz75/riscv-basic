---
id: KLIM13
kind: decision
title: "KLIM1's `consuming` flag (a try-only busy bit that keeps the inline unlink and the collector from running together) is a lock by CONCURRENCY rule 5: name it, or replace it"
area: kernel
horizon: long
epic: kernel-limits
blocked_by: []
refs: [KLIM0, KLIM1, CONCURRENCY]
---

**The question for the owner.** KLIM1's follow-up (PR #1123, merged into `epic/kernel-limits`) added `Jobs::consuming`, a flag taken by a
try-only compare-and-swap so that `unlink_inline` (a creator's bounded inline unlink after a refusal, 16 slots) and the collector's
`unlink_pending` never consume the unlink stack together (the `held` list has one consumer). A loser skips and does not wait. The
engineer reported it as a policy point: CONCURRENCY rule 5 says "a hand-rolled spin flag or busy bit is a lock", and "Add no lock the
design does not name."

**Options.**
1. Name it: a lock class with its place in the lock order, what it protects (the unlink stack's consumer side and the `held` list) and
   the paths that take it, entered in CONCURRENCY.md's tables and `LOCK-ALLOW.md`, taken by try-lock only.
2. Remove it: give each consumer its own list (the creator pops from the stack into its own bounded local batch and no `held` is shared),
   or make the creator's inline step the only consumer and the collector a producer-side kick only.
3. Remove the inline unlink: restore KLIM1's single consumer and make the transient QUOTA go another way (the creator is charged the dead
   child's use at once, so the parent's credit does not lag).

The manager's lean is 3 or 2, so that no new lock is made, but the owner decides. Whichever is chosen is a ticket in `kernel-limits`.
