---
id: AVR4
kind: slice
title: "async-vmo 4: the launcher starts a program as a sequence of read requests on its service loop, charged to the program's job; its answer carries the job handle"
area: session
horizon: long
complexity: M
change_risk: M
epic: async-vmo
blocked_by: [AVR3]
refs: [AVR0, OD416, OD409, S4-SPEC, T377, LLIM3, QDEF1]
---

**What.** S4-SPEC's amendment of 2026-12-16, items 1 and 2. On `epic/libc-limits` (b3f52c60; on `main` when this starts)
`init/src/bin/launcher.rs` runs each start in a worker thread: `spawn_for` starts an `rt::offload::Task` running `spawn_job`, binds the
task's event (`TASK | id`) and the client's PEER_CLOSED (`GONE | id`) and parks the connection; `settle` takes the result or cancels
(`thread_interrupt`). The thread and its stack are the launcher's; the reads it makes (`rehome_strings`, the image through
`spawn_exact_cancel`) wait on the client's pager.

## Design

1. **A start is a state machine** (`Start`) kept in a map by id: `Decoding -> Accounting -> CopyingStrings(Reader::ToVmo) ->
   Loading(rt::spawn::Load) -> Answer`. Everything `spawn_job` does that does not read the client's memory (decode, `account_namespace`,
   `job_create`, `label_process` on the launcher's own copy of the strings, the reply) runs on the loop as it ran in the worker; those
   steps call servers the launcher depends on, as before.
2. **The reads** are AVR3's `Reader` (the strings, client VMO to a VMO in the program's job) and `Load` (the image), bound on
   `Core::port()` under `TASK | id`; `other_event` calls `advance`. The connection stays parked (`core.park`) and `GONE | id` stays
   bound, exactly as now.
3. **Charge.** `job_create` runs before the first read, as it does now, and every request names **the program's new job**: the client
   asked for that job and its ancestors bound it (OD409), so a pager that never answers costs the asker's subtree one buffer and one
   record, and the job, the process and the copied strings the start had made.
4. **Cancel.** `GONE | id`, or any failure: drop the `Start`. Its `Drop` closes the pending request (the cancel), the process, the job
   and the copied VMO, in that order. No flag, no interrupt, no thread to wait for.
5. **The answer carries the program's job**: `proto::launch`'s reply gains one handle, the program's job duplicated with MANAGE and
   TRANSFER only (S4-SPEC amendment item 2), for the asker to name as payer (AVR5). The protocol's version and goldens move with it;
   every asker (`sh`, `sessiond`, the suite) takes the handle and closes it when the program is reaped.
6. **Deleted here**: `spawn_job`'s thread entry, the `Task` and its bindings in the launcher, `ImageRef::spawn_exact_cancel`,
   `spawn_from_vmo_exact_cancel` and `VmoSource::with_cancel` (`rt/src/spawn.rs`) once the launcher was their last user outside
   `hello` (`hello`'s `offload image` mode goes in AVR5; if it still calls them, AVR5 deletes them).
7. **No count and no scan.** Starts are bounded by the launcher's connections and their accounts as today (one parked start a
   connection); the map is keyed by id.

## Acceptance check (written first)

1. Suite, rewritten from T377's launcher cases (`init/src/bin/suite.rs`):
   - a start whose image VMO is a pager VMO of the test's with an unsupplied page is accepted and pending; **a second start on another
     connection completes meanwhile**; the first completes when the page is supplied, and the program runs with its arguments intact;
   - the same for a strings VMO; and for a strings VMO forced out to swap;
   - the client closes its connection while its start is pending: the program's job is gone (NO_PROCESSES, then its handle's
     destruction seen), **the launcher's thread count is unchanged throughout (one)**, and the launcher's own job ledger is what it was;
   - the pending start's memory is on the **program's** job, not the launcher's (the JOB topic of each, before and during).
2. Host, `proto::launch`: goldens and round trips with the job handle in the answer; an old-version reply is refused.
3. Mutation checks: name job 0 (the launcher's own) in the requests (the ledger test fails); do not drop the `Start` on `GONE` (the
   cancel test fails on the job that stays).

## Documents in the same PR

`docs/reference/REQUEST-IDS.md` if the reply's change touches its table; TEST-TOOLS (the rewritten tests). The launcher's module docs.

## Review and gates

Default review. No kernel code. May share a feature PR with AVR3 and AVR5.
