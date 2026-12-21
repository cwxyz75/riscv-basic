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
   - otherwise the thread queues on `J`'s waiter list, rechecks the count and the room, and asks for a writeback of **a VMO on the list** of `J` or of a job below it, not of the one it is writing: that one may have nothing dirty. The child to look in is found **by reading each job's children under that job's own lock, a lock at a time, on the waiter side only** (`Jobs::dirty_pick(level, skip)`; the "has dirty" list of children this ticket first named put the root's lock on every per-event credit and was removed after review). The request is a WRITEBACK request of the waiting thread's own (`kcore::pager::writeback_key(tid)`, one per waiter), which a full channel does not lose. Then it sleeps.
3. **The wake.** Each job has one atomic word "has waiters", so a step that credits a level with none touches no lock, the root's above all. The steps that lower the count (done, cut, decommit, destruction) wake waiters of the levels they credit, after the family
   lock is let go, **first come first served and at most as many as pages came back**. A woken writer charges again; if another took the room it queues at the back (third re-review F1: at the front it was woken again at once and the writers behind it never).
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


### Third follow-up (the Opus re-review of 0187d527)
- **F1 wake storm**: `Level::credited(pages, everyone)` owes `max(pages, waiting)`, read at the credit (the old `EVERYONE` 2^40 was re-added by every wake while the list was not empty, so the first eight writers were woken for ever). A woken writer links at the **back** (`arrive` has no `front`; `link_front` is gone). Only the last slice of a drain is the ending credit (`DirtyRun::set_ending`). Tests: `dirty_decisions::one_ending_credit_wakes_each_of_twelve_writers_once_though_each_links_again`, `pager_payer::the_wake_of_an_ending_credit_is_bounded_by_the_writers_linked`.
- **F2 early QUOTA**: a gone VMO is BAD_HANDLE (`writeback_object` returns `Result`, `writeback_wait_begin` fails BAD_HANDLE), so the writer sleeps for the drain's credit; `none_left` also looks at the charge once more before QUOTA. Test: `writeback_wait_calls::a_vmo_that_has_ended_is_bad_handle_not_peer_closed`.
- **F3 wiring**: `pager_payer::the_end_of_a_small_vmo_wakes_every_writer_waiting` and `the_end_of_a_big_vmo_wakes_every_writer_waiting` (each fails with its site's `ending()` made `new()`).
- LOW: `dirty_search` says `Capped` (a walk that met 2^16 steps fails QUOTA plainly, no sleep); the pager_payer doc assertion; `CpuCells` sharing documented (a hart beyond the count shares a set of CAS words: contention only); the refusal cells stay `MAX_HARTS` words (16 KiB) in the tree, with the reason in `job.rs`.

### Fourth follow-up (the Opus re-review of 91abcdf0)
- **F1**: every drain slice is an ending credit, and `dirty_sub_core` applies `all` only where it removes the (VMO, payer) entry (once per entry): `pager_payer::the_slice_that_removes_a_payers_entry_wakes_every_writer_waiting`.
- **F2**: a writer that asked a VMO that ended looks for the entry in the level's subtree (`Jobs::dirty_holds`) before it sleeps: held, it sleeps (the removal wakes it); gone, it looks at the charge again: `the_entry_a_writer_picked_is_found_gone_after_a_repay_and_the_end`.
- **F3**: `credited` raises `owed` to `waiting` for an ending (`fetch_max`); an ordinary credit adds pages up to `waiting`: `an_ending_that_settles_many_times_owes_no_more_than_the_writers_linked` (5 and 12 waiters).
- The back-link rule (a woken writer that finds no room links at the **back**, not the front as this ticket first said) is a change to the owner-approved design, made because at the front it was woken again at once. QUOTA also answers a search that met its bound and a ninth VMO after eight set aside (SYSCALLS, ST8).

### Fifth follow-up (the Opus re-review of 2928f7e3)
- The writer sleeps only on a provably certain event (`kcore::dirty::none_found(woken, (count_zero, ended_held), looked)`): the level's count reads 0, or the entry of an ended VMO it asked is still its payer's (`Search::Found` names the payer job; `Jobs::dirty_entry_held` is one lock take; no second walk, no capped case); else one more look at the charge, then QUOTA. This replaces the `tried == 0` sleep and `dirty_holds`.
- F3: `pager_payer::a_payer_with_a_page_in_each_of_several_slices_wakes_each_writer_once` catches `let all = all;`. F6: loom/shuttle `an_ending_credit_with_the_count_above_0_wakes_each_writer_once`; the model's pass-on is `credited(1, false)` as the kernel's. F7: the left-over re-add is capped at `waiting`.

### Sixth follow-up (the Opus re-review of 3b8cc71f)
- A count of 0 is no longer a reason to sleep (every step that lowers it credits the ledger first): `none_found(woken, ended_held, looked)`; the only sleep is for a held entry of an ended VMO, then one more look, then QUOTA. The set-aside VMOs are `kcore::job::Aside` (one word: uid and the ended VMO's payer job) so the wait's frame does not grow (KT13); `Jobs::any_entry_held` is tested in kcore.
- The left-over of a wake is tested (`dirty_decisions::the_left_over_of_a_wake_is_never_more_than_the_writers_linked`); `dirty_sub_core` asserts the count does not fall below 0.
