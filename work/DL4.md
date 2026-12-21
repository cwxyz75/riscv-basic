---
id: DL4
kind: slice
title: "Shared images for every program: files have an executable bit, the file protocol has an exec form of GetVmo, and rt::spawn maps text and rodata straight from the file's VMO while RELRO and data become private children that are relocated and sealed (fixes D21)"
area: fs
horizon: long
complexity: M
change_risk: M
epic: dynlink
blocked_by: [SGN0]
refs: [DL0, DL2, DL3, OD423, OD242, D21, S4-SPEC, MM8, MM9]
---

## Today (research of 2026-12-17)

**`rt::spawn::map_image_src`** (`rt/src/spawn.rs:375-480`) loads a program like this:
- it reserves the image span at a random base;
- for every PT_LOAD it makes a **new** VMO (`vmo_create_in`, :424), copies the file's bytes through a 32 KiB buffer (`copy_segment`, :484) and relocates in place (`relocate_in_place`, :505-535), by mapping the new VMO read-write into the spawner;
- it then maps the VMO with the segment's flags.

Nothing is shared between two instances. This is D21.

**VMO identity in the file servers:**
- memfsd keeps one read-only child per image file (`file_vmos`, `memfsd.rs:767-800`), and one shared VMO per `/tmp` file (`PagedStore::share`).
- fsd keeps one pager VMO per file (`kernel.vmos`, up to `CACHE_FILES` = 1024; `fsd.rs:72-79`, :835-844).
- Both narrow handles to read, map and optionally write, **never EXECUTE** (`FILE_VMO_RIGHTS`, `memfsd.rs:28-36`; `fsd.rs:91-99`).
- The file protocol has no EXECUTE connection right (`proto/src/file.rs:46-54`). S4-SPEC's `GetVmo` amendment (:435) gives read and map always, write per connection, and never commit or resize.

**Spawn paths:**
- `init` and the early services spawn from the whole boot-image VMO by offset (`rt::spawn::boot_entry`, :620+);
- the shell and the launcher spawn from memfsd's per-file child (`launcher.rs:310`).

## The change

1. **An executable bit on files.**
   - memfs and doofs keep a mode bit **x** per file (doofs in its inode record, memfs in the node).
   - Image files from the boot image are executable when the image's manifest says so: `proto::bootimg`'s entry flags, set by `kernel/build.rs` for `bin/*` and `lib/*`.
   - `chmod`'s x bit maps to it through libc, as it does on Linux.
2. **The file protocol's exec form.**
   - A connection right `EXECUTE` (granted and narrowed like the others) and a `GetVmo` flag `EXEC`.
   - With both, and with the file's x bit set, the server answers a **read-only handle with EXECUTE** (no WRITE, ever).
   - Without them the answer is today's.
   - memfsd's per-file child inherits EXECUTE from the boot-image VMO (DL3), and memfsd narrows to read, map and execute.
   - fsd's pager VMO has EXECUTE as made (`pager_create_vmo`). fsd narrows to read, map and execute for the exec form, and drops EXECUTE otherwise.
   - S4-SPEC's `GetVmo` amendment changes with it (drafted in DL0's spec document).
3. **`rt::spawn` maps, it doesn't copy.** For each segment of the program, from the file's executable VMO:
   - **Text (R-X) and plain rodata (R--):** `process_map` of the file's VMO itself at `base + vaddr`, read and execute or read-only. **No child, no copy.** Shared with every other process mapping that file.
   - **RELRO and data (RW-):** a **PRIVATE** child of the file's VMO, covering just that segment's pages. Map it read-write into the spawner, apply the RELR and RELA relocations, unmap it, then:
     - RELRO: `vmo_seal` it (DL3) and map it read-only into the new process;
     - data: map it read-write.
     - bss beyond the file's bytes is in the same child, zero-filled by the child's own semantics.
   - DL2 guarantees that nothing relocates text or plain rodata (`-z text`). The loader `debug_assert!`s that no relocation falls outside RELRO or data, and refuses the image if one does.
4. **Charging follows the owner's rule** with no special code:
   - the file's pages are charged to the file VMO's owner (the boot image to root, memfsd's or fsd's job for theirs);
   - a private child is charged to the new process's job: whole at creation, then exactly its owned frames once sealed (DL3).
5. **Boot.** `rt::spawn::boot_entry` maps from the boot-image VMO, which now carries EXECUTE, by offset in the same way, so `init`'s early spawns share too.
6. **Fallibility** (falloc): the spawner's staging is fixed-size, and every child, map and seal failure is NO_MEMORY with the half-made process torn down.

7. **A running program's file is not written (OD426), as on Linux.** The kernel counts both sides per file, `exec_out` and `write_out` (STR7), and changes them in the close itself. The shared handler (`fileserver`, STR8) reads them. It keeps no count of its own: it hears of a closed connection later, and a stream can outlive one.
   - Opening a file for writing, or cutting it, while `exec_out > 0` is refused with the new file status `TEXT_BUSY`: `ETXTBSY`.
   - The exec form of `GetVmo` is refused with `TEXT_BUSY` while `write_out > 0`.
   - Both checks are O(1) and made by the server's one thread, so the two cannot pass each other. The exec form answers a **File** with EXECUTE (STR20), which is counted from that moment, so there is no gap before the program is mapped.
   - `rename` and `unlink` are not refused: an installer writes a new file and renames it over the old.
   - Shared libraries are covered by the same rule, where Linux covers programs only: they are mapped the same way here.
8. **Streams.** A file VMO is as long as the largest file (STR3): the loader takes its length from the content size, and refuses an image whose segments pass it.

## Acceptance

- **Suite (OD426):** `a_running_programs_file_refuses_a_writer`, `a_file_open_for_writing_refuses_to_run`, `a_running_program_can_be_replaced_by_rename`, `the_file_can_be_written_when_the_last_instance_ends`, `a_program_written_closed_and_run_a_thousand_times_is_never_busy`.

- **Suite:**
  - `two_instances_of_a_program_share_their_text`: spawn the same program twice, and check through `object_get_info` on each process's mappings that text and rodata map the **same VMO** (same koid), while RELRO and data are distinct private children. Also check that the job's charge for the second instance excludes the shared pages.
  - `a_file_without_x_cannot_be_spawned`: the exec form is refused, and spawn reports it.
  - `a_relro_page_cannot_be_written`: a store to RELRO after start faults.
  - A rerun of D21's measurement (`spawnmany` on a 256 MiB boot) shows the per-instance cost falling to its private pages. Record the before and after in the PR.
- **Host:** the segment-plan function (which segments share, which are private, which get sealed) is pure, and is tested on the ELF corpus with DL2's layout.
- **Docs:** S4-SPEC's GetVmo once the amendment is approved; SYSCALLS for nothing new (DL3 owns `vmo_seal`); proto's file docs.

**2026-12-20 (OD433).** Runs after `streams`: the file servers' request handling is in `fileserver`, and handles to clients are views (STR7). A program start now reads little by request, so measure D22 again when this lands.

**2026-12-21 (OD445): two changes from the `streams` epic.**

- **Handles to clients are Files (STR20), not views and not VMOs.** Text and rodata map the File. RELRO and data are private copies of it, made with `file_copy`,
  which are Files too: item 3's relocate, seal and map works on them unchanged. Mapping either needs `MAY_WAIT` (STR21).
- **An open problem, to settle before this is built: the launcher must not wait for a client's pager.** Item 3 has the spawner map the private copy of the
  program's file into itself and store relocations there. For a launched program the spawner is the launcher, which has one thread and serves everyone, and the
  file is one the client chose. A touch of a page the file's pager has not supplied stops the launcher, and an interrupt does not end that wait. Today it
  waits for nobody: it reads with read requests (`rt/src/aread.rs`). STR21 will refuse the mapping without MAY_WAIT, and the launcher may not pass it for a
  client's handle. Ways to look at: relocate in the new process before its first instruction; or read the pages to be relocated by read request and write them
  into an ordinary VMO of the program's job (a copy of RELRO and data only, which are private in any case).
- **A second open problem: `fork` of a program loaded from the disk.** Its data segment is then a writable private copy of a disk file, and `fork` cannot snapshot memory that has a pager above it
  (STR20, item 9): it fails with ENOMEM. Today no program has such a segment, since the loader copies. The second way above solves this one too, since the data is then ordinary memory.
