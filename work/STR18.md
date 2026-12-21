---
id: STR18
kind: slice
title: "Kernel: every VMO has a content size, from its creation: the bytes it was made with (a child's, the exact length asked for), a plain number beside its pages; the file record is made when a stream, a view, a grant or a maker first needs it"
area: kernel
horizon: long
complexity: H
change_risk: H
epic: streams
blocked_by: [STR14, STR15, STR16, T390]
refs: [STR0, STR1, STR3, STR7, STR9, STR15, STR16, OD394, OD396, OD212, CONCURRENCY, INVARIANTS, SYSCALLS, KERNEL-V1-SPEC]
---

**Items 10 and 11 were added on 2026-12-21 (OD445)**, after the owner's answers below, from `docs/records/ipc-vmo-review-2026-12-21.md` (7.3 and R4). STR20 (a view becomes a
File) lands after this ticket, so build it with views.

**Why.** The owner does not want VMOs that "work one way and others another". Today "has a content size or not" is a kind of its own:

- `stream_create` and `vmo_create_view` answer BAD_STATE for a VMO without one;
- a read-only child can never have one;
- so memfsd copies every boot-image file it streams.

The evaluation, with the inventory of today's kinds, Fuchsia's model (checked) and the costs, is
`docs/records/vmo-content-size-uniform-2026-12-21.md`. This ticket is its section 3 (rules U1 to U7). STR19 then deletes the image copy.

File and line references are to a7f7312d on `epic/streams`. If a line has moved, find the named function.

## Today

- The content size lives in `FileRec.content` (`kcore/src/aspace/file.rs:16`), a heap record made by the **first**
  `vmo_set_content_size`, which "adopts what the VMO holds" and zeroes nothing (`set_content_size_step`, `file.rs:319-343`). Every
  `VMO_RECORD_BYTES` (4480, `kcore/src/job.rs:59-61`) already pays for that record, whether it is made or not.
- `file_check` (`file.rs:260-282`) refuses as "not a file" a DMA VMO (`kind != Plain`), a pager VMO without FILE, a LARGE VMO, a
  hidden node, a VMO with a pager above it and a RESERVE child, and a device VMO as `Device`. All of these are NOT_SUPPORTED
  (`ksys/src/stream.rs:24`). It refuses a read-only child as `ReadOnly`, which the stream read lets through (`file.rs:837-842`).
- "Is a FILE VMO" is `pager.is_some() && file.is_some()` (`Vmo::is_file_pager`, `kcore/src/aspace.rs:1427`).
- `vmo_create_child` refuses an unaligned length (`ksys/src/proc.rs:3537`).
- The info topic reports `pages * 4096` for a VMO with no content size (`ksys/src/info.rs:272-276`).
- **memfs relies on adoption.** A `/tmp` file is grown by `vmo_set_size` and written by `vmo_write` while it is served by messages, and
  gets its first content size at its first stream open (`attach_stream`, `memfs/src/store.rs:259-279`, `361-410`).

## The change

1. **The number on every VMO.** `Vmo` gains `content: u64`, `modified_ns: u64` and `content_gen: u64` (today's `FileRec::gen`). All
   three leave `FileRec`. The generation must move too: `vmo_set_content_size`'s own sliced gap zeroing reads it to see a shrink and
   regrowth between its sections (`gap_cleared`, `file.rs:447`), and a VMO with no record would otherwise have none. Every creation
   sets them in the section that makes the VMO:
   - `vmo_create(bytes)`: `bytes`. The hot path's `vmo_create_store` passes it: one store, no new branch.
   - `vmo_create_child(.., offset, bytes, ..)`: `bytes`. **`bytes` need not be page aligned** (drop the check at `proc.rs:3537`;
     `offset` stays aligned, `bytes` 0 stays INVALID_ARGS). The child has `ceil(bytes / 4096)` pages and is charged as today for them.
   - `pager_create_vmo`, with or without FILE: `bytes`.
   - `vmo_create_physical`, `vmo_create_dma_in`, a LARGE VMO: the length.
   - The kernel's own VMOs (`vmo_with_bytes`, `kernel/src/vmofam.rs:1637`): `bytes.len()`, so the boot image's content size is its
     length.
   - `process_clone_region`'s and every internal child: its length. A hidden node: its size.
   - `modified_ns` is the creation time: one read of the `time` CSR, no lock and no shared word.

   **Invariant (ST1, extended):** `content <= pages * 4096` on every VMO after every section.
2. **FILE is a flag.** `Vmo` gains a bit set by `pager_create_vmo` with FILE. `is_file_pager` reads it, and `file_end` (ST6) reads
   `self.content` when it is set. Nothing else about FILE changes.
3. **`vmo_set_content_size` needs RESIZE, as the spec's item 1 says, and passes the write gate of item 6**, since a growth writes zeros.
   The kinds that gate refuses stay NOT_SUPPORTED, now for what the memory cannot do rather than for a missing content size. They are a
   pager VMO without FILE, a LARGE VMO, a VMO with a pager above it, a RESERVE child, and a device or DMA VMO.
   - **No adoption.** Every growth zeroes from the old end (the spec's "Bytes between the old end and the new are zeros, in the last page
     too"), with today's sliced gap zeroing (`gap_cleared`, `ZERO_BUDGET`). The `new_file` branch of `set_content_size_step` goes.
   - Past the size: a RESIZABLE VMO grows (`file_room`, as today); any other VMO answers INVALID_ARGS, as today. A FILE VMO's size is `TOP`.
   - A read-only VMO stays ACCESS_DENIED (it has no RESIZE in any case). A cut of a FILE VMO is unchanged (STR3).
   - It makes no `FileRec`. It bumps `content_gen`, and raises `limit` if a granter exists, as today.
4. **`vmo_set_size` keeps its meaning.** It does not raise the content size. A shrink below it cuts it to the new size (`cut_content`),
   as today. This differs from Fuchsia's `zx_vmo_set_size` on purpose: memfs grows a streamed file's pages before it sets the length,
   and a reader must never see the page-rounded length in between (the record, section 3, U3).
5. **The file record is made when it is first needed.** One helper, `Vmos::file_rec_ensure(id)`, in the caller's section of the family:
   - if the record exists it does nothing;
   - otherwise it calls `reserve_file_note()` (STR7's room rule) and `new_file`, and stores the record;
   - NO_MEMORY changes nothing.

   It is called by `stream_create` (`stream_new`), `vmo_create_view` (`file_out_add`'s caller), `pager_attach_grants`
   (`ksys/src/pager.rs:2604`), FILE creation (`create_pager_file_in`, as today) and STR15's `vmo_create_maker` (merged before this ticket).
   - **No race:** each caller makes the record in a section of the family, which is exclusive, so two makers on two harts cannot both
     make one.
   - **Who pays:** the VMO's job, through `VMO_RECORD_BYTES`, as today (OD212). Each calling object is charged as now.
   - **The hold node (STR14, PR #1377; added 2026-12-21).** A file record carries a hold node of the donation graph, and STR14 makes it
     **outside** the family section: `pager_create_vmo` with FILE checks `has_file`, makes the node with `HoldNodes::make` before the
     section, passes it in, and retires it if it went unused (`FileAt::wants_node` where only the section can tell that the record is
     made). **Every caller above that may now make the record lazily** (`stream_create`, `vmo_create_view`, `pager_attach_grants`, FILE
     creation, `vmo_create_maker`) follows the same pattern: no node is made under the family lock.
   - **NO_MEMORY at any of those sites leaves nothing changed**: no record, no node left made (it is retired), no charge, no count.
6. **Streams on any VMO `vmo_read` can read.** `file_check` splits in two:
   - **The read gate** refuses only what `vmo_read` refuses: a device VMO, NOT_SUPPORTED (`read_step_into`, `kcore/src/aspace.rs:9531-9533`).
     A DMA VMO is readable.
   - **The write gate** keeps today's refusals: NOT_SUPPORTED for a device or DMA VMO, a pager VMO without FILE, a LARGE VMO, a VMO
     with a pager above it and a RESERVE child; ACCESS_DENIED for a read-only VMO.
   - `stream_create` with WRITE checks the write gate at creation. With READ only, it checks the read gate.
   - Its BAD_STATE "no content size" goes, and so do `vmo_create_view`'s and `pager_attach_grants`'s (which keeps BAD_STATE for "not
     resizable" and "a pager allows its growth already").
   - **For each kind the read gate newly admits** (a pager VMO without FILE, a VMO with a pager above it, a RESERVE child, a LARGE VMO,
     a DMA VMO),
     a suite test reads through a stream, including a read that waits for a page. If one cannot be made right here, that kind stays
     refused for READ with NOT_SUPPORTED, and SYSCALLS names it and why. That is a property of the memory, not a missing content size.
7. **The info topic** reports `Vmo.content` and `Vmo.modified_ns` for every VMO.
8. **The callers that relied on adoption move, in this PR** (as STR15 moves its callers):
   - **memfs keeps every file's content size equal to its length, from the VMO's creation.**
     - memfs makes a VMO in three places: `resize_pages`, `share` (`store.rs:247-249`) and `open_stream` (`:266-268`), each at
       `round_up(len).max(PAGE)`. `resize` returns early when the length does not change (`:334`).
     - So the trait's `Vmos::create` takes the length as well as the size and sets it as the content size. `resize_pages` calls
       `vmo_set_content_size(len)` after each change of length, for every file, not only streamed ones.
     - `attach_stream` sets no size. It claims with STR15's `vmo_create_maker`, which is why this ticket waits for STR15.
     - The trait's contract for `set_content_size` ("Only called for a VMO attach_stream was called for", `store.rs:202`) changes, and
       so does the fake's assert of it (`memfs/tests/common/mod.rs:146-150`).
   - memfs's own tail zeroing in `resize_pages` (`store.rs:404-409`) is then the kernel's for every file. Delete it.
   - The fake in `memfs/tests/common/mod.rs` follows the kernel's new rule: content from creation, no adoption, zeroing on growth.
   - The engineer greps `vmo_set_content_size` over `init/`, `daemons/`, `rt/`, `libc/`, `memfs/`, `fileserver/` and `kernel/`, and
     every suite helper that writes and then sizes, and lists in the PR each caller and why it is a shrink or keeps the size current.
     procd's (`procd.rs:601-616`) is a shrink: unchanged here (STR19 simplifies it).
9. **Docs in the PR.**
   - **SYSCALLS.md:**
     - `vmo_create`, `vmo_create_child` (unaligned `bytes`, and that an unaligned child shows its last page whole through a mapping and
       `vmo_read`, as an aligned child shows whole pages; a server that needs a byte-exact boundary pads, as the boot image does),
       `pager_create_vmo`, `vmo_set_content_size` (no adoption, the kinds), `stream_create` (the two gates), `vmo_create_view`,
       `pager_attach_grants`, the info topic, and the ABI version history.
   - **INVARIANTS:** ST1 (every VMO, `content <= pages * 4096`), ST5 (the record is made lazily; the counts start at 0 with it), ST6
     (FILE is a flag).
   - **No spec amendment.** KERNEL-V1-SPEC's amendment of 2026-12-20, item 1, says "A VMO may have a content size": under this ticket
     every VMO has one, which that text allows, and no VMO is left that "behaves as before" without one. The owner's reading is open
     question 2. If the owner reads item 1 as requiring VMOs without one, stop: the amendment is the owner's.

10. **`pager_grant` and `pager_revoke` have one meaning for every file** (the owner's answer 5; the text is the record's, section 10. It was missing from this list until
    2026-12-21).
    - `pager_grant(pager, vmo, offset, length) -> bytes granted`. A grant-limited file: the limit becomes `max(limit, offset + length)`, a gap is BAD_STATE as today, and the
      result is the new limit less the old. A trapped file: as today.
    - `pager_revoke(pager, vmo, offset, length) -> bytes taken back`. It always reads `length`. A grant-limited file: the range must reach the limit
      (`offset + length >= limit`, else INVALID_ARGS); the limit falls to `max(offset, content rounded up to a page)`, and the result is the old limit less the new. A trapped file: as today.
    - The VMO topic gains `limit`. memfsd reads it there, and its revoke at `TOP`, which only asked for the limit, goes. memfsd's grant code, the memfs fake and the STR2 and STR4 tests move in this PR.
11. **A stream write commits a RESERVE VMO's pages only if the file has a granter, or if the stream was made from a handle with COMMIT** (OD445).
    - Why: `reserve_ready` (`kcore/src/aspace/file.rs`) commits and charges the VMO's job for any stream with WRITE, and this ticket lets a stream be made over any VMO. A holder of
      WRITE on a RESERVE VMO could then spend its creator's quota, which COMMIT exists to stop (INVARIANTS V3).
    - With a granter, the write is inside the grant, since the grant gate runs before anything is charged. `/tmp` works as today, and clients never get COMMIT.
    - With none, the stream's record carries one bit, taken from the source handle at `stream_create`. A write over a page nobody has committed, on a stream without it, is
      BAD_STATE, as `vmo_write` answers; if bytes have moved, the write ends short. V3 gains the sentence.
    - STR20 narrows "has a granter" to a stream made from a File. Build it here as written.

## The antipatterns (STR0's list, as in NR0)

- *"no scan of a whole class of objects, and no unbounded list walked on a per-call path"*: every change is a store on one VMO; the
  record is made for one VMO.
- *"no global atomic written, and no single-instance lock taken, on a per-call or per-event path"*: the creation time is a CSR read.
  No new lock is taken anywhere; the record's allocation moves from one section of the family to others of the same family.
- *"no work, allocation or copy under a lock that grows with a size the caller chose"*: an unaligned child zeroes nothing at creation.
  A content growth zeroes in today's budgeted slices. The record's allocation is one fixed-size box, as today.
- *"no wake-all"*: no wake is added.
- *"no recursion over a structure a user shapes"*: none.
- **Not taken:** a `FileRec` allocated for every child (the intermediate option), which would put an allocation on every region of
  every `fork`.

## Acceptance

Write the tests first and watch each fail on today's code.

- **Host, model** (`kcore/tests/stream_model.rs`, `vmofamily_model.rs`, `pager_file_model.rs`): the reference gives every VMO a
  content size from creation.
  - Random creates (aligned and unaligned), children (unaligned lengths, read-only ones), `vmo_set_size`, `vmo_set_content_size` and
    stream writes.
  - After every step: `content <= pages * 4096`; a stream read equals the reference's bytes cut at `content`; a growth reads zeros
    from the old end, the first growth included; `is_file_pager` equals "made with FILE".
  - **Mutation checks:** (a) keep adoption for the first size: the model's "a growth reads zeros" fails; (b) let `vmo_set_size` raise
    the content: the model's length check fails.
- **Host** (`kcore/tests/record_bytes.rs`): measured with the number on the slot and the record made lazily. `VMO_RECORD_BYTES` is
  changed only by what the test measures, and the PR gives both figures.
- **Host** (`ksys/tests/vmo_calls.rs`, `create_calls.rs`, `grant_calls.rs`, `pager_calls.rs`, `info_calls.rs`):
  - `stream_create`, `vmo_create_view` and `pager_attach_grants` succeed on a fresh `vmo_create` VMO;
  - `stream_create` with WRITE on each write-gated kind is NOT_SUPPORTED, and a device VMO is NOT_SUPPORTED for READ;
  - `vmo_create_child` with an unaligned length succeeds and reports it;
  - a lazy record that cannot be allocated is NO_MEMORY with nothing made (extend `kcore/tests/stream_allocfail.rs`).
- **Loom/shuttle:** none new. No new concurrent interleaving: the record is made in one exclusive section, and STR7's settle is
  unchanged. `holders_loom.rs` still passes with the record made by the view's own call, and its negative controls still fail.
- **Suite (QEMU, one hart):**
  - `a_fresh_vmo_streams_its_bytes` (`vmo_create(5000)`, a stream reads 5,000 bytes and stops);
  - `a_read_only_child_of_exact_length_streams_its_file` (a child of 5,000 bytes of a larger VMO, with a handle without WRITE: a READ
    stream reads 5,000 bytes and then 0; a WRITE stream is ACCESS_DENIED);
  - `a_first_growth_of_the_content_reads_zeros`;
  - `a_tmp_file_grown_by_messages_then_streamed_reads_whole` (memfs's move: a file written by WRITE messages past its first page, then
    opened for a stream, reads every byte);
  - one test per kind the read gate admits (item 6);
  - `stream_calls_check_their_arguments` with BAD_STATE gone from `stream_create` and `vmo_create_view`.
  - The STR1 to STR9 stream tests and `abi_conformance` pass.
- **Items 10 and 11:**
  - Host (`grant_calls.rs`, `trap_calls.rs`): one table of grants and revokes run on a grant-limited and a trapped file answers bytes for both; a revoke that leaves a hole is INVALID_ARGS.
  - Suite: `a_stream_without_commit_cannot_commit_a_reserve_vmo` (a RESERVE VMO with no granter: BAD_STATE, and the creator's job is charged nothing; with COMMIT it
    writes; with a granter it writes inside the grant). It fails today. The `/tmp` tests pass unchanged.
- **The rows and the generators:** `docs/reference/syscall-tests.tsv` loses the BAD_STATE rows that no longer exist and gains the
  NOT_SUPPORTED ones; kfuzz-gen knows unaligned child lengths.
- **ABI by the written rule:** the content size of a fresh VMO, the end of adoption and the BAD_STATEs that go change meanings, so this
  is a **major bump**, the next major after the last one taken on the epic, unless the owner rules on open question 1. Every changed
  meaning exists only on `epic/streams`; against `main` (27.1) the one change is that `vmo_create_child` accepts an unaligned length.
  By the owner's reading (2026-12-21) the unaligned child alone would be a minor bump, since it is a relaxation (an argument that was
  refused is accepted); the other changed meanings keep this ticket a major.
- **Locking:** the record's allocation moves between sections of the same family lock, but **the census run is owed** (corrected
  2026-12-21): after STR14, making a record means making a hold node, and the callers that now make records lazily are new call paths
  of that make. Run one `make os-ktest-4` with `OS_CENSUS_OUT=<file>` and `scripts/lock_census.py check <file>` before the PR opens, as
  `TESTING.md` rule 4 says, and say so in the PR.
- **Review: Fable first** (kernel). Opus re-review of the fix diff only if the fixes touch the record's lazy making or the gates.
- **Runs, once each, after the last change:** a narrowed one-hart boot of the new and changed suite tests, and the host tests of
  `kcore`, `ksys` and `memfs`. No smoke and no soak: CI and the owner do.

## Overlap with other tickets

- **STR15** (explicit maker), **which must land first.** Today the maker is claimed by the first `vmo_set_content_size` of a non-view
  object, and only when a record exists (`kernel/src/user/stream.rs:1183-1185`; `file_claim`, `file.rs:1138-1148`). This ticket makes no
  record there. Without STR15's explicit claim, memfsd's `/tmp` files, procd's snapshots and the suite's STR7 tests
  (`init/src/stream_tests.rs:10-18`) would never get a maker, and NO_HOLDERS would never rise. With STR15 merged, its `vmo_create_maker`
  loses the error "BAD_STATE: the VMO has no content size" and makes the record with
  `file_rec_ensure`. Its boot-image row ("not claimable (no content size, no RESIZE)") reads "not claimable (no RESIZE)". This
  ticket merges `FileRec` and the pre-check onto STR15's.
- **STR16** (gap watermark), **which lands before this ticket** (the owner's order, 2026-12-21): `held` stays in `FileRec` (FILE VMOs make theirs at creation). Every read of
  `f.content` that STR16 added converts to `v.content`, and `is_file_pager` is the flag. The overlap is textual.
- **STR14** (hold nodes) and **T390** (the holder count of a snapshotted copy) land before this ticket too; merge the epic first.
- **STR10:** waits for this ticket, so fsd is written against this shape.
- **STR19:** deletes memfsd's image copy and simplifies procd on top of this.

## Owner's answers (2026-12-21)

The owner accepted every recommendation of this ticket and of the record.

1. **ABI: the written rule.** Each ticket that changes a meaning takes its own major (STR15 28.0, then STR16, then this ticket).
2. **The spec's "may":** permissive, no amendment.
3. **The record charge:** kept in every VMO's record charge, as today.
4. **`vmo_create(0)`:** stays INVALID_ARGS.
5. **`pager_grant` and `pager_revoke`: unify.** Folded into this ticket as item 10 (no separate "`pager_revoke` gets its own call" follow-up).

Nothing is open for the engineer.
