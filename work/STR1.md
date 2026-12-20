---
id: STR1
kind: slice
title: "Kernel: a byte-exact content size per VMO and the stream object (create, readv, writev, seek, set flags) on ordinary VMOs, with appends ordered by a named hold"
area: kernel
horizon: long
complexity: H
change_risk: H
epic: streams
blocked_by: [FA5]
refs: [STR0, OD394, OD416, OD419, OD424, T384, KERNEL-V1-SPEC, INVARIANTS, SYSCALLS]
---

## Today

- `Vmo` (`kcore/src/aspace.rs:1161`) has a size in pages and nothing finer. Everything about it is under its family's `VMO` lock
  (`kernel/src/vmofam.rs:49`), interrupts off.
- `vmo_write` moves at most 64 KiB, all or nothing: bytes are staged under the caller's `AS`, then `write_step` (`aspace.rs:8391`) plans in
  slices and applies up to 17 pages in one hold.
- A refused call is made again from its original registers (`dispatch_and_retry`, `kernel/src/user/trap.rs:2285`). **A call that has moved
  bytes must never go through that**, or it writes twice. `pager_supply_call` (`kernel/src/user/calls.rs:1935`) runs its own loop and is the model.
- `VMO_RECORD_BYTES` and the kernel's stack-frame limit (KT13) are tested, so the record cannot simply grow.

## The change

1. **File record.** Add `file: Option<FBox<FileRec>>` to `Vmo`, made the first time a content size is set and charged with the object.
   `FileRec { content: u64, limit: u64, modified_ns: u64, append: AppendHold }`. `limit` is `u64::MAX` here; STR2 gives it meaning.
   A VMO without one behaves exactly as today.
2. **Content size calls.** `vmo_set_content_size(vmo, bytes)` needs RESIZE. Growing zeroes `[old, end of its page)` in the section that
   raises the size (at most one page), so nothing left by a mapping shows. The VMO topic of `object_get_info` gains `content_size` and
   `modified_ns`; a content change sets `modified_ns` in the section that already holds the lock.
3. **The stream object.** `stream_create(vmo, flags, seek, job) -> handle`, flags READ, WRITE, APPEND; READ and WRITE need the same right
   on `vmo`. It holds one VMO reference. Follow the read request (`ksys/src/aread.rs`, OD416) as the checklist for a new kind: `KObj`
   variant, rights mask, record bytes, destroy list, INFO topic, creation-policy bit, `kfuzz-gen`, `abi_conformance`, `libsys/symbols-v1.txt`,
   `syscall-tests.tsv`. Route it as `mem_route` does (`trap.rs:2549`): no hot path yet.
4. **Transfers.** `stream_readv(stream, args, size)` and `stream_writev(stream, args, size)` take a versioned record:
   `{ iov pointer, iov count (at most 1024), offset or u64::MAX for the seek offset }`. `stream_seek(stream, whence, offset)`;
   `stream_set_flags(stream, flags)` changes APPEND only. The call loops over chunks of at most 64 KiB. For each chunk:
   - copy from the user with no stream or VMO lock held;
   - resolve what the chunk needs (pages; grants in STR2) with nothing held;
   - in **one** family section recheck, write the bytes, mark pages, and move `content` and `modified_ns` together. Call `write_claim` (T384) here, per chunk;
   - open an interrupt window, then continue.
   - Growth on a RESERVE VMO commits the new pages in the same section, as `vmo_commit` does.
5. **Partial success.** Once a byte has moved, anything that stops the call (failure, interrupt, kill) ends it OK with the short count. With
   none moved, it answers the status. Record this in SYSCALLS.md beside `channel_read`'s exception.
6. **The append hold.** `AppendHold { holder, waiters, best waiting priority }` under the family lock, the waiters a FIFO of nodes on their own stacks.
   - **Who takes it:** every write with APPEND, and every other write whose range ends past `content` when it starts, positional or not. A write that begins inside and crosses the end takes it for the whole call. A write that stays inside never does.
   - It is kept for the whole call, so a large append is one piece. `vmo_set_content_size` never takes it, and the holder rereads `content` in each section.
   - **Nothing a caller controls may keep it.** Copy a chunk from the user *before* the hold is taken (the first) or with a lookup that does not sleep (later ones). If a later chunk's source page must come from a pager other than this file's, end the call with the short count. The waits made under the hold (this file's pages and grants) are not suspend points, as walks are not.
   - **Lending.** The holder runs at the best priority of those waiting, kept as one number in the hold and applied through the one donation edge of the *first* waiter. At a hand-over the new holder takes the recomputed best (a 64-bit mask of waiting priorities with a count each, so O(1)), not edges re-pointed one by one. `fence_join` is no model here: a fence's end wakes everyone.
   - Release wakes **the first waiter only**. A kill or an interrupt unlinks a waiter in O(1).
7. **The seek offset** lives in the stream. A call that uses it takes a second hold of the same shape on the stream, so two threads sharing a descriptor do not interleave. Positional calls do not take that one. **Order: the stream's hold, then the append hold**; nothing takes them the other way round.
8. **Size.** On a resizable VMO, growth past `pages` raises the size in the section that commits the new pages, as `vmo_set_size` does (`write_range` refuses past it today, `aspace.rs:8428`). On one that cannot be resized, the write is short at its end, and with nothing written answers OUT_OF_RANGE.

**Do not** reuse `Holder`: `supply_in` and `writeback_begin` refuse a held VMO (`aspace.rs:6299`, `5779`), and an appender waiting for the
server would deadlock it.

## Acceptance

- **Host, model** (`kcore/tests/stream_model.rs`, against a byte-vector reference): random creates, reads, writes, appends, seeks and size
  changes over two streams of one VMO; short reads at the end; a gap reads as zeros.
- **Host, loom/shuttle:** two appenders and a killed waiter: records never overlap, no wake is lost, one wake per release. Negative control:
  release wakes nobody.
- **Host, work count:** sections per call grow with bytes moved and no section copies more than 64 KiB, at 1 and 10,000 streams on one VMO.
- **Suite:** `two_processes_append_whole_records`, `a_stream_is_shared_by_dup_and_by_a_cloned_table`,
  `a_write_that_fails_midway_reports_what_it_wrote`, `a_killed_appender_lets_the_next_one_in`, `a_pwrite_past_the_end_does_not_split_an_append`, `an_appender_whose_source_page_never_comes_stops_nobody`, `a_low_holder_runs_at_the_third_waiters_priority`, `a_stream_write_obeys_the_code_creation_policy`.
- **Mutation checks:** skip the tail zeroing; take the hold per chunk and not per call.
- INVARIANTS: content size changes only under the family lock with the bytes it covers. Census boot. **Fable review.**
