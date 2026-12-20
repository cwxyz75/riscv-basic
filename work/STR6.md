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

## Today

No counter says how many dirty pages a job pays for, and nothing signals that one was written back. Without this ticket a writer faster than
the disk fails with QUOTA while its own pages are on their way out.

## The change

1. **A count per job:** `dirty_paid`, kept on the payer **and each ancestor** by the steps STR5 adds. **Not stocked per hart:** a stocked counter reads above 0 with nothing dirty, and both tests below depend on 0 being true. It moves with STR5's batches of up to 64 pages, not per page.
   **And where they are:** each job keeps an intrusive list of the file VMOs that hold dirty pages it pays for, one node per (VMO, payer), made with the payer array.
2. **When a charge for dirtying is refused** at job `J` (the refusing level, which `charge` already knows):
   - if `J`'s count is 0, the write fails with QUOTA (rule 4);
   - otherwise the thread queues on `J`'s waiter list, rechecks the count and the room, and asks for a writeback of **a VMO on the list** of `J` or of a job below it, not of the one it is writing: that one may have nothing dirty. The child to look in is found through the children's counts kept as a "has dirty" list, not by a walk of the tree. The WRITEBACK notice is made reliable for this case by the unsent list. Then it sleeps.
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
