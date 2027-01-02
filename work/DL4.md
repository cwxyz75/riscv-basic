---
id: DL4
kind: slice
title: "Shared images for every program: files have an executable bit, the file protocol has an exec form of GetVmo, and rt::spawn maps text and rodata straight from the file's VMO while RELRO and data are copied into ordinary memory of the new process and relocated there (fixes D21)"
area: fs
horizon: long
complexity: M
change_risk: M
epic: shared-images
blocked_by: []
refs: [DL0, DL2, DL3, OD423, OD242, D21, S4-SPEC, MM8, MM9, OD454]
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
   - **RELRO and data (RW-): copied, as today, into ordinary VMOs of the new process's job** (OD446). Read from the file by read request, relocated there (RELR and RELA), and mapped into the new
     process. No private copy of the file is made, and the spawner never touches a page of the file. `svc::aload` already copies and relocates a piece at a time: keep it for these segments.
     - RELRO: mapped read-only from a duplicate narrowed to READ and MAP, and the writable handle is closed. No handle and no ceiling can then make it writable. No seal is needed.
     - data and bss: one VMO of the segment's memory size, the file's bytes at its start, mapped read-write.
     - **Why not private copies of the file:** a touch of one can wait on a pager the client controls, which would stop the launcher's one thread, and `fork` would depend on STR23. It costs little: busybox
       has 640 KiB to share and 28 KiB to copy, fsd 312 and 20, lua 472 and 24 (release builds, 2026-12-21).
     - **The cost, accepted:** a program with a large `.data` reads and pays for all of it at its start. Do not add a second path for it.
   - DL2 guarantees that nothing relocates text or plain rodata (`-z text`). The loader `debug_assert!`s that no relocation falls outside RELRO or data, and refuses the image if one does.
4. **Charging follows the owner's rule** with no special code:
   - the file's pages are charged to the file VMO's owner (the boot image to root, memfsd's or fsd's job for theirs);
   - RELRO and data are ordinary VMOs, charged whole to the new process's job when they are made.
5. **Boot.** `rt::spawn::boot_entry` maps from the boot-image VMO, which now carries EXECUTE, by offset in the same way, so `init`'s early spawns share too.
6. **Fallibility** (falloc): the spawner's staging is fixed-size, and every VMO, read and map failure is NO_MEMORY with the half-made process torn down.

7. **A running program's file is not written (OD426), as on Linux.** The kernel counts both sides per file, `exec_out` and `write_out` (STR7), and changes them in the close itself. The shared handler (`fileserver`, STR8) reads them. It keeps no count of its own: it hears of a closed connection later, and a stream can outlive one.
   - Opening a file for writing, or cutting it, while `exec_out > 0` is refused with the new file status `TEXT_BUSY`: `ETXTBSY`.
   - The exec form of `GetVmo` is refused with `TEXT_BUSY` while `write_out > 0`.
   - Both checks are O(1) and made by the server's one thread, so the two cannot pass each other. The exec form answers a **File** with EXECUTE (STR20), which is counted from that moment, so there is no gap before the program is mapped.
   - `rename` and `unlink` are not refused: an installer writes a new file and renames it over the old.
   - Shared libraries are covered by the same rule, where Linux covers programs only: they are mapped the same way here.
8. **Streams.** A file VMO is as long as the largest file (STR3): the loader takes its length from the content size, and refuses an image whose segments pass it.

## Acceptance

- **Suite (OD426):** `a_running_programs_file_refuses_a_writer`, `a_file_open_for_writing_refuses_to_run`, `a_running_program_can_be_replaced_by_rename`, `the_file_can_be_written_when_the_last_instance_ends`, `a_program_written_closed_and_run_over_and_over_is_never_busy`.
  (2027-01-02: the last was `a_program_written_closed_and_run_a_thousand_times_is_never_busy`: 2,000 program starts, 101 to 178 s of guest time in every boot that ran it, and the 4 GiB latency
  boot of PR #1742 ran past its 300 s. It is 100 rounds on each file server now.)

- **Suite:**
  - `two_instances_of_a_program_share_their_text`: spawn the same program twice, and check by the charges that text and rodata are shared: the second start charges its job for RELRO, data and its other private memory and for no page of text or rodata, and the charge of the file VMO's owner does not rise. **Do not compare koids** (OD454): the exec form makes a File for each request, so `process_map_info` shows two koids over one VMO.
  - `a_file_without_x_cannot_be_spawned`: the exec form is refused, and spawn reports it.
  - `a_relro_page_cannot_be_written`: a store to RELRO after start faults, and `process_protect` to writable is ACCESS_DENIED.
  - `a_start_from_a_silent_pager_stops_nobody`: a client gives the launcher a program whose pager never answers; another client's start goes on.
  - `a_program_loaded_from_the_disk_forks`.
  - A rerun of D21's measurement (`spawnmany` on a 256 MiB boot) shows the per-instance cost falling to its private pages. Record the before and after in the PR.
- **Host:** the segment-plan function (which segments share, which are copied, which end read-only) is pure, and is tested on the ELF corpus with DL2's layout.
- **Docs:** S4-SPEC's GetVmo once the amendment is approved; SYSCALLS for nothing new; proto's file docs.

**2026-12-20 (OD433).** Runs after `streams`: the file servers' request handling is in `fileserver`, and handles to clients are views (STR7). A program start now reads little by request, so measure D22 again when this lands.

**2026-12-21 (OD445, OD446).** Handles to clients are Files (STR20), not views and not VMOs. Text and rodata map the File, with `MAY_WAIT` (STR21): the launcher maps it into the *new* process and never touches it.
Items 3 and 4 were changed the same day, so that a start waits on no client and a program loaded from the disk can `fork`.
**The spec text is approved** (OD447): this ticket's PR appends the amendment "how a program's image is loaded" from
`docs/records/spec-drafts-2026-12-21.md` to KERNEL-V1-SPEC, word for word, with its approval paragraph.

**2026-12-31: the first piece is in (the owner: "Yes, first piece now").**
- **In:** items 3 and 5 for a sealed image, which today is the boot image: text and plain read-only data are mapped from it, so init's services and the
  suite's children share theirs (`svc::aload::shared_at`, `VmoSource`; the kernel seals the boot-image VMO). Test `two_instances_of_a_program_share_their_text`.
- **Left:** everything through a File (items 1, 2, 3 for files, 6 to 8), so whatever the shell and the launcher start is still copied; the spec amendment; RELRO's
  narrowed duplicate (item 3: a RELRO segment's ceiling still has write).
- **A limit to close with the File mappings:** a fault on shared text takes the family's lock only to find the frames and take references (one walk of the
  window; the entries go in after it). That is for a VMO with no parent, today the boot image. memfsd's per-file VMOs are children of it, so their pages
  are still looked up one by one up the chain, and their entries written under the lock, in one family shared by every program. About 30 lines: a
  read-only child with no pages of its own reads its parent's window at its offset (`window_lookup`), and `frozen` accepts it.
- **Look at this lock again with more harts, and when the File mappings bring every program to it** (figures: OD512): when four programs fault all their
  text at once on four harts, a take of the one family's lock is still found held about 45% of the time. No wall time is lost to it today.
- **D21 is not measured again:** `spawnmany` starts its children through the launcher from memfsd's File, which this piece does not change.

**2027-01-01: the owner's answers, and the plan (OD517).** Where the text above says otherwise, this holds.
- **The executable bit is information, not a check** (S4-SPEC, amendment of 2026-12-31). The right to run a file is EXECUTE on the connection, which goes with READ by
  default. Whoever has it can run the file, wherever the file is. So `a_file_without_x_cannot_be_spawned` is replaced by: a connection without EXECUTE
  cannot run a file it can read; a file without x runs when started below the C library; `execve` and `posix_spawn` of it answer `EACCES`.
- **Only the C library refuses an unmarked file**, in one function (`plan()` in `libc/src/spawn.rs` serves both calls; it returns early for bare names and
  `/bin/name`: cover that branch, or say why not). `ish` has no check. Kernel and file servers never read the bit. A `#!` script is read by its
  interpreter, so EXECUTE does not govern it.
- **`mprotect(PROT_WRITE)` on shared text stays refused**, and goes into LIBC-GAPS.
- **Slices:** A, a child's pages looked up a window at a time; B, the EXECUTE right and the exec form of `GetVmo`; C, `TEXT_BUSY`; D, spawn and launcher map from
  the File (not for writable files before C is in); E, every other starter, and the C library's check; F, D21 measured, the OD447 amendment, close
  DL4 and D21.
- **Slice A is in** (`epic/shared-images`): a read-only child that holds nothing of its own is looked up a window at a time and is frozen with its parent
  (`Vmos::shown_root`). Figures, OD512's again on a rig of its own (not committed: four processes, each touching 512 pages of one sealed VMO mapped read-only,
  ten rounds, QEMU on a host with a load of 13 to 17): through a read-only child at 4 harts, median per process 9.5-9.7 -> 4.7-4.8 ms and the family's lock
  found held at 98-99% -> 70-71% of takes, which is what the parent itself gives (4.4-5.5 before, 4.7-4.8 after; 61-72%); 1 hart 3.3-3.8 -> 2.1 ms; 2 harts
  too noisy to compare (medians 5 to 25 ms). 200 spawns by 4 threads after: 1.5-1.7 s at 4 harts (1.3 before; the boot image's path, which this hardly touches).
- **Slice B:** `rights::ALL` goes from 31 to 63. `account_same_rights` (`rt/src/fs.rs`) asks for the rights held, not a list of probe bits (not checked whether the
  request can say that; otherwise a protocol change). Places found by grep, to check again:
  - follow by themselves: `fileserver` Open and Clone, fsd's account mask, registryd's views, sessiond's account roots, netsup, `sh.rs` `PROGRAM_RIGHTS`, read-write
    volumes and grants;
  - must add it: sessiond's `sh_fs` and its `/tmp` connection; in `sh.rs` the `Accts::share` fallback, `CWD_WRITE`, `tmp_conn`, `mem_conn` and cwd, read-only
    volume mounts, read-only confine grants, `vol_conn`'s fallback mask, `cd`; in libc `fd.rs` (about lines 394, 978, 1206, 1303, 2052) and `bundle.rs`'s `f.rights()`;
  - stay without: `/proc`, `/dev`, `/run`, `list_dir`, `remove_tree`, the session's sync, volmgr, the opens of clockd, rng and net, libc `fd.rs` about 2972.
- "Read but not run" in a grant waits for the namespace work.
- **Order of the epics (owner):** this one first, as `epic/shared-images`, then `one-table` (OT0); CLK1 beside either. DL6 to DL9 are placed after it.

**Slice B is written** (PR #1727).
- **S4-SPEC and the wire**: section 7's `Account` has no flags, and now takes `SAME_RIGHTS`
  (`proto::file::account`; any other flag is `BAD_REQUEST`, where flags were ignored), which the ticket foresaw; and the exec form of `GetVmo`
  can answer `QUOTA`, since each File it makes is charged to the asking account. Done: the amendment of 2027-01-01, approved by the owner.
- **For slice E:** only a directory opened with `O_DIRECTORY`, and the working directory, ask for EXECUTE in the C library, and a file opened for
  reading does not: `fexecve` and `execveat` of a descriptor open the file again by its path with EXECUTE, or `open` asks for it.


**Slice C is written.** `TEXT_BUSY` (-124, `ETXTBSY`) is answered by the shared handler from the kernel's `exec_out` and `write_out` (INVARIANTS FC2).
An `OPEN_NODE` open (`chmod`) is given no data handle, so that it is no writer.
- **For slice D:** the five OD426 tests stand an executable mapping of the exec File in for a running program. Once programs are mapped from
  Files, start real ones in them, and check that an instance that has exited (the wait has answered) no longer counts. A starter must open the program
  without WRITE: a connection with WRITE is itself a writer, and its exec form is refused.
- **For the owner, S4-SPEC is behind the code** (the spec is not touched): its sixth amendment of 2026-12-20, item 1, refuses an `Open` with WRITE of a running file. An `OPEN` with
  `OPEN_NODE` is not refused (without `TRUNCATE`), so that `chmod` of a running program works; such a connection is given no data handle. Done: the second amendment of 2027-01-01, approved by the owner.
- **The kernel counts a region mapped through a File by its ceiling**, so that `process_protect` cannot add a writer or an executor after the server has looked (Q-EXEC-PIN: who may pin).

**Slice D is written.** `rt::spawn::Load` (the launcher's loader) maps text and plain rodata from a File of the exec form (`svc::aload::usable`,
`segment_plan`); every loader maps a segment that ends neither writable nor executable from a handle without WRITE. The OD426 tests start real programs. An
instance that ended no longer counts once its wait has answered: checked by them, no kernel change.
- **A File is mapped from only if all its text can be** (`Backing::held`): a File's bytes are kept unchanged by its executable mappings alone, so an image
  whose text had to be copied has its rodata copied too.
- **"Nobody can write it while it runs" is the file server's promise.** A client can make a File of the same shape over memory it still writes, and then it
  can change its child's text after the start, though the launcher's caller is given no MAP_INTO. A later design must not rely on "the caller cannot alter
  the child" (the launcher adding handles of its own, per-job namespaces).
- **Only `Load` takes a File.** The one-shot `spawn_*` calls read with `vmo_read`, which a File does not take. **For slice E:** a starter that has a File
  uses `Load` or the launcher.


**Slice E is written.**
- **The one other starter of a file is the shell** (`sh.rs`: ish's commands, and `posix_spawn`, `execve` and `vfork` through its spawn service): it opens `bin/<name>` with
  EXECUTE and no WRITE and gives the launcher the exec File. `init`, the session, the supervisors and `initdemo` start entries of the sealed boot image, which is
  no File and is mapped already. No caller of a one-shot `spawn_*` holds a File. (**Wrong for the session and `initdemo`**, which copied the entry into memory
  first and shared nothing: see slice F.)
- **`rt::spawn::Load` refuses a File without EXECUTE** (ACCESS_DENIED), whoever made the File (a client's own over its pager's VMO too), so a connection without it cannot run what it can read. Bytes copied into a holder's own
  VMO still run: the launcher cannot tell them from any other memory.
- **`plan()` asks for the x bit of a path only** (the script and interpreters that are paths). The bare-name and `/bin/name` branch does not: `/bin` is the boot
  image's, read-only, every program shown as 0755, so there is nothing unmarked to find there. A later change that makes `/bin` writable, or adds a second
  directory of programs, must ask there too.
- **No `fexecve` or `execveat` exists** in the C library, so there is no descriptor without EXECUTE to run from.
- **For slice F:** a program of `/bin` costs no exec File of its own (a duplicate of the image lender), so D21's per-instance figure has none. A program the shell
  started from a file someone made in memfsd would be charged a File per start (`EXEC_FILE_COST`) to the shell's account; nothing can make one in `/bin` today.

**Slice F, 2027-01-01: D21 is measured and closed; DL4 stays open for the OD447 amendment.**
- **D21, measured again** (the item is closed, so the figures are here). QEMU, one hart, 256 MiB, the interactive image (debug build), a scratch
  script that boots the shell, reads `/proc/meminfo`, starts `ctest spawnmany N 3600` (its children are `busybox sleep`, started by the shell through the
  launcher from the program's File) and reads it again. Before is `main` at 0af04f9ea (the text of a program started from a File is copied), after is
  `epic/shared-images` at 161160aa6.

  | per live `busybox sleep` | before (N = 25) | after (N = 25) | after (N = 70) |
  |---|---|---|---|
  | free memory taken | 2,793 kB | 1,085 kB | 1,057 kB |
  | `Committed_AS` added | 2,528 kB | 847 kB | 728 kB |

  - The committed cost fell by 1,681 kB a child. busybox's text and plain read-only data in this build are 339 + 52 = 391 pages (1,564 kB): the fall
    covers all of them (the other 117 kB is not explained). The per-child figures are averages that include what `ctest` and the shell took once. Each child still has its RELRO (21 pages) and data and bss (14), the first 64 pages of stack, and heap, page tables and kernel
    records (the rest of the 728 to 847 kB, not broken down).
  - **How many fit:** before, `spawn 35 of 100 refused: errno 12` (34 children). After, 70 of 70 started. With 100 asked, both machines were left
    too full to run `ps` and the script ended on its deadline, so the largest number after is not measured.
  - D21's figures of 2026-12-16 (1,655 kB a child, 95 children) are not comparable: the image and the build have changed since (every program is
    PIC, DL2).
- **D22, measured again** (asked for on 2026-12-20): `scripts/spawn_bench.py`, 100 `xargs` spawns, one hart, interleaved, three runs each twice: `main`
  at 0af04f9ea 16.8-18.0 s, the epic at 161160aa6 8.2-8.4 s.
- **Built now: what the session manager starts.** `daemons/src/session.rs` started its services (memfsd, the launcher, devd, procd, consoled, devmgr,
  registryd, the shell and the rest) and `authd` from a copy of the boot image in its heap, and a program loaded from bytes in memory is copied whole.
  They are now started from the image's VMO (`ImageRef`, with `spawn_gated_exact` for the shell; `spawn_in_gated` of a slice is gone). Suite
  `a_sessions_services_share_their_text`: before, a session held 2,992 pages from the boot image and 3,129 from an unsealed copy of it (577 shareable in the
  shell, memfsd and launcher alone); after, the difference is at least those 577. One boot at four harts saw it fail, one saw it pass with
  `a_login_refused_for_memory_leaves_sessiond_running` (the passing boot printed no figures). The test reads the sessions' job, so it does not see
  `authd`, which is charged to `sessiond`'s own; and it would not notice one small service alone going back to a copy. The count is read at the first
  prompt, while `volmgr`'s servers may still be starting: if it ever fails by a little, that is the first thing to look at. **Left as it is:** `initdemo`'s own three starts of `launcher`, `memfsd` and `consoled` from
  heap bytes (the `repl` build's test aid, not in the boot image).
- **Item 1, one part replaced:** the x bit of a boot-image file is not a flag of `proto::bootimg`'s entries set by `kernel/build.rs`. memfsd derives the
  mode from the path (`/bin` is 0755, the rest 0644). The bit is information (OD517), and the image has no `lib/` file today; whoever adds one (DL7)
  decides what mode it shows.
- **Acceptance, checked at 161160aa6:** host `cargo test -p svc --test aload` (19) and `-p fileserver --test text_busy` (5) pass. One boot at four harts of
  a suite built with `OS_SUITE_ONLY` passed all eleven: the five of OD426, `two_instances_of_a_program_share_their_text`,
  `a_relro_page_cannot_be_written`, `a_start_from_a_silent_pager_stops_nobody`, `a_program_loaded_from_the_disk_forks`,
  `a_connection_without_execute_cannot_run_what_it_reads` and `execve_and_posix_spawn_of_a_file_without_x_are_eacces` (the last two stand for
  `a_file_without_x_cannot_be_spawned`, OD517). S4-SPEC and proto's file docs are written; the `mprotect` refusal is in LIBC-GAPS.
- **Left, waiting for the owner's review:** the amendment "how a program's image is loaded" (OD447, the sixth in
  `docs/records/spec-drafts-2026-12-21.md`) is **not** appended to KERNEL-V1-SPEC: the owner asked on 2026-12-31 that spec changes wait. Until then the
  amendment of 2026-12-17 (third) still says the relocated and writable segments are private children, which is not what is built.
- **Where that draft and the code differ, to settle before it is appended** (the draft is approved word for word, so a change needs the owner):
  1. Item 2 says whoever loads a program for another reads it with read requests. The launcher does (`rt::spawn::Load`). The one-shot `spawn_*`
     calls (`init`, the supervisors, the session) also start programs for others and read with `vmo_read`, from the sealed boot image only, which no
     client can stall. No loader touches a mapping of the program's file (it does map the new RELRO and data VMOs to relocate them).
  2. Item 1 matches for RELRO and data: ordinary VMOs of the job. RELRO, and plain read-only data that had to be copied, are mapped from a handle
     narrowed to READ and MAP. Text that had to be copied is mapped from the full handle, so its ceiling keeps write; the draft does not cover that case.
  3. Neither the draft nor the text it leaves in place says when text is copied after all: an image in a VMO that is neither sealed (WRITE and
     SHRINK) nor a File with EXECUTE and no WRITE is copied whole, as is a File whose text cannot all be mapped. The 2026-12-17 (third) sentence
     "read-only segments are mapped from its file's VMO and charged once" reads as if that were always so. Also copied: a load from bytes in memory, a
     handle without MAP or DUPLICATE, a segment not wholly inside the file on whole pages (`shared_at`: `memsz` over `filesz`, an image not page aligned
     in its VMO), and text through a handle without EXECUTE. Neither does it say that `Load` refuses a File without EXECUTE (ACCESS_DENIED).
  4. Nor does it say that a File's bytes do not change while it runs on the file server's word (`TEXT_BUSY`), not the kernel's (slice D above).
