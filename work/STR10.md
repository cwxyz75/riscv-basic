---
id: STR10
kind: slice
title: "fsd on streams: blocks reserved before a page goes dirty, writeback in runs, a dirty budget, let-go by signal, and fsd and blkd above the programs they serve"
area: fs
horizon: long
complexity: H
change_risk: H
epic: streams
blocked_by: [STR4, STR5, STR6, STR7, STR9, STR15, STR16, STR17, STR18, STR20, STR25, STR26, T389]
refs: [STR0, STR17, OD394, OD395, OD396, FI1, FA7, OD451, FS-SPEC, S4-SPEC, CONCURRENCY, OD454]
---

## Today

- Space is checked when the server writes (`Pool::take`, keeping 64 blocks for deletes). A store through the VMO meets a full disk only at writeback.
- Writeback makes one transaction per page (`doofs/src/cache.rs`), each with extent, inode, counters and index keys.
- File VMOs live by connection counts, `mapped` (never let go) and `stuck` (retried at each sync).
- One thread does everything, and waits only for blkd. Nothing limits dirty pages. fsd and blkd run at priority 10, like a program.

## The change

**Open answers the STR17 shape** (2026-12-21): `OPEN` and `CLONE` of a file answer a duplicate of the file's read or write lender, a File (STR20) fsd keeps per file
while a connection needs it (STR17 item 1), and the client makes its stream. fsd makes no stream and no File per open. `GETVMO` answers the lender too: no client receives fsd's VMO, except `rt::direct` until STR11. Build it that way from the start.


1. **Reservations** in `fsfmt/src/pool.rs`: `reserved: u64`. An ordinary `take` sees `available - kept - reserved`; writeback takes from its own reservation.
   - Cost of a run of `n` pages: `n` data blocks plus `meta_blocks(n)`. Write `meta_blocks` as a pure function from the tree's fan-out and
     depth (the path, plus splits), and prove it by test: random writeback under a full reservation never meets NoSpace.
   - Keep granted and unwritten ranges per node. Release on done, cut, unlink and reap, and let-go. Nothing is rebuilt at mount.
2. **Granting** on a GRANT request: reserve `max(asked, 64 pages)` when the pool has room, and more on sequential growth. Short of room: commit once, since
   that returns retired blocks, then grant what fits, or `pager_fail` with NO_SPACE.
3. **Writeback in runs.** One transaction per run of adjacent pages, at most 64. Yield to waiting requests between runs: a grant wanted by a writer is served before the next run.
4. **Failures** use `pager_writeback_fail` (STR4). Delete `keep_dirty` and the write into fsd's own VMO. No writer waits in the kernel for a write-back (STR25), so a dead disk needs no call to end such waits: `MakeRoom` answers with the disk's error.
   - **Spare grants come back first.** Keep a list of files with granted and unused pages. Before refusing a grant for space or for the budget, `pager_revoke` from its head until the request fits. Otherwise 1,000 files of one byte each, with 64 pages granted apiece, make an empty disk answer ENOSPC.
5. **The dirty budget** counts granted pages, since fsd hears of a dirty one only from a query. At most a tenth of RAM dirty per volume (Linux's `dirty_background_ratio`). At that figure fsd **starts writeback at once**, not at the
   2 s interval. At twice that, after taking spare grants back:
   - **a stream write's request is granted as far as the budget lets it, from its start, and the rest refused at once** (OD451), with a status of its own (`pager_fail_grant`): the write ends short or with that status, and the library asks for room (item 11). Granting the part is what lets a write
     larger than the budget go forward;
   - **a fault's request** (STR26's word in the request) is held, in the one queue it shares with `MakeRoom` (item 11), and served in order as runs complete, since a fault has nobody to answer. **It is held only while a writeback is in flight**; with none to start (nothing is dirty), fsd grants.
6. **`unpaid` pages** from `writeback_done` are decommitted at once (STR5).
7. **Sizes.** SETSIZE stays a request: flush the cut tail, update the inode, then `vmo_set_content_size`. Growth's size comes back from
   `pager_query_dirty`; the inode takes it, and `modified_ns` as mtime, in the run's transaction. STAT and FSTAT answer the kernel's content size and time for a file that is open, and flush nothing (they flush the file today). A QUERY or MAKE_INDEX on size or mtime first takes the figures of the files on the dirty list into their inodes: these exist in fsd only.
8. **Let-go.** Bind NO_HOLDERS (STR7) per file VMO, on the handle `pager_create_vmo` with FILE returns (the maker from creation, with WAIT: STR15): on it, write back, then close. Delete `holders`, `mapped`, `stuck` and the shrink probe.
9. **`sync`** on one file flushes that file and commits. Keep a list of files with dirty pages for a whole-volume sync.
10. **Priority ceiling (OD395).** First thing in `main`, fsd and blkd call `thread_set_sched(0, 21, 0)` and stop with a named line if it is refused. Narrow CONCURRENCY rule 3 for pager waits. The
    session's job allows 31 (`init/src/session.rs:263`); launched programs stop at 20. Check the result of the session's `job_set_sched`, ignored today.
11. **`MakeRoom`** (OD451; the S4-SPEC text is approved, OD452: this ticket's PR appends it from `docs/records/spec-drafts-2026-12-21-waits.md`, word for word, with its approval paragraph).
    - *fsd:* the reply is parked as a slow read's is, and other requests are served between runs. Requests are taken in the order they came, in one queue with the faults' held grants. That is where the queue STR6 kept in the kernel belongs.
      - `why` BUDGET: write back, in runs, what was dirty when the request arrived, until some of the range fits the budget or nothing of that is left. **Grant that part before answering**, so a heavy writer elsewhere cannot take the room first.
      - `why` QUOTA: write back **all** that was dirty when it arrived. Stopping when "the range can be allowed" would stop at once: at a job's limit fsd has already allowed it, and it is the quota that is short.
      - A client that asks and never writes pins nothing: spare grants come back first (item 4).
    - *the file library*, which libc uses too, after a write that moved nothing:
      - refused by **fsd's budget**: `MakeRoom` with BUDGET, then the write again. It goes on while fsd answers that bytes are allowed, and stops with the status when nothing was written back and nothing is allowed;
      - **QUOTA with `a2` 1** (STR25): `MakeRoom` with QUOTA **once**, then the write again. A second QUOTA is the program's. More rounds would only write back other programs' pages;
      - QUOTA with `a2` 0, or a stream with no connection to ask on: the status goes to the program.
      - an append asks for "the end", since only the server knows where that will be.
      The wait is a `channel_call`: it lends priority, and the server's death or the program's ends it. **A signal's handler runs during it and does not end it** (OD454; SGN2 builds that): the call is resumed, and the write goes on.
    - *memfsd* answers at once that nothing was waiting.
    - **What is accepted:** pages held by another file server are not written back for this one, and at a job's own limit a sibling can take the room first. Both are QUOTA, plainly.

**Why this cannot deadlock** (write it in the code): fsd waits only for blkd; it never touches its own clean or absent pages; a held grant (a fault's) and a parked `MakeRoom` are released by
a writeback fsd has already started; no pager call takes the append hold; fsd and blkd run from the boot image, not from a disk they serve.

## Acceptance

- **Host:** `doofs/tests/space.rs` (reservations, with the `meta_blocks` proof test), `cache.rs` with STR4's kernel model, `crash.rs` and
  `differential.rs` with sizes arriving by writeback. **Mutation checks:** reserve data blocks only; release a reservation twice.
- **Host:** 10,000 dirty pages of 10 files: transactions at most pages / 64 plus one per file; a grant request waits for at most one run. 1,000 files of one byte on a small pool: no refusal while blocks are free, and no grant held with nothing in flight.
- **Suite:** `a_full_disk_is_enospc_at_the_write_never_after_it`, `a_mapped_store_on_a_full_disk_is_sigbus` (SIGBUS needs SGN3, in the
  signals epic and not done: until it lands, the test checks the exit a PAGER exception gives the process, as STR24's C test does, and SGN3
  turns it into SIGBUS),
  `a_fast_writer_waits_for_the_disk_and_finishes` (in `MakeRoom`, never in the write: a count of the time spent in `stream_writev` says so),
  `a_writer_at_its_jobs_limit_copies_a_file_larger_than_the_limit`, `a_steady_writer_does_not_starve_another_of_room`, `a_job_full_of_its_own_memory_asks_for_no_write_back`,
  `a_dead_disk_ends_make_room_with_its_error`, `a_write_larger_than_the_dirty_budget_is_written_whole`, `an_append_refused_by_the_budget_is_tried_again_and_lands_once`, `fsd_lets_go_of_a_file_when_its_last_mapping_goes`,
  `a_busy_program_at_20_does_not_hold_up_a_page_in`, `a_cut_file_never_shows_old_blocks`.
- **Two measurements, in the PR** (OD445; findings F5 and F6 of `docs/records/ipc-vmo-review-2026-12-21.md`). They set no bar, and nothing changes for them here:
  - bytes a second of a large cached stream read, against a plain copy of the same memory. A stream read goes through a kernel buffer that is zeroed twice
    (`kernel/src/user/stream.rs`, `kernel/src/heap.rs`). D22 has the same question for read requests: add the figures there;
  - the time a writer waits for a grant while another process reads uncached data, since one fsd thread and one blkd request serve both.
- **The fifth word of a GRANT request is the first waiter's of its key** (STR26's limit, stated in SYSCALLS): a stream write that joins a key a fault made sends nothing, so the server sees 1 for a request a kernel call waits on, and a server that holds a fault's request while it makes room holds that call too (OD451 forbids it). Make the word say fault only for the first waiter's own fault, and re-send the request with 0 when a call joins a fault-made key (`kcore::pager::link`, with `pager` models and a host test: a stream write joins a fault-made key, the server sees a second request with 0). Until it lands, item 5's "held while a writeback is in flight" must not be built on the word alone.
- **Fable review**, and an Opus re-review of the reservation code.
