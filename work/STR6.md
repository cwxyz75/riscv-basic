---
id: STR6
kind: slice
title: "Kernel: a writer whose job is at its limit waits for its own dirty file pages to be written back, and fails at once when it has none"
area: kernel
horizon: long
complexity: H
change_risk: H
epic: streams
blocked_by: [STR5]
refs: [STR0, STR5, OD394, CONCURRENCY, SYSCALLS]
---

**Superseded (2026-12-21, OD451).** Merged in PRs #1373 and #1385. The owner has since decided that a kernel call never waits for room, and STR25 takes the wait out. Do no more work on it. PR #1388 is closed unmerged. The text below is what was
built.

## Today

No counter says how many dirty pages a job pays for, and nothing signals that one was written back. Without this ticket a writer faster than
the disk fails with QUOTA while its own pages are on their way out.

## The change

1. **A count per job:** `dirty_paid`, kept on the payer **and each ancestor** by the steps STR5 adds. **Not stocked per hart:** a stocked counter reads above 0 with nothing dirty, and both tests below depend on 0 being true. It moves with STR5's batches of up to 64 pages, not per page.
   **And where they are:** each job keeps an intrusive list of the file VMOs that hold dirty pages it pays for, one node per (VMO, payer), made with the payer array.
2. **When a charge for dirtying is refused** at job `J` (the refusing level, which `charge` already knows):
   - if `J`'s count is 0, the write fails with QUOTA (rule 4);
   - otherwise the thread queues on `J`'s waiter list, rechecks the count and the room, and asks for a writeback of **a VMO on the list** of `J` or of a job below it, not of the one it is writing: that one may have nothing dirty. The child to look in is found **by reading each job's children under that job's own lock, a lock at a time, on the waiter side only** (`Jobs::dirty_pick(level, skip)`; the "has dirty" list of children this ticket first named put the root's lock on every per-event credit and was removed after review). The request is a WRITEBACK request of the waiting thread's own (`kcore::pager::writeback_key(tid)`, one per waiter), which a full channel does not lose. Then it sleeps.
3. **The wake.** Each job has one atomic word "has waiters", so a step that credits a level with none touches no lock, the root's above all. The steps that lower the count (done, cut, decommit, destruction) wake waiters of the levels they credit, after the family
   lock is let go, **first come first served and at most as many as pages came back**. A woken writer charges again; if another took the room it queues at the front.
4. **The wait ends also** when the count reaches 0 by any path, the death of any pager that held the pages included (QUOTA, or success if there is room now), on a kill and on an interrupt.
   `pager_writeback_fail` with a permanent error (the disk is gone) ends the waits of that VMO's payers with the pager's status, so a dead disk never strands a writer.
5. **What the waiter must not hold:** it gives up the append hold and the stream's hold if it has written nothing; if it has written, it returns the
   short count instead of waiting. So one job at its limit never blocks other appenders.
6. The server's own job never enters this wait. The waiter list is intrusive nodes on the sleepers' stacks, under the job's own lock.

## Acceptance

- **Loom/shuttle** (`kcore/tests/dirty_wait.rs`): charge refused, page cleaned, waiter linked, in every order: no lost wake, and no more wakes than pages. Negative control: link after the check.
- **Host:** a limit on a parent with the dirty pages in a sibling still waits and succeeds; with none in the subtree it fails.
- **Suite:** `a_writer_of_file_b_waits_for_file_a_under_another_pager` (A dirty, B clean: the case that hangs if the wrong file is asked), `a_writer_at_its_limit_continues_when_its_pages_are_written`, `a_writer_at_its_limit_with_nothing_dirty_fails_at_once`,
  `a_writer_at_its_limit_does_not_hold_up_another_jobs_append`, `a_failed_disk_ends_the_wait`.
- **Mutation check:** wake everyone: the wake-count assertion fails. Census boot. **Fable review.**


## What was built (PR #1373, follow-up PR; deviations from the text above, recorded after the reviews)

- **New syscall 19 `pager_fail_writeback`** (ABI 27.8) instead of extending `pager_writeback_fail`, which has no status register (reading one would be a major bump). It cannot carry PEER_CLOSED or BAD_HANDLE (INVALID_ARGS): those are how a writer reads a pager's death and a VMO's end.
- **The refusing level** is carried by a per-hart noted refusal (`Jobs::take_refusal`), set by the ledger's charge and read by the stream write.
- **Only stream writes** to `WRITER_PAYS` files from a job other than the VMO's wait. Mapped stores, faults, kernel-bytes refusals and NoCommit stay plain QUOTA/NO_MEMORY.
- **The count** includes clean pages a writer still holds after a refused repay.
- **A VMO that cannot give pages** (nothing dirty or in transit, its pager gone, destroyed) ends only that VMO's wait: the writer asks the next one (up to eight are set aside) and fails QUOTA when none is left. It is not one QUOTA for the wait.
- **One request per waiting thread**, not one per VMO; `pager_writeback_done` (when it cleaned pages) and `pager_writeback_fail` (when pages are dirty again) end those requests with OK so each waiter looks again and asks again; `pager_fail_writeback` ends them with the status.
- **Wakes are deferred** to the memory worker (a static OWED flag checked at `Session::end`).
- **A count that reaches 0 wakes every waiter at that level**, including levels where a transfer gave no room; a transfer between two jobs credits pages only below their common ancestor (`dirty_sub_to`).
- **A wake that came is the wake**, unless the wait was stopped (kill or interrupt): then the stop's call takes the interrupt and passes the wake on.
- **With no VMO to pick** and a wake not yet come, the writer sleeps on its node alone (the credit is certain); it does not poll.
- **Tests:** loom/shuttle `kcore/tests/dirty_wait.rs` (six scenarios, two of them with the wake deferred to another thread; negative controls `fault-dirty-link-after-look`, `fault-dirty-wake-all`, `fault-dirty-defer-drop`); host `kcore/tests/pager_payer.rs`, `kcore/tests/dirty_decisions.rs`, `ksys/tests/writeback_wait_calls.rs`; suite: the five named above and `a_waiting_writer_ends_with_a_kill_or_the_pagers_death`, `a_write_back_that_gives_no_room_ends_the_wait_with_quota`, `an_interrupt_ends_a_writers_wait_for_write_back`, `the_destruction_of_the_file_a_writer_waits_for_ends_the_wait`, `a_write_that_has_written_returns_the_short_count_and_does_not_wait`.
- **Not modelled under loom:** the stack of levels owed a wake (`dirty_wake_push`/`dirty_wake_pop`, a Treiber stack with a count against ABA); it is covered by the census boot and the reviews.

**STR25 took all of it out** (its pull request, ABI 30.0): the wait, the lists, the wakes, `pager_fail_writeback` (syscall 19, the number never reused), the loom model and its negative controls, `ksys/tests/writeback_wait_calls.rs`, the per-VMO entries (nothing but the pick read them). What stays of STR6 is the count (`dirty_add`, `dirty_sub`, `dirty_paid`, on the payer and each ancestor) and the refusal note; a write at a limit answers QUOTA with `a2` (see STR25).

