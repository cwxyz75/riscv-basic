---
id: AC7
kind: slice
title: Fix the calls AC6's audit finds without a bound on their work between preemption points
area: kernel
horizon: near
complexity: M
change_risk: M
epic: abi-coherence
blocked_by: [AC6]
refs: [AC0, AC6, X7, SW1, T206, docs/prompts/abi-coherence.md]
---

**What.** The calls whose work between two preemption points grows with an argument, a subtree or a table and is neither
capped nor sliced (INVARIANTS KW1, written by AC6). AC6 replaces the list below with the audit's exact list, in its PR.

**Suspects named while planning (not verified; AC6 decides):**
- `job_set_sched`'s clamp of every live thread in a subtree (SYSCALLS: "lowers the base priority of every live thread in the job
  and below it ... at once");
- `job_kill` over a whole subtree;
- `process_clone_handles` over a large table;
- `pager_query_dirty`, `pager_writeback_begin` and `pager_writeback_done` over long ranges;
- the `debug_stat` selectors that walk every page index (for example 296, the pages on swap by a count of every index) or
  every process;
- `object_get_info`'s JOB topic, if it sums a subtree.

**Why.** KW1 holds for every call, in this epic (no stand-ins).

**Proper fix.** For each listed call: cap the argument with a documented limit that keeps the work under the constant, or slice
it with `irq::window()` between slices (no lock held across a window, X7). Where a concurrent call can invalidate a slice, restart a
bounded number of times or return RETRY with nothing changed. Update its work class in SYSCALLS. If AC6 finds no violator beyond
what it fixed itself, it says so in `work/AC7.md` and the manager closes this item in the epic's closing commit with AC6's audit
as the evidence.

**Acceptance, written first.** For each fixed call: a suite test of AC6's pattern (the window count of a large call),
mutation-checked by removing the window. For a capped call: a `ksys` test that the cap's error comes before any effect. The audit
table shows no violator.

**Spec amendments.** None expected. SYSCALLS.md "Design principles": P8's status line becomes "holds" in this PR. A fix that
would change errors a spec states is handled by the addendum's rule for spec problems.

**Risk.** Slicing a path that holds state across what is now a window: no reference to shared state may be kept across one
(X7). Invariants: KW1, X7, SW1, J1 and J2 (a sliced kill or clamp credits exactly once), PR1.
