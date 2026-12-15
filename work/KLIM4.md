---
id: KLIM4
kind: slice
title: "Images and stacks: programs streamed from their VMO with no size cap, Linux's 64 KiB header-table rule, no boot-image entry cap, an 8 MiB grow-down main stack, no MAX_STACK"
area: kernel
horizon: long
complexity: H
change_risk: H
epic: kernel-limits
blocked_by: []
refs: [KLIM0, OD406, OD407, OD192, OD42, S4-SPEC, S7-SPEC, SCHED-SMP-SPEC, KERNEL-V1-SPEC, docs/reference/CONCURRENCY.md]
---

**What.** OD407 (4) amends OD192, which says a touch never charges:
- **Program images** have no size of their own. The job's quota bounds them, and the ELF header table follows Linux's 64 KiB rule.
- **The boot image** has no entry cap.
- **The main stack** is 8 MiB reserved and grows down: a fault commits 16 pages at a time, and a refused commit ends the process, as
  Linux sends SIGSEGV when stack growth fails. This is the one kind of touch that charges.
- **Thread stacks** have no maximum beyond the stack arena and the quota.

## Today

**The shared parser, `kcore/src/elf.rs`.** It is used by the kernel's boot loader and by `rt::spawn`; no syscall takes an ELF
(SYSCALLS.md:46).
- `MAX_PHNUM = 16` (`:34`), checked at `:192` and `:470`.
- `MAX_IMAGE_BYTES = 64 MiB`, the sum of `memsz` (`:36`); over it is TooBig (`:261-263`).
- `MAX_PIE_SPAN = 128 MiB` (`:141`, `:235`).
- `MAX_NOTE_SEGMENT = 64 KiB` (`:419`, `:483`).
- The overlap check for a non-PIE program uses `abi::user::STACK_PAGES` (`:243-245`).
- The kernel's loader (`kernel/src/user/loader.rs:11-148`) loads only the built-in `INIT_ELF`. Its stack is an ordinary VMO of
  `STACK_PAGES` (`:128-130`).

**`rt/src/spawn.rs`.**
- `MAX_IMAGE = 4 MiB` (`:14`, checked `:143`), `MAX_SEGMENTS = 16` (`:15`, `:153`), `MAX_MAPPED = 16 MiB`, stack included (`:16`,
  `:156-162`), and a local `STACK_PAGES = 64` (`:18`).
- `read_image` copies the whole image into a heap `Vec` (`:371-394`).
- A PIE with relocations gets a heap copy of each segment (`:256-265`).
- The stack is an ordinary VMO, charged whole (`:293-304`).

**`proto/src/launch.rs:22`.** `MAX_IMAGE = 4 MiB`, checked at encode (`:70`) and decode (`:97`). The image travels as a VMO handle with
an offset and a length.

**Callers of `read_image`:**
- `init/src/bin/launcher.rs:147`
- `init/src/bin/init.rs:1115`
- `devmgr.rs:117,120`
- `volmgr.rs:220,223`
- `netsup.rs:60,63`
- `memfsd.rs:1039`
- `init/src/net_tests.rs`
- `request_ids_tests.rs:509`

**The boot image, `proto/src/bootimg.rs`.**
- `MAX_ENTRIES = 256` (`:13`), checked by `build` (`:67`) and `parse_prefix` (`:151-153`) with `TooMany`.
- The duplicate-name check is quadratic: `entries.iter().any(...)` for each entry (`:171`).
- Offsets and sizes are `u32` (`:21-22`, `:94-95`): a wire format, 4 GiB in all.
- Test: `proto/tests/wire.rs:294`.

**`abi/src/lib.rs`.**
- `user::STACK_PAGES = 64` (`:1531`). Its doc says "lazily committed", but the stack is charged whole (OD192).
- `ANYWHERE_STACK_GAP_PAGES = 256` (`:1542`) and the 32 GiB stack arena (`:1535-1545`).
- `spawn::DEFAULT_STACK = 256 KiB` (`:1553`).
- `spawn::MAX_STACK = 64 MiB` (`:1555`), checked at `ksys/src/thread.rs:648`, `libc/src/thread.rs:247` and `rt/src/heap.rs:220`.
- RESERVE VMOs end the process on a touch of a page that is not committed (`:486-488`).

**libc.** `MAIN_STACK_BYTES = 1 MiB` (`libc/src/thread.rs:30`), which libc maps itself, and `getrlimit(RLIMIT_STACK)` = 1 MiB
(`libc/src/compat.rs:2117`). Both are LLIM4's, not this ticket's.

## The design

### 1. The parser (`kcore/src/elf.rs`)

- `MAX_PHNUM` becomes Linux's rule: `e_phnum * e_phentsize <= 65536` (`load_elf_phdrs`). That is 1,170 headers of 56 bytes; the error
  stays `TooManySegments`.
- Delete `MAX_IMAGE_BYTES`. The sum of `memsz` is checked with `checked_add`. A sum past `abi::user::TOP` is `SegmentOutsideUser`, and
  the quota refuses at VMO creation.
- `MAX_PIE_SPAN` becomes "the span fits the ANYWHERE map arena" (`MAP_ARENA_BASE..STACK_ARENA_BASE`, `abi/src/lib.rs:1535-1538`).
  Larger is `SegmentOutsideUser`.
- Delete `MAX_NOTE_SEGMENT`. The note reader walks the note segment in place in the image slice, one note header at a time, and copies
  nothing.
- The overlap check reads `STACK_RESERVE_PAGES` (section 3).

### 2. `rt::spawn` streams from the image VMO

- `read_image` goes. The new entry point is `spawn_from_vmo(vmo, offset, len, …)`.
- It reads the ELF header and the program header table (at most 64 KiB) with `vmo_read`.
- For each `PT_LOAD`:
  - it makes the segment's VMO (`vmo_create_in(pages, job)`, charged as now, so the job's QUOTA refuses an image it cannot hold);
  - it copies the file bytes from VMO to VMO through one 32 KiB bounce buffer (`vmo_read`, then `vmo_write`), as `map_image` already
    writes from its heap buffer today.
- **A PIE's relocations** are applied to a segment VMO after its copy: map it read-write into the spawner (`process_map` on
  `process_self`), apply the relocations in place, then unmap. This replaces the heap copy at `:256-265`.
- Delete `MAX_IMAGE`, `MAX_SEGMENTS` (the parser's header-table rule covers it) and `MAX_MAPPED`.
- Every caller listed under Today moves to `spawn_from_vmo`.
  - `init.rs:21`, `sessiond.rs:21` and `authd.rs:36` read whole VMOs for other purposes and are left alone.
  - `init.rs`'s REPL path reads the boot image whole (`init.rs:20-33`). It is a test path, so leave it, but its comment "(it is small)"
    becomes "(the REPL's test images are small)".
- **`proto::launch`:** delete `MAX_IMAGE` and its checks. `image_len` is bounded by the VMO's size, which the launcher checks with
  `vmo_get_size`; a request past the VMO's end stays BAD_REQUEST. Update the wire golden `proto/tests/wire.rs:504`.

### 3. The main stack: 8 MiB reserved, growing down

**Layout constants.**
- New: `abi::user::STACK_RESERVE_PAGES = 2048` (8 MiB, Linux's default `RLIMIT_STACK`) and `abi::user::STACK_COMMIT_INITIAL = 64`
  (256 KiB).
- `STACK_PAGES` is deleted. Its users move to `STACK_RESERVE_PAGES` for layout:
  - `kcore/src/elf.rs:243`;
  - `kernel/src/user/mod.rs:20` and `kernel/src/user/loader.rs:88-148`;
  - `ksys/src/proc.rs:2345,2383`, the keep-away zone below `STACK_TOP`;
  - `rt/src/heap.rs:105`.

**The stack's VMO and mapping.**
- The kernel's loader and `rt::spawn` make the main stack a **RESERVE** VMO of 8 MiB.
- They commit its top 64 pages with `vmo_commit`, charged as today.
- They map it below `STACK_TOP` with a new mapping flag `abi::map_flags::GROWSDOWN` (the next free bit after `REPLACE = 16`, so 32).
- A PIE's stack-arena slot becomes `(2048 + 2) × 4096` bytes. The 32 GiB arena holds over 4,000 of them, so the arena's constants do
  not change.

**The fault.**
- A fault on a page that is not committed, inside a GROWSDOWN region, is handled where the fault path ends the process today on an
  uncommitted RESERVE page (`kcore/src/usercopy.rs:96`, and the matching `Fault` outcome in `kcore/src/aspace.rs`'s fault
  resolution).
- Instead of ending the process, it commits the **16-page batch** that holds the faulting page: aligned down to 16 pages, clipped to
  the region, and above the guard page at its bottom. It goes through the same commit path as `vmo_commit`, so the VMO's creating job
  is charged per page.
- On success the fault is retried as a normal fault.
- **Locking** (`docs/reference/CONCURRENCY.md`). The commit runs **inside the fault's own section**, with no lock dropped and none
  added. Today's fault (`page_fault_quiet` at `kernel/src/user/trap.rs:1307`, and the full fault path, which takes the same order)
  holds:
  - the process's `AS` lock;
  - then a memory session (`vmofam::Session::fault`): the family's `VMO` lock, the ledger's gate, and frame operations.

  `vmo_commit` takes the same `VMO` → ledger gate → frames in its own section, without `AS`. The fault already takes all of it after
  `AS`, so committing 16 pages there adds no new pair of classes to the order. The census classes on the path are `AS`, `VMO`, the
  ledger's gate and `FRAME`.

  Three things keep it short and free of waits:
  - **No lock for the charge.** It goes through the ledger's counters (OD313, J1).
  - **Bounded work.** It zeroes at most 16 pages, the same bound as filling 16 faults, and far below `MAX_COMMIT_PAGES`.
  - **No waiting.** A refusal is final at once (CONCURRENCY rule 4): no reclaim retry, no `help_after_refusal`, no wait for a drain.
    The fault lets its locks go and the thread ends the process with the stack-overflow kind.

  The **quiet path** (`page_fault_quiet`, no big kernel lock) does the commit too, since it holds the same locks. If the engineer finds
  it cannot (a frame size or stack budget of its own), it returns false for an uncommitted GROWSDOWN page, and the full path does the
  commit. Either way, no lock is dropped between the commit and the mapping, so no other thread can see the page committed and not
  mapped in this space.
- A refusal (QUOTA or NO_MEMORY) ends the process with the **stack-overflow** exception kind. If none exists, add
  `abi::exception::kind::STACK_OVERFLOW` as the next kind (a minor ABI bump), and give its exit code `-1000 - kind`.
- `process_map` with GROWSDOWN is INVALID_ARGS for a VMO that is not RESERVE.
- A kernel copy (`usercopy`) that touches an uncommitted page of a GROWSDOWN region gets the same commit, through the copy's own fault
  retry.

**The rest.**
- `ANYWHERE_STACK_GAP_PAGES` stays (Linux's `stack_guard_gap`). The gap is now measured below the 8 MiB reservation.
- **libc's side** (`MAIN_STACK_BYTES`, the stack switch, `RLIMIT_STACK`) is LLIM4. This ticket does only the kernel and `abi` side:
  `abi::user::STACK_RESERVE_PAGES` and the grow-down fault.

### 4. Thread stacks (`thread_spawn`)

- Delete `MAX_STACK`. A `stack_bytes` or `guard_bytes` above the arena's size (`STACK_ARENA_END - STACK_ARENA_BASE`) is NO_MEMORY, the
  answer for "no gap" (`ksys/src/thread.rs:720`). It is checked before `next_multiple_of`, so that cannot overflow.
- The charge (the stack is charged whole) is the quota's to refuse: QUOTA.
- `rt/src/heap.rs:220` uses the thread's own stack length, which rt records at spawn, instead of `MAX_STACK`.
- `libc/src/thread.rs:247` answers EINVAL only for a size above the arena.

### 5. The boot image (`proto/src/bootimg.rs`)

- Delete `MAX_ENTRIES` and `TooMany`.
- `count` is bounded by the bytes: each entry takes at least 11 bytes of table, so a `count` with `8 + 11·count > len` is `Truncated`
  before any allocation. `Vec::with_capacity(count)` follows only after that check.
- The duplicate check sorts the names, then compares neighbours: O(n log n), the same `DuplicateName`.
- `has_conflict` is checked the same way: if it is quadratic, it becomes a sort and a scan of neighbours.
- The `u32` offsets stay: a wire format, documented as "a boot image is at most 4 GiB".

## Acceptance check (written first)

**Host, `kcore/tests/elf_loader.rs`:**
- `a_1170_header_table_parses_and_1171_is_refused`: today 17 is refused.
- `a_1_gib_bss_parses`: today it is TooBig at 64 MiB.
- `a_pie_span_of_1_gib_parses`.

**Host, `kcore/tests/elf_note.rs`:** `a_large_note_segment_is_read_in_place`, a 1 MiB PT_NOTE. Today it is refused.

**Host, `proto/tests/wire.rs`:**
- An `image_len` of 2^33 encodes and decodes.
- `a_boot_image_of_5000_entries_parses`: today it is TooMany.
- A `count` that the length cannot hold is `Truncated` with no allocation.

**Suite:**
- `a_program_with_a_64_mib_data_segment_runs`. The large image is made at test time, so the boot image grows by only the helper's few
  KiB:
  - **The helper** is a new program, `init/src/bin/bigimage.rs`, in the boot image. It declares `static BIG: [u8; 64 MiB]` in a section
    `.bigdata`. Its own linker script gives `.bigdata` a `PT_LOAD` of its own, `NOLOAD`, so the segment has `p_filesz = 0` and
    `p_memsz = 64 MiB` and costs nothing in the image. `main` reads `BIG[64 MiB - 1]` with `read_volatile` and exits with that byte.
  - **The suite** reads the helper's ELF from the boot image into a new VMO of `helper_len + 64 MiB`:
    1. it appends 64 MiB whose last byte is `0xA5`, written in 32 KiB pieces with `vmo_write`;
    2. it patches the `.bigdata` program header: `p_offset` = the appended data's offset (page-aligned), `p_filesz` = 64 MiB;
    3. it asks the launcher to spawn from that VMO (the `Spawn` request takes an image VMO, an offset and a length).
  - **The check:** the child exits with `0xA5`. A segment left as bss would read 0.
  - Today the launcher answers TooBig, because the image is over 4 MiB.
- `the_main_stack_grows_to_8_mib`: recursion touches 7 MiB of stack, then exits 0. Today the process dies at 256 KiB.
- `stack_growth_past_the_quota_ends_the_process`: a child job with a page limit of 512 pages recurses until it ends with the
  stack-overflow kind, which its parent reads from the exit code.
- `thread_spawn_takes_a_128_mib_stack`: today the answer is INVALID_ARGS.

## Tests and documents to update in the same PR

- Tests:
  - `kcore/tests/elf_loader.rs:146-148, 262-271, 376-377, 644, 682`
  - `kcore/tests/elf_note.rs:227`
  - `kcore/tests/usercopy.rs:5, 87, 228-229`
  - `ksys/tests/spawn_calls.rs:306-307`
  - `ksys/tests/place_anywhere.rs:6, 109-111, 201-206`
  - `proto/tests/wire.rs:294, 504`
  - the suite's `image_footprint` (`:48191`, which uses `rt::spawn::STACK_PAGES`)
- SYSCALLS.md:
  - `:237-238` ("a user stack of 64 pages")
  - `thread_spawn` (`:1998`, and the `:347` row with `MAX_STACK`)
  - `process_map` (the GROWSDOWN flag)
  - the fault rules: a GROWSDOWN fault commits and charges, and a refusal ends the process with the stack-overflow kind
  - the exception kinds
- INVARIANTS: the commit rows (OD192 as amended: a GROWSDOWN fault is the one touch that charges).
- TEST-TOOLS.md.

## Review and gates

Fable review, in its own PR: it changes the fault path and OD192's rule. Lock census: **yes**, for the new commit path on a fault.
A checkpoint smoke follows the merge (KLIM0). Size: 1,000-1,500 lines.
