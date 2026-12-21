---
id: STR24
kind: slice
title: "Kernel: a file can always be cut, on /tmp as on the disk. A program that maps a File and touches what was cut off gets the same fault on both, and no mapping or private copy can stop a truncate"
area: kernel
horizon: long
complexity: M
change_risk: H
epic: streams
blocked_by: [STR10, STR17, STR18, STR20, STR21, STR23]
refs: [STR0, STR3, STR9, STR16, STR20, STR21, STR23, OD234, OD243, OD449, KERNEL-V1-SPEC, INVARIANTS, SYSCALLS, FILE-STATUS]
---

**The owner's decision** (2026-12-21, OD449, answering D25). There are two rules for a shrink under somebody else's mapping, and **the type says which applies**:

- **A VMO:** the owner is refused. Plain memory is not pulled out from under a program that was handed it (V4, unchanged).
- **A File:** the cut always works. A program that mapped the part that is gone faults if it touches it. It asked for a mapping that may do that (`MAY_WAIT`, STR21).

**The spec text is approved** (owner, 2026-12-21, OD450). This ticket's PR appends the amendment in `docs/records/spec-drafts-2026-12-21-cuts.md` to the end of KERNEL-V1-SPEC, word for word, with its approval paragraph. Nothing else in a spec changes.

**Order and settled questions (the owner, 2026-12-21).**
- **Blockers:** STR18, STR20 and STR21, and also STR10, STR17 and STR23. It waits for STR10: no part of it lands earlier.
- **"A file's VMO"** (the approved text's item 1) means **any VMO a File has been made from** (`file_create`), whether or not it has a maker. So
  the text covers a `file_create` over a VMO with no maker, and item 1 below reads that way: the engineer says in the PR how the kernel knows a
  File was made from a VMO (a fact set once, at `file_create`, and never cleared).
- **ABI: a major bump.** A touch past the end of a `/tmp` file changes meaning (zeros, now a PAGER exception), and a truncate that answered
  BAD_STATE (EBUSY in libc) now works: a changed meaning of something that worked is major, by the owner's reading.

## Today

- **A disk file:** `vmo_set_content_size` cuts a FILE VMO with mappings and private copies in place (`cut_begin`, `kcore/src/aspace/file.rs`; STR3).
- **A `/tmp` file:** memfs cuts with `vmo_set_size` and `vmo_decommit` (`resize_pages`, `memfs/src/store.rs`), which the kernel refuses with BAD_STATE while a process of another job maps the tail (V4) or, for the size, while a
  private child exists (OD243). memfsd answers that status, and libc says EBUSY. The suite pins it: `a_truncate_under_another_jobs_mapping_is_refused`.
- So any program that can map a `/tmp` file can stop every other program from truncating it. On Linux, and on our disk, the truncate works.
- **Past the end:** a touch is a PAGER exception on a disk file. On `/tmp` it reads zeros to the end of the VMO's pages, and is a plain page fault after them.

## The change

1. **One cut.** `vmo_set_content_size` to a smaller size, on a file's VMO (any VMO a File has been made from, with or without a maker; the owner, 2026-12-21), does what it does for a FILE VMO, whatever backs it: the length moves first, then the pages past it go in slices with every
   mapping of them, and private copies keep the pages they own. For an ordinary VMO the dropped pages go back as `vmo_decommit` gives them back (a RESERVE one's charge with them). The VMO's size in pages does not move.
   - **V4 still binds a mapping of the VMO itself** by a stranger, as opposed to one made through a File: BAD_STATE, nothing changed. Mappings already carry the difference (`MapRef::VIEWED`), so the strangers' check passes over those
     made through a File. No server hands its VMO out, so this look normally finds nothing.
   - `vmo_set_size` and `vmo_decommit` do not change.
2. **One end.** A touch, through a mapping of a File or of a private copy of one, of a page at or past the file's last page that holds content is a **PAGER exception with cause INVALID_ARGS**, whatever backs the file (`PastEnd`). A page
   a private copy owns stays its own. A mapping of the VMO itself is as before. This removes STR20's first listed difference between two Files (its item 9).
   - `found_past_end` judges by the pager's node. For an ordinary file it must judge by the file's node: settle how a climb notes it without a second climb, and say in the PR what it costs a fault on memory that is no file's (it must be
     nothing but a test already made).
3. **memfs.** `resize_pages` cuts with the content size alone: no `vmo_set_size`, no decommit, no zeroing of its own. `StoreError::Busy`, `Error::Busy` and memfsd's use of BAD_STATE for it go, with FILE-STATUS's paragraph and libc's EBUSY for a
   truncate. memfsd takes back the unused grant after the cut, as it does now.
4. **A later growth reads zeros** over everything cut (ST1), in the last page too, whatever a mapping stored there.

**With STR16:** it changes `cut_begin` for FILE VMOs (the watermark). The second to land keeps both. **With STR23:** a cut goes through hidden nodes; its tests run on `/tmp` as well.

## The antipatterns

The drop is sliced, with a preemption point between slices, as a FILE's is. The look for strangers is the bounded one that exists. No new lock or wait. A cut holds the VMO as a range call does (NR2). If a take moves, run the census boot.

## Acceptance

Write each first and watch it fail.

- **Suite:** `a_file_mapped_by_another_job_can_be_truncated`, on `/tmp` and on the disk with one body: a shared mapping and a private one in a process of another job. The truncate works. A touch of a page that is gone is the same exception
  on both, a page inside still reads, the private copy keeps the page it wrote, and a growth afterwards reads zeros. It replaces `a_truncate_under_another_jobs_mapping_is_refused`.
  `a_touch_past_the_end_of_a_file_is_one_fault_everywhere`: `/tmp`, the disk, a boot-image file, a `/proc` rendering. `a_vmo_mapped_by_a_stranger_still_cannot_be_shrunk`: V4 for the type it is for.
- **Host:** the cut, grant and family models run with ordinary files and FILE ones, against one reference: bytes, charges and holders agree after every step. `memfs`'s tests lose Busy.
  **Mutation checks:** skip the strangers' look for a mapping of the VMO itself; judge the end by the VMO's pages.
- **C, against the host:** `ftruncate` under a `MAP_SHARED` mapping in another process. The signal is SIGBUS once SGN3 lands; until then, the exit the PAGER exception gives.
- One narrowed one-hart boot, and the four-hart one. **Fable review**: it relaxes V4 for Files.
