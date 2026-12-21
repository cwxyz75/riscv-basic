---
id: STR26
kind: slice
title: "Kernel: a stream transfer holds nothing while it waits for a server, and a write gets leave for the whole of itself before it writes, so an append stays one piece and a stalled one holds up nobody"
area: kernel
horizon: long
complexity: M
change_risk: H
epic: streams
blocked_by: [STR14, STR16, STR18, STR20, STR25]
refs: [STR0, STR2, STR4, STR10, STR14, STR25, OD451, CONCURRENCY, KERNEL-V1-SPEC, INVARIANTS, SYSCALLS]
---

**The owner's decision** (2026-12-21, OD451): **nothing is held across a wait for another program.** Section 11.3 of `docs/records/ipc-vmo-review-2026-12-21.md`, and the note after section 11, which corrects it on large appends.

**The spec text is approved** (owner, 2026-12-21, OD452) and goes in with STR25. This ticket makes it true, and changes no spec.

## Today

- A write that needs a grant sleeps for the server's answer **with the append hold taken** (`write_appending`, `granted`, `kernel/src/user/stream.rs`), and with the seek hold if it uses the stream's offset. The same goes for the wait for an old tail page that is
  absent. Every other appender then waits for that server as well.
- **Reads too:** a read at the stream's offset keeps the seek hold while it waits for an absent page of the file (`read_call`, `page_wait`); it lets go only when the page is the caller's buffer's. So does a write inside the file that must fetch a page it writes in part.
  Everyone who shares the stream then waits for the disk.
- **The grant is looked at one 64 KiB chunk at a time** (`grant_gate`, `trap_gate`, `kcore/src/aspace/file.rs`). So a large append can write its first chunks and only then find that it needs a grant. Letting go of the hold at that point would let another append land in
  the middle, and break "an append is one piece" (KERNEL-V1-SPEC, the amendment of 2026-12-20, item 2). So letting go is not enough by itself.

## The change

1. **The whole write first.** Before the first byte, the write looks for the first page in `[start, start + total)` it has no leave for: one comparison for a file with a limit; a walk of the grant bits, a leaf (64 pages) a step with a preemption point between steps, for
   a trapped file. If there is one, it asks for the range from it to the end of the write, as the request does today.
2. **It waits holding nothing.** It lets go of the append hold and the seek hold, waits, and begins again: a new place in the hold's queue, a new start for an append, and the look of item 1 again. **The same goes for every page a transfer waits for with a hold taken**, in a read or a write: before the first byte it lets go, waits and begins again; after it, it ends short. `read_call` does this
   already for the caller's buffer (`ReadEnd::Blocked`).
3. **What ends it.** Leave for the whole: it writes in one piece. Leave for a part and a refusal of the rest: it writes the part and ends short, by the `denied` path that exists, **so "begin again" must keep that the rest was refused**. A refusal of all of it: the server's status.
4. **After the first byte, a write that holds the append hold never waits for the server.** If leave it had is gone (revoked meanwhile), it ends short.
5. **The request says who asks.** The fifth word of a GRANT request, 0 today, is 1 when a fault made it (a mapped store, or a kernel copy into a mapped page) and 0 when a stream write did. STR10 needs it.
6. **The file library goes on after a short write**, appends included, until all is written or a call moves nothing. Today a large `write()` completes, and libc hands a short count straight to the program (`File::stream_write`, `libc/src/fd.rs`), so without this a program that does not look at the count would
   lose the rest. An append larger than the server allows at once is then several pieces, each whole. One it allows at once is one piece.

**Built after STR18 and STR20**, which change the same gates: the look at the whole range applies STR18's rule for RESERVE pages and STR20's "grants bind what is written through a File".

**Fairness.** A writer that waits can be overtaken, and what it was granted can be used by others. Each time that happens somebody's write finished, and the server grants at least a step more than was asked. If the test below shows a large append starved by small
ones, stop and ask: do not add a reservation or a queue.

Delete the clause about this ticket from CONCURRENCY rule 4's "Not met yet".

**ABI:** the major in force when it lands decides; the order in which appends are served changes, so a major.

## Acceptance

Write each first and watch it fail.

- **Suite:** `an_append_waiting_for_its_grant_holds_up_nobody`: the server leaves one append unanswered; another process's append inside the limit finishes. `a_large_append_that_needs_a_grant_is_one_piece`: 1 MiB appends from one process and
  records from another, over a limit that ends in the middle of the large one: no record lands inside it. `a_large_append_among_many_small_ones_finishes`.
  `a_reader_waiting_for_the_disk_does_not_hold_the_offset`: two threads share a stream; one read waits for a page the pager withholds, and the other's read of a page that is there finishes.
  `a_write_larger_than_one_grant_is_written_whole`, through libc, at an offset and as an append.
- **Host:** the stream model with grants of random sizes, refusals and revokes: an append that returns its full length is one piece. The hold's loom model: no hold is held at a wait for a grant or a tail page. **Mutation check:** look at the first chunk only: the
  large append is split.
- **Work count:** a write inside its grant costs what it did, but for one comparison (a limit) or its own pages' bits (a trapped file).
- One narrowed one-hart boot, the four-hart one, and a census boot. **Fable review.**
