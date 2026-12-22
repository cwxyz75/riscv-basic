---
id: STR25
kind: slice
title: "Kernel: a stream write at its job's limit answers QUOTA at once. The wait for write-back (STR6) goes, the count of dirty pages stays, and the answer says whether writing them back could help"
area: kernel
horizon: long
complexity: M
change_risk: M
epic: streams
blocked_by: [STR5, STR16]
refs: [STR0, STR6, STR10, STR16, STR26, OD394, OD451, CONCURRENCY, KERNEL-V1-SPEC, FS-SPEC, INVARIANTS, SYSCALLS]
---

**The owner's decision** (2026-12-21, OD451): **a kernel call never waits for room.** It undoes STR6. The reasons and the comparison are in `docs/records/ipc-vmo-review-2026-12-21.md`, sections 11.1 and 11.2.

**The rule and the spec text are approved** (owner, 2026-12-21, OD452). This ticket's PR puts rule 4 in `CONCURRENCY.md` and appends the KERNEL-V1-SPEC and FS-SPEC amendments from `docs/records/spec-drafts-2026-12-21-waits.md`, word for word, with the approval paragraph. Nothing else in a spec changes.

## Today

`stream_writev` to a `WRITER_PAYS` file by a job at a limit searches the job's subtree for a VMO whose dirty pages it pays for, asks that VMO's pager to write back, and sleeps with no deadline. A mapped store at the same limit does not wait. PR #1388, a
further round of fixes, is closed unmerged; its branch `str6c` is kept for reference.

## The change

1. **The answer.** A write refused at a job's limit with nothing moved is QUOTA at once. `a2`, a new result, is 1 if the job that refused, or one below it, pays for a page of a file that is not written back yet (`Jobs::dirty_paid` of that job above 0), else 0.
   One bit and not the count, which would tell a program about its siblings. With bytes moved it is the short count, as now. **It is a fact about the refusal, not "call again"** (CONCURRENCY rule 1): what to do about it is STR10's, in the file library.
2. **What goes:**
   - `kernel/src/user/dirtywait.rs`; `pager_wait_writeback` (`pagers.rs`); `Wrote::Full` and `Stop::Full` (`stream.rs`); the memory worker's `DIRTY_WORK`;
   - in `kcore/src/dirty.rs` everything but the count: the waiter, `arrive`, `leave`, the wake half of `credited`, `wake`, `OWED`;
   - in `kcore/src/job/dirty_acct.rs` the pick, the stack of levels owed a wake, `dirty_with`, `dirty_pass_on`, and the entry a job keeps for each VMO (`dirty_attach`) **if nothing but the pick reads it: check, since `payer.rs` makes it**;
   - the WRITEBACK request a waiting thread sends, and `WRITEBACK_KEY`. The notice that a VMO has dirty pages (T317) stays;
   - `pager_fail_writeback` (call 19), its number not reused; ST8's text on waiting; the loom model and the negative controls of the wait.
3. **What stays:** all of STR5, and `dirty_add`, `dirty_sub*` and `dirty_paid`, on the payer and each ancestor. The level that refused is still needed for `a2`: keep the note the ledger leaves, or carry the level in the error, whichever is less code.

**Watch.** The hooks sit on the write path, every section's end and the memory worker. Take them out whole: no flag that is never set, and no list that is never read. The PR lists what was deleted and states the lines.

**ABI:** a major (a call goes, and a call that waited answers). **Census boot**: takes of the job lock go.

## Acceptance

- **Suite:** `a_write_at_the_limit_answers_at_once_and_says_if_unwritten_pages_hold_the_room`: a job at its limit, once with dirty pages of file A while writing file B, and once with anonymous memory only. QUOTA both times, `a2` 1 and then 0, and the pager is
  sent nothing. It fails today: the first case sleeps. The write succeeds after the test's pager has written the pages back.
- STR6's suite tests become tests of this answer or go with the wait; the PR maps each one. STR5's and STR16's payer models pass unchanged, with the count equal to a recount.
- `kernel_stack_budget` and the counts of work per call are no worse. One narrowed one-hart boot, and the four-hart one. **Fable review.**

## What was built (STR25's pull request)

- **The answer.** `xfer_call` (`kernel/src/user/stream.rs`): a chunk's section refused at a job's limit (`VmoError::Quota`) with nothing moved is QUOTA at once with `a2` = 1 if `Jobs::dirty_paid` of the job the ledger noted as the refuser (`Jobs::take_refusal`, kept: one word per hart, read in the section that made the refusal) is above 0, else 0. Only the charges of a pager's file's pages note a refuser (`charge_pages_lvl`, `transfer_lvl`); any other QUOTA of the call (a plain VMO's growth, kernel bytes, the machine's commit, a status `pager_fail_grant` gave) has `a2` 0, written by `write_reply` for every QUOTA (review of #1401). The error carries it in `Stop::Quota(a2)` (the chunks' error type is `Stop`, a status or the QUOTA with its bit: one word, so no frame of the chain has a parameter for it, KT13). With bytes moved the call ends short as before. Every file gets the answer, `WRITER_PAYS` or not (`a2` is a fact about the count, which only `WRITER_PAYS` files raise).
- **Gone.** `kernel/src/user/dirtywait.rs`, `pager_wait_writeback` and its sleep (`pagers.rs`), `Wrote::Full`, the old `Stop::Full`, `DIRTY_WORK` and `queue_dirty_wakes`, the section end's `take_owed`, `kcore::dirty`'s waiter, queue, `arrive`, `leave`, `credited`, `wake`, `OWED`, `WbEnd`, `NoPick` (the file keeps `Level` with the count), `Jobs::dirty_pick`, `dirty_with`, `dirty_pass_on`, `dirty_wake_push`/`pop`/`pending`, `dirty_waiting`, `dirty_attach`/`dirty_detach`/`dirty_entries` and `JobBody::dirty_vmos` (**nothing but the pick read the entry**: the payer's `pay_prepare` step, the one step of the count that could be refused NO_MEMORY, goes with it; `dirty_add` and `dirty_sub` take no VMO uid, the drains' runs no `ending` mode, `DyingVmo` no uid), `dirty_sub_to`/`dirty_sub_ending`, `Ledger::common_ancestor_of`, `Hot::{dwake_next, dqueued}` and `Tree::dwake`, `WRITEBACK_KEY` and `writeback_key`, `PageMap::has_transit`, `Vmos::{writer_waits, writeback_ask}`, `WbAsk`, `ksys::pager`'s `writeback_step`, `writeback_object`, `writeback_wait_begin`, `pager_writeback_done_end`, `writeback_waits_ending` and the WRITEBACK kind of `pager_fail`, `WaitList::link_first` and the `DQueue` impl, syscall 19 (`pager_fail_writeback`, in `abi`, `rt`, `libsys/symbols-v1.txt`; the number is never reused), the loom model and its three negative controls (`kcore/tests/dirty_wait.rs`, `fault-dirty-*`), `kcore/tests/dirty_decisions.rs`, `ksys/tests/writeback_wait_calls.rs`.
- **Stays.** All of STR5 and STR16, `dirty_add`, `dirty_sub`, `dirty_paid`, the refusal note, the T317 notice that a VMO has dirty pages (a request of kind WRITEBACK), `pager_writeback_fail`.
- **STR6's suite tests**, each: `a_writer_of_file_b_waits_for_file_a_under_another_pager`, `a_writer_at_its_limit_continues_when_its_pages_are_written`, `a_writer_at_its_limit_with_nothing_dirty_fails_at_once` become `a_write_at_the_limit_answers_at_once_and_says_if_unwritten_pages_hold_the_room` (A dirty and paid for by the writer while it writes B under another pager: QUOTA, `a2` 1, twice, the pager sent nothing; written back, the write goes through; anonymous memory only: QUOTA, `a2` 0); `a_write_back_that_gives_no_room_ends_the_wait_with_quota` becomes `a_write_refused_above_the_writers_job_counts_the_pages_below_the_level` (the refusing level is the parent: `a2` 1 while a page below it is not written back, 0 after); `a_write_that_has_written_returns_the_short_count_and_does_not_wait` stays (the short count, as before); `a_writer_at_its_limit_does_not_hold_up_another_jobs_append`, `a_failed_disk_ends_the_wait`, `a_waiting_writer_ends_with_a_kill_or_the_pagers_death`, `an_interrupt_ends_a_writers_wait_for_write_back` and `the_destruction_of_the_file_a_writer_waits_for_ends_the_wait` go with the wait (nothing waits to be held up, failed, killed, interrupted or ended). Host: `pager_payer.rs`'s `the_dirty_count_follows_the_pages` and `a_refusal_names_the_level_and_its_count_is_the_answer` replace the two that read the entries and the pick; the two that read the wake go; the random model's count against a recount is unchanged.
- **The text.** `CONCURRENCY.md` rule 4 replaced (OD452); the KERNEL-V1-SPEC amendment (eighth) and the FS-SPEC amendment appended word for word with the approval paragraph. The S4-SPEC one is STR10's.
- **ABI 30.0** (a major: a call goes, and a call that waited answers).

