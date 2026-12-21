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
