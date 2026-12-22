---
id: STR20
kind: slice
title: "Kernel: a File is an object of its own. What a server gives a client of a VMO it runs, and any private copy of that, has the type File, not VMO: it is mapped, streamed, copied and read by request, and every vmo_ call on it is WRONG_TYPE"
area: kernel
horizon: long
complexity: M
change_risk: M
epic: streams
blocked_by: [STR7, STR15, STR16, STR18, T390]
refs: [STR0, STR7, STR9, STR15, STR17, STR18, STR21, OD396, OD445, S4-SPEC, KERNEL-V1-SPEC, INVARIANTS, SYSCALLS]
---

**The owner's decision** (2026-12-21, OD445): divide a VMO once, by **role**. What a holder may do depends today on a flag nobody can see: a
view (STR7) is an object of its own, is counted, is never the maker and needs grants the maker's handle does not, and yet it is a VMO by type.
It gets a type. **The aim is conceptual clarity: what a thing is called says how it behaves, without opening it to look.** Where this ticket leaves a choice open, take the
one that serves that. The reasons, and the splits that were turned down, are in `docs/records/ipc-vmo-review-2026-12-21.md`, section 8.

**The spec text is approved** (owner, 2026-12-21, OD447). This ticket's PR appends the amendment "a File is an object of its own" from `docs/records/spec-drafts-2026-12-21.md` to the end of the spec, word for word, with its approval paragraph. Nothing else in a spec changes.

Code references are to 25ff7c0c on `epic/streams`. If a line has moved, find the named function.

## The rules

1. **A VMO is memory.** Its holder reads, writes, maps and resizes it with the `vmo_` calls, as its rights allow.
2. **A File is what a file server lets others hold of a file's VMO.** (A shared page or a ring that a server hands out, such as `clockd`'s page or `blkd`'s ring, is plain memory and stays a VMO.) It can be mapped, streams and private copies can be made from it, and a read
   request can read it. No other call moves its bytes.
3. **A stream is one open description over a File or a VMO.** Unchanged.
4. **A private copy of a File is a File** (the owner, 2026-12-21). The pages nobody has written are still the server's: they change when the file does, and a touch of one can
   wait for the server. So it is not plain memory, and is not called that.
5. **The server keeps the VMO.** A client of a file server never receives it.

A File says "a file server runs this". It does not say "this waits": a `/tmp` file, a boot-image file and a `/proc` rendering are Files over
ordinary memory. STR21 is about waiting.

## Today

- `KObj::Vmo(VmoRef, u8)` with `vmo_obj::VIEW`, `EXEC` and `WRITE` (`kcore/src/ipc.rs:1084`). `vmo_create_view` is call 17.
- `vmo_write` through a view is a third way to dirty a file's page, with its own grant wait (`vmo_rw_view`, `ksys/src/vmo.rs`), beside a stream
  and a mapping.
- Production users of a server's file VMO: libc's `mmap` (`libc/src/fd.rs`, `conn(f.ch).get_vmo()`) and the shell's program start
  (`init/src/bin/sh.rs`, `file.get_vmo()`), whose image the launcher reads with read requests. `rt::direct` reads and writes fsd's VMO by
  handle; that is a plain duplicate, not a view, and STR11 deletes it.

## The change

1. **The object.** `KObj::File(FileObj)`: the `VmoRef` and the EXEC and WRITE bits a view has. Kind 20 (`abi::info::kind::FILE`). `vmo_obj::VIEW`,
   `EXEC` and `WRITE` go from the VMO's flags; `SERVER` and `NO_HOLDERS` stay, the maker's. The engine (`struct Vmo`, `FileRec`, the counts
   `outside`, `exec_out`, `write_out`) does not change.
2. **`file_create(vmo, rights, job) -> file`** replaces `vmo_create_view` and keeps its number, checks and charge. Rights a File may have: READ, WRITE,
   EXECUTE, MAP, INSPECT, DUPLICATE, TRANSFER. **Never COMMIT, RESIZE or WAIT**: asking for one is INVALID_ARGS.
   - **`vmo` is a VMO, not a File** (WRONG_TYPE). A client that wants another handle duplicates the one it has. So the maker's side makes every
     File, and the sentence in SYSCALLS and ST5 that STR17 found false ("it makes every view itself") becomes true.
3. **Calls that take a VMO or a File:** `process_map`, `stream_create`, `vmo_read_async`. Each does what it does for a view today, counts included.
   **`file_copy(file, offset, bytes, job, flags) -> file`** is new, and makes a private copy: what `vmo_create_child` with PRIVATE, and its flag WRITABLE, does for a view today, with the same
   charge, rights rule (`child_rights`, without COMMIT and RESIZE) and counts. The result is a File with the bit COPY.
   - **A copy is written through a mapping, and only there.** A stream with WRITE over a copy is NOT_SUPPORTED, whatever backs it. Today that depends on whether a pager is above it.
   - A copy can be copied, mapped, and read by request and by a READ stream. **It cannot be sealed** (OD446): `vmo_seal` of any File is WRONG_TYPE.
   - **`vmo_create_child` takes a VMO only.** Of a VMO with a pager, or with one above it, it is NOT_SUPPORTED: the server makes a File first. So **no handle of type VMO names memory with a pager above it**, and a
     private child of ordinary memory is a VMO as before.
   - **Why no `vmo_` call is missed on a copy** (read in the code): libc maps its copies and calls nothing else on them (`libc/src/compat.rs`, `map_file`'s children); its commits and
     decommits are of anonymous VMOs; `fork` clones the regions. DL4 makes none (OD446).
4. **Every other call that takes a VMO answers WRONG_TYPE for a File:** `vmo_read`, `vmo_write`, `vmo_commit`, `vmo_decommit`, `vmo_set_size`,
   `vmo_set_content_size`, `vmo_create_child`, `vmo_seal`, `vmo_create_maker`, the pager calls, `swap_attach` and `iodomain_map`. Use one resolver for "a VMO"
   (`ipc::vmo_of`, `vmo_flags_of`) and one for "a VMO or a File", and choose at each call. The PR lists every call and its choice.
   - Delete `vmo_rw_view`, its grant wait, and the `view` arguments that only it feeds. `stream_writev` and mapped stores keep theirs.
5. **A read request on a File ends at the content byte, whatever backs it.** Today only a FILE VMO does that (`file_room`, `ksys/src/aread.rs`), so a
   `/tmp` file and a disk file would answer differently. On a VMO handle a read request is as today.
   - **Until STR22, a File over a pager's VMO made without FILE ends at the VMO's size**, here and in the FILE topic. fsd makes such VMOs until STR10 and grows them with `vmo_set_size`
     (`daemons/src/bin/fsd.rs`, `resize`), which does not move the content size. Without this case a file that had grown would be read and mapped short.
6. **Info.** **The STREAM topic says which side a stream is on** (made from a File, so counted and bound by grants, or from a VMO). Topic FILE (11): `flags` (COPY; STR21 adds one), `content_size`, `modified_ns`, `outside`, `exec_out`, `write_out`. HANDLE_BASIC says kind 20. The VMO topic on a
   File is WRONG_TYPE. `rt::sys` gets one helper, "how many bytes does this VMO or File hold", for code that takes either: the launcher and
   `rt::spawn` (`rt/src/spawn.rs:26`, `:466`) and libc's `mmap` (`libc/src/compat.rs:882`).
7. **Callers.** memfsd's two and procd's one move to `file_create`. libc's `mmap` makes its private copies with `file_copy`. It, the shell, the launcher and `rt::spawn` accept a File or a
   VMO, because `rt::direct` holds fsd's VMO until STR11. **fsd's `GETVMO` answers a File from this ticket on** (one `file_create` for each request, as memfsd does now; STR10 makes it a lender),
   since a client can no longer make a private child of a pager's VMO. fsd's VMOs have a content size because STR18
   lands first. The answer to `OPEN` does not change here: STR17 changes it.
8. **Grants bind what is written through a File, not through a VMO.** A stream made from a VMO handle asks no grant: past the limit it raises the limit, as `vmo_write` and
   `vmo_set_content_size` on that handle do. KERNEL-V1-SPEC says so already (the amendment of 2026-12-20, item 5: the server's "own writes through the VMO handle it made need no grant and raise
   the limit with them"). Today only the dirty trap looks at which side a stream is on; the limit binds both (`grant_gate`, `kcore/src/aspace/file.rs`).
   - **It changes STR18's item 11 with it.** A stream write commits a RESERVE VMO's pages if the stream was made from a **File** of a VMO with a granter, or from a handle with COMMIT. "The file has a
     granter" is no longer enough: a VMO's own stream now passes the gate.
   - The STR2 tests that meet the limit through a stream made from the VMO make a File first. One new test covers the VMO's side.
   - **Two limits of STR18's gates this item must settle** (STR18 review, round 2). (a) A WRITE-only stream with `granted = true` commits every uncommitted RESERVE page below the limit, though [0, content) was never granted: it matches the behaviour before STR18 and INVARIANTS V3, and narrowing "had a granter" to a stream made from a File narrows it. (b) FILE pager VMOs are outside the RESIZE gate: their size is TOP, so `write_may_grow` never runs for them (STR3 behaviour, unchanged by STR18); the VMO handle of a FILE pager VMO may therefore be written past its end by a stream with no RESIZE, bounded by the server's grants. Say which is wanted (the owner), and whether a RESIZE+WRITE stream's self-attach limit is lifted with it.
9. **What may still differ between two Files.** Say these in SYSCALLS, beside `process_map`:
   - A touch past the end is a PAGER exception on a pager's file. On an ordinary one it reads zeros to the end of its pages. STR24 makes them one.
   - `fork` of a process with a **writable private mapping**: over a `/tmp` file it works; over a disk file it fails with ENOMEM, because a SNAPSHOT of memory with a pager above it is refused
     (`by_ceiling` in `libc/src/fork.rs`, `ChildMode::Snapshot` in `kcore/src/aspace.rs`). That is so today. STR23 removes the difference.
10. **Tests that make a private child of a pager's VMO.** `vmo_create_child` refuses one from this ticket on. Those in the suite, `init/src/bin/hello.rs`, `ksys/tests/` (`pager_calls`, `proc_calls`,
   `reclaim_calls`, `aread_calls`) and `kcore/tests/` make a File and copy it, or call the kernel's inner step if that is their subject. The PR maps each old test to its new form and loses none.

**ABI:** a major of its own, by the owner's rule. Every changed meaning exists only on `epic/streams`. Update `libsys/symbols-v1.txt`,
`syscall-tests.tsv`, kfuzz-gen, `create_calls` and `abi_conformance`.
**INVARIANTS:** ST5 and ST7 say File for view. **SYSCALLS:** `file_create`, the FILE topic, and each call of items 3 and 4.

**With other tickets.** STR15 lands first; its refusal of a view in `vmo_create_maker` becomes WRONG_TYPE here. STR18 lands
before too (item 7), so every VMO has a content size and `file_create` never answers BAD_STATE for want of one.

## The antipatterns (STR0's list)

No lock, wait, allocation, walk or wake is added. The new object holds the reference a view holds. A wait is removed (item 4). If a take of a lock
moves, run the census boot (`TESTING.md` rule 4).

## Acceptance

Write each first and watch it fail.

- **Suite:** `a_file_refuses_every_vmo_call`: a table of the calls of item 4, each WRONG_TYPE with nothing changed.
  `a_file_is_mapped_streamed_copied_and_read_by_request`. `a_file_cannot_be_made_from_a_file`.
  `a_file_never_carries_commit_resize_or_wait`. `a_private_copy_of_a_file_is_a_file`: a copy, and a copy of it, of a `/tmp` file and of a FILE one: kind 20, each `vmo_` call WRONG_TYPE, a
  mapped store stays private, a WRITE stream is refused alike. `a_vmo_never_has_a_pager_above_it`.
  `a_stream_made_from_the_vmo_raises_the_limit_and_asks_nobody`, and without COMMIT it commits no RESERVE page.
  `a_disk_file_that_grew_is_read_and_mapped_to_its_end`. `a_read_request_on_a_file_stops_at_its_last_byte`, on an ordinary file and on a FILE one.
- **Suite:** STR7's holder tests pass with Files. `a_vmo_write_through_a_view_waits_for_the_servers_grant` goes with the path it tests; a mapped store
  and a stream write that wait for a grant keep their tests.
- **Host:** `vmofamily_model` and `holders_loom` with Files, their negative controls still failing. A table test over `abi::nr` that every call taking a
  VMO handle has a row saying "VMO" or "VMO or File", so that a new call cannot forget to choose.
- **Mutation check:** let one call of item 4 accept a File: the table fails.
- One narrowed one-hart boot with the new and changed tests. **Fable review** (it changes authority).
