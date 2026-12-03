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

**The audit's result (AC6 and AC7 in one PR, owner-approved; OD261).** Every call of `abi::syscall::TABLE` has a work class in SYSCALLS.md's
function table, from its code path read by three independent readers and checked. The violators found, **all fixed in that PR**:
- `process_clone_handles` (a source table of up to 2^24 slots in one section): TOO_BIG beyond `CLONE_HANDLE_SLOTS` (65,536), before any effect
  (`ksys` test `process_clone_handles_refuses_a_source_table_over_its_slot_limit_before_any_effect`);
- `vmo_create_physical` (a page index built over any range of a device window): TOO_BIG beyond `MAX_PHYSICAL_PAGES` (16,384)
  (`a_physical_vmo_over_its_page_limit_is_too_big_before_any_effect`, suite `device_caps_need_the_resource`);
- `pager_supply`, `pager_fail`, `pager_query_dirty`, `pager_writeback_begin`, `pager_writeback_done` (any length of range in one section): TOO_BIG
  beyond `MAX_PAGER_RANGE_PAGES` (16,384) (`the_range_calls_refuse_a_range_over_their_limit_before_any_effect`, suite
  `pager_calls_check_their_arguments`); `fsd` asks in pieces;
- `port_bind` (the system-wide queued-data budget SYSCALLS named was not checked, so a port's list grew without bound for a job with no
  limit): checked (`port_bindings_stop_at_the_system_queued_data_backstop`);
- the wakes of `process_kill`, `process_resume`, `job_kill` and `exception_resume`'s KILL (quadratic, one section): a cursor search and a
  window per batch of 16 (`process_resume_takes_windows_in_slices`);
- `job_kill` (no preemption point between victims): one each (`job_kill_takes_windows_in_slices`);
- `object_get_info`'s PROCESS topic (quadratic in the threads): a binary search;
- the sliced paths whose switch points were not preemption points (`vmo_decommit`, `vmo_set_size`, `process_map` and its REPLACE,
  `process_unmap`, `process_protect`, a LARGE `vmo_create`, a teardown's VMOs, the reclaim and swap passes a system call makes): `irq::window()`;
- a read retried after another reader took its claim, the retries after a reclaim, the first sweep slices of a creating call, `debug_stat`
  230's retries: a window each; the kernel ends a teardown and `handle_close` close: a bounded release paid by the windowed loop.

Left whole on purpose, each bounded by a backstop and stated in SYSCALLS "Execution model of a syscall": `job_set_sched`'s clamp (PR1 at every
moment), `cleanup_dead` (KT9: the graveyard's twin), a SNAPSHOT's write-protect (bounded by the frames mapped). No violator is left.
