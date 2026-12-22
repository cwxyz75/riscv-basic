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

## Design note and split (STR10's first pull request, 2026-12-22)

**The size.** Today's `fsd` has none of the stream shape: it gives `DataVmo` and `GetVmo` handles of its own VMO per file (`holders`, `mapped`, `stuck`, a state page, `rt::direct`), has no GRANT, REVOKE, `MakeRoom`, dirty budget or ceiling, and writes one transaction per page (`doofs::cache`). The ticket is that whole conversion plus the library's half. It cannot be built and verified in one piece, so the work is split in **two pull requests into the epic**, each leaving the epic building with its host tests green. (The engineer was told to split only after telling the manager; there was no way to ask during the run, so the split is stated here and in the PR, and the manager may reorder it.)

**PR 1 (this one): the parts with no server above them** (each has its own acceptance test on the host or in the existing boots):

1. *The fifth word of a GRANT request* (acceptance bullet of the ticket): `kcore::pager` (`link`, `claim`, `claim_done`): the entry keeps two bits in its colour word (`CALL_WAITS`, `SENT_AS_FAULT`; no new word: a pager wait's frame in the kernel is at the KT13 limit already), the request says fault only while no call waits on the key, and a call that joins a fault-made key makes the request be written again with 0. Model `kcore/tests/pager_grant_word.rs`, negative control `fault-pager-no-resend`. SYSCALLS (the grant paragraph) updated in place; the ABI is 35.0 (a server can see two requests for one key: a changed meaning, the manager's ruling).
2. *Reservations* (item 1, the `fsfmt` and `doofs` half), after the review of #1412: `Pool::reserve_blocks`, `unreserve_blocks` (a double release is `PoolError::Promise`), `begin_draw(share)`, `end_draw`, `overruns`; an ordinary `take` sees `available - kept - reserved` (deleting paths `available - reserved`). `fsfmt::tree::meta_blocks(keys, depth)` is a pure, saturating, term-by-term bound (per level `min(keys, FANOUT^r) + keys`, plus 2) and `Tree::depth`; `doofs::run_cost`, `Reservation` (not `Clone`), `Fs::reserve_pages` / `reserve_pages_at` / `release_promise` / `write_runs`.

**The rule for part 2 (B1 of the review): one promise is spent by one transaction.** The metadata of a transaction is a cost of the transaction, not of its pages (a run of one page costs several blocks beyond its data block, so a promise priced for 64 pages in one run is not enough for 64 runs of one page; the blocks a later transaction frees go to the free list, where an ordinary write takes them). So fsd's rule is: a grant is written back in **one transaction for each promise** (`write_runs`: the dirty pages of one grant of at most 64 pages, adjacent or not); before the transaction fsd **revokes** the rest of the grant's range (a page not dirty by then needs a new grant, and so a new promise), then queries the dirty pages, writes them, and gives back what is left of the promise (`release_promise`). A spent promise is refused for a second transaction (`pages` is 0). A promise is priced again when its transaction runs (`write_runs`, at the depth of then plus `TXN_GROWTH_LEVELS`): a tree that deepened by more than `SIT_GROWTH_LEVELS` (2) while it sat is topped up from the pool, and the transaction is refused whole with `NoSpace` (nothing written) if the pool cannot: that is the **one stated shape** of the rule (a tree that deepens by 3 levels while a grant waits); the transaction's own growth is priced. Cost: about ten metadata blocks a page for a 64-page promise at depth 5 (the bound is sound for any tree, so it is loose); the grants that sit unused are taken back first (item 4), so a small volume refuses at the grant, not after the write.

**PR 2 (not built; the manager decides whether to cut it in two): fsd on streams**, in this order: (a) `doofs::cache` rewritten to runs (one transaction per run of up to 64 adjacent pages, sizes and mtime from `pager_query_dirty`, `pager_writeback_fail`, `unpaid` pages decommitted), host tests `cache.rs`, `crash.rs`, `differential.rs`, the 10,000-page transaction count and the 1,000-files-of-one-byte test; (b) fsd serving GRANT (reserve `max(asked, 64 pages)`, commit once, spare-grants list and `pager_revoke`), the dirty budget with `pager_fail_grant` and its status, held fault grants, NO_HOLDERS let-go, STAT/FSTAT/QUERY from the kernel's size and time, `sync` per file, lenders and Files at `OPEN`/`CLONE`/`GETVMO` (STR17's shape, as memfsd has it); (c) `MakeRoom` (proto op, `fileserver`, memfsd answers at once, fsd's parked reply and queue, the library in `rt::fs` and libc), with the S4-SPEC amendment appended word for word with its approval paragraph (it is not appended in PR 1: the text describes a request nothing sends yet); (d) the priority ceiling (item 10) and the session's `job_set_sched` check, with the suite's other fsd launches checked by a boot; (e) the suite tests of the acceptance list (in `init/ktests.txt`), the two measurements, the census run.

**A question for the owner that PR 2 needs answered** (not a spec change): item 5 says a refused write gets "a status of its own (`pager_fail_grant`)", and `pager_fail_grant` takes the kernel's status codes only (FILE-STATUS: the file protocol's `QUOTA` "cannot be sent"). A status of its own therefore means **a new kernel status** (-19, an additive minor bump to 34.1, with its `errno` in libc and a line in FILE-STATUS) or the reuse of an existing one (`ShouldWait` would say "busy" but means "no data yet" on a stream read). Left to the owner; PR 1 does not need it.

## What was built (first pull request)

- `kcore/src/pager.rs`: `Field::Red` carries `CALL_WAITS` (2) and `SENT_AS_FAULT` (4) beside the colour (bit 0); `link` (a call joining), `claim` (the word is decided at claim), `claim_done` (a join during the write sends the request again), `unlink`'s hand-over (through `tree_replace`, which copies the whole word); `ArenaWaiters::make_fault`. Tests: `kcore/tests/pager_grant_word.rs` (7; the five that depend on the change fail on the old code, and three fail with the negative control). One-hart and four-hart narrowed boots of the slice that holds `a_store_to_a_clean_page_waits_for_the_servers_grant` (see the PR for what ran).
- `fsfmt/src/pool.rs`, `fsfmt/src/tree.rs`, `doofs/src/lib.rs`, `doofs/tests/space.rs`: as item 2 above. Mutants checked by hand, all die in `space.rs`: the data blocks only, an ordinary take that ignores the promise, no pricing again, a spent promise usable again, a transaction that takes beyond its share going uncounted. **Removing the `+ keys` split term of `meta_blocks` dies only in the monotonicity test, not in a run on a real tree** (no tree built by the tests, 255-byte names included, reaches the bound).

## Decision for PART 2 (A3 of the review of #1412): a refusal ends every waiter of the page

`pager_fail_grant` ends every waiter of the page, a fault's included. A call that joins a held fault's key (the request is written again with 0) could therefore get a mapped store killed if fsd refuses the grant for its budget. **The rule, to build in part 2 and to test (revised after the re-review of #1412: the first wording, "grant a word-0 page over budget, one page for each call that waits", bounded one moment and not time: a sequential writer got its first page over budget on every call, wrote it, returned short, and never reached `MakeRoom`):** fsd grants a request with the fifth word 0 over its budget **only when it holds a fault's request (word 1) for the same key in its queue** (it holds fault requests, item 5, so it knows). Otherwise a word-0 request is answered at once within the budget or refused at once with `BUDGET`. Owner-visible semantics: **a call may be refused while a fault is held for another key, and a fault is never killed by a call's refusal.** Refusals for **space** (NO_SPACE: no reservation can be made) are real refusals and end the fault as before: the page cannot be written back anyway. The rule is in SYSCALLS (grant paragraph). A sounder option, if the owner prefers it: a fault joining a key is never ended by `pager_fail_grant` of a *call's* refusal (a kernel change: the refusal ends only waiters of the kind that asked); it is more code in `kcore::pager` and changes the call's meaning again, so it is not chosen here.

## After the re-review of #1412 (what is pinned)

- `Fs::reserve_pages_at` never prices below the tree's depth now (a stale low figure would make `NoSpace` after the store reachable with little growth); `reserve_pages_priced` is the test-only unclamped call. **The residual case** (the tree deepens by more than `SIT_GROWTH_LEVELS` while a promise sits, then the volume fills: a fresh volume, depth 1, a grant made, a big untar deepens the tree to 4, the volume fills) is not proved away: the transaction that runs then is topped up or refused whole with `NoSpace`, nothing written. **What fsd does on that refusal (part 2, to test):** the pages are put back with `pager_writeback_fail` (dirty again, grant kept), the promise comes back whole, and the file stays on the dirty list to be tried at the next writeback and at `sync`, which then answers the error; a later attempt may succeed when blocks are freed (a commit returns retired blocks). A write that is refused is never lost silently: `fsync` answers `NO_SPACE`.
- A `Reservation` dropped with blocks in it panics in a debug build (`Drop`); `forget` is the deliberate way out.

## What was built (part 2a, the second pull request)

- **Statuses** `NO_SPACE` (-19, libc ENOSPC) and `BUDGET` (-20, ENOBUFS), ABI 35.1 (the owner approved both; `pager_fail_grant` takes them). Test `a_failed_grant_may_say_no_space_or_budget` (`ksys`).
- **`doofs::cache`** is the FILE-VMO shape: a page goes dirty only with a grant; `write_back` writes the dirty runs of a record in **one transaction** with the kernel's content size and time (`pager_query_dirty`'s header), `pager_writeback_fail` on a refusal (pages dirty again, promise whole), clean pages a writer still pays for are decommitted at once (`unpaid`), clean pages the kernel holds go on the table (so `memd` is told and a trim can drop them).
- **`doofs::grants`** (new): the records of grants (at most 64 pages, one promise each; a call for 16 pages gets a record of 64), the spare grants taken back oldest first, the dirty budget (limit twice the budget), A3 as amended, the held faults, the pass of writeback (`step`: one record a turn, the server serves its requests between records), `flush_file`, `flush_all`, `forget`.
- **`fsd` on streams**: the lenders (`memfs::Lenders`, as memfsd), `open_data`/`unlend`/`conn_closed`, `by_stream` for files (READ/WRITE/APPEND by message are NOT_SUPPORTED, `DataVmo` too), `get_vmo` as a duplicate of the connection's lender, GRANT served by `Grants::request`, the dirty budget a tenth of RAM (`DIRTY_PAGES=<n>` is a test setting), the let-go by NO_HOLDERS on the maker (flush the file, close the VMO and the lenders, release the node), STAT/FSTAT from the kernel's size and time and nothing flushed for them, QUERY and `make_index` take the dirty files' figures into their inodes first, `sync` per file, a refused writeback leaves the file dirty and `sync` answers the error. The state page, `Shared`, `holders`, `mapped`, `stuck`, the shrink probe and `hold_to_publish` are gone. **Caveat:** `rt::direct` and `DataVmo` go with STR11; fsd answers NOT_SUPPORTED to them now.
- **Why the server cannot deadlock** (comment in `fsd.rs`): the server never touches a page of its own VMOs that may be absent, never waits for a client, and a pass writes one record a turn with its requests served between records.

**A bug the first boot found (and a host test for it, `a_pass_does_not_take_back_a_grant_nothing_was_stored_under`):** a grant made at the budget started a pass at once, the pass took the unspent grant back before the writer had stored a page, the writer asked again, and so on for ever (one hart). A pass now writes only a record that has a dirty page. And a second one the mutant check found: a held fault was held again by `serve_held` when the pass ended with every writeback failing (`serving` flag; `a_fault_at_the_limit_with_every_writeback_failing_is_granted_when_the_pass_ends`).

**Deviations and decisions.** (1) The two statuses above (approved). (2) A3's refinement as amended: a call is refused (BUDGET) while a fault is held for another key; a fault is never refused for the budget. (3) `a_write_larger_than_the_dirty_budget_is_written_whole` is `a_write_over_the_dirty_limit_is_refused_at_once_and_goes_through_after_the_writeback` in this part: until `MakeRoom` (the next part) the library has no way to ask for room, so the test writes, takes the refusal, calls `sync` itself and writes again; the next part replaces the `sync` with the library's `MakeRoom` and the name with the ticket's. (4) The NoSpace-after-the-store refusal (the tree deepening more than `SIT_GROWTH_LEVELS` while a promise sits) cannot be made on a real volume by a test in reasonable time: it is tested on the host (`a_write_the_file_system_refuses_leaves_the_pages_dirty_and_the_promise_whole`, `a_refused_writeback_puts_the_pages_back_dirty_keeps_the_promise_and_is_tried_again`) and not in the suite.

**Figures (host).** 10,000 dirty pages of 10 files are written in at most 10,000/64 + 10 transactions (`ten_thousand_dirty_pages_of_ten_files_are_written_in_at_most_a_run_a_transaction`); 1,000 files of one byte are all granted while blocks are free (`a_thousand_files_of_one_byte_are_all_granted_while_blocks_are_free_and_none_is_held_over`).

**Mutants (host, by hand; all die in `cargo test -p doofs --test cache`):** `+ keys` removed from `meta_blocks` (`fsfmt --test tree split_bound`: needs 144, bound 143); a word-0 call granted over the limit with no fault held; spare grants never taken back; unpaid pages not dropped; a fault refused at the limit with a pass ended; a pass that writes a record with no dirty page.
