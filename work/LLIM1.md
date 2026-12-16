---
id: LLIM1
kind: slice
title: "libc-limits 1: the user heap has no ceiling of its own (large blocks as mappings the kernel places, a 16 GiB chunk range, bookkeeping per chunk)"
area: libc
horizon: long
complexity: H
change_risk: M
epic: libc-limits
blocked_by: []
refs: [LLIM0, OD406, OD408, OD72, OD192, OD280, OD372, HD2, T263, S4-SPEC, S7-SPEC]
---

**What.** Today `malloc` and Rust's allocator stop at 128 MiB whatever the job allows. After: blocks over 128 KiB (or aligned past a
page) are mappings of their own the kernel places, bounded by memory alone; blocks up to 128 KiB come from a 16 GiB chunk range (owner,
2026-12-15). A refusal of memory stays a null return, never a fault.

## Today

- `heapcore/src/lib.rs:31` `RANGE = 128 MiB`; `:33` `RANGE_PAGES`; `:35` `SLOTS = RANGE / CHUNK` (512).
- The storage sized by it, inline in the static `Central` (`heapcore/src/lib.rs:206-224`): `used: [u64; SLOTS]` (a bit per **page** of
  the range), `chunks: [u64; SLOTS / 64]`. Every reservation comes from the range: chunks (`reserve_chunk`, `:409`, the first word that
  is 0) **and large runs** (`reserve_run`, `:426`, a downward scan of page bits over the whole range). `kind()` (`:114-116`) refuses
  `size > RANGE` or `align > RANGE`: the 128 MiB ceiling `malloc` sees.
- `rt/src/heap.rs:24` `HEAP_BASE = 0x8_0000_0000`; `:27` `HEAP_LIMIT = heapcore::RANGE`; `pick_base` (`:101-115`) puts the range at a
  hashed page of `[HEAP_BASE, HEAP_BASE + 4 GiB)` (`:113` hard-codes `0x1_0000_0000 - HEAP_LIMIT`).
- `abi/src/lib.rs:1535-1538` `MAP_ARENA_BASE = 0x9_0000_0000`, documented as "above the runtime heap's range (128 MiB from
  0x8_0000_0000)"; SYSCALLS.md's ANYWHERE paragraph (`process_map`) says "above the runtime heap's range".
- The address space (Sv39, `abi/src/arch/riscv64.rs`): `[0x10000, ...)` fixed-address (`OS_PIE=0`) images only (every program is a
  static-PIE by default, `init/build.rs:453`); `[0x1_0000_0000, 0x9_0000_0000)` nothing the kernel places; the mapping arena
  `[0x9_0000_0000, 0x30_0000_0000)`; the stack arena `[0x30.., 0x38..)`; `[0x38_0000_0000, TOP)` only for fixed addresses a program
  names (T272).
- Failure is already graceful: `Env::map` (`rt/src/heap.rs:146-162`) is `vmo_create` (charged whole, OD192) then `process_map`; a
  refusal is `false`, `heapcore` returns 0, libc `malloc` sets ENOMEM (`libc/src/stdlib.rs:44-50`), Rust's `GlobalAlloc` returns null.
- Pinned by: `heapcore/tests/model.rs:112` (`map` asserts inside `[BASE, BASE + RANGE)`), `:253`, `:275-277` (`kind(RANGE + 1)` is
  None), `:505-530` `the_range_is_the_cap_and_all_of_it_comes_back` ("127 MiB of 128"); `scripts/s4e_shell_test.py:371-375` (hog gets
  120 to 128 MiB "of a 128 MiB heap"); `init/src/bin/hog.rs` doc comment.
- Fixed addresses inside the new window used by tests in their own process: `init/src/bin/crash.rs:496,520`
  (`0x1_0000_0000 + (i << 30)`), `:561,564-565` (`0x2_0000_0000`, `0x3_0000_0000`); `init/src/bin/suite.rs:21439` (an "unmapped entry"
  at `0x2_0000_0000`); `libc/tests/c/posix2.c:270-271` (`MAP_FIXED` at `0x6_0000_0000`). (`suite.rs:52021-52059` map into a child
  made by `process_create`, which has no heap: unchanged.)

## Design (OD408)

1. **Large runs leave the range.** A request of kind `Large` (over `MEDIUM_MAX` = 128 KiB, or `align > PAGE`) becomes a mapping of
   its own that the kernel places (ANYWHERE, MM7), as glibc's and musl's `mmap` threshold does: no range bookkeeping; a free is an unmap,
   or the one kept spare run as today (`keep_run`, `take_spare_run`). New `Env` method `map_anywhere(len, align) -> Option<usize>`,
   called outside the lock like `map`. In `rt`:
   - `align <= PAGE`: `vmo_create(len / 4096)`, `process_map_anywhere(me, vmo, 0, len, RW)`, close the VMO handle.
   - `align > PAGE`, exact, with no over-charge: map a **RESERVE** VMO (`vmo_flags::RESERVE`, charges no pages, OD192 (3)) of
     `len + align - PAGE` ANYWHERE as a placeholder; take the first aligned address inside it; `process_map` the real VMO there with
     `REPLACE` (T306, SYSCALLS "REPLACE"); `process_unmap_range` the placeholder's head and tail; close both VMO handles. Any refusal
     unmaps what was made and returns `None`.
   - `kind()` refuses only `size > isize::MAX` (Rust `Layout`'s bound) or `align > abi::user::TOP`; everything else is up to the job's
     page limit and the machine's commit: a refusal of `vmo_create` (QUOTA, NO_MEMORY) or of the placement (NO_MEMORY) is a null return.
   - `Central` loses `reserve_run`, the run half of `release`, and the page-level meaning of `used`.
2. **The chunk range** (small and medium blocks; `chunk_of(addr)` needs a fixed base) lies in the window nothing the kernel places can
   reach: new `abi::user::HEAP_WINDOW_BASE = 0x1_0000_0000` (in `abi/src/lib.rs` `mod user`) up to `MAP_ARENA_BASE` (32 GiB).
   `heapcore::RANGE` becomes the chunk range, **derived**: `(MAP_ARENA_BASE - HEAP_WINDOW_BASE) / 2` = 16 GiB; the other half is the
   slack the base is drawn in (HD2). `pick_base` keeps its hash (the independent draw is T263's T234 part) and draws a page in
   `[HEAP_WINDOW_BASE, MAP_ARENA_BASE - RANGE)`; a fixed-address program takes `HEAP_WINDOW_BASE` (it replaces `HEAP_BASE`, which goes).
   `HEAP_LIMIT` goes (no user outside `rt/src/heap.rs`). `heapcore` takes the base from `Env::base` and the length from the constant;
   nothing else in it knows the window.
3. **Bookkeeping per chunk, by longest free run** (scan review 2026-12-16: a chunk that has free pages but no run of `n` must never be
   visited). With runs gone the range needs bits per chunk slot, not per page: `SLOTS = RANGE / CHUNK` = 65,536. `Central` stays a
   `static` (`.bss`, about 52 KiB, against 4 KiB today):
   - `reserved: [u64; SLOTS / 64]` with a summary `[u64; SLOTS / 4096]` (bit `w`: word `w` is not all ones): the slot holds a chunk or is
     being mapped. `reserve_chunk` finds a free slot in at most 16 + 64 word reads.
   - `fits: [[u64; SLOTS / 64]; RUN_CLASSES]`, `RUN_CLASSES = 6`, each with its summary `[u64; SLOTS / 4096]` (bit `w`: word `w` is not
     zero): bit `s` of `fits[b]` is set while published chunk `s` has a free run of at least `2^b` pages (b = 0..5: 1, 2, 4, 8, 16, 32
     pages; the largest page run asked of a chunk is `MEDIUM_MAX / PAGE` = 32, a span at most 8). `fits[0]` is the old "open".
   - New `fn longest_run(mask: u64) -> u32` (pure: the length of the longest run of set bits, by `m &= m >> 1` until zero, at most 63
     steps on one word) and `fn set_fits(&mut self, slot, mask)`: computes `longest_run`, then sets bit `slot` in `fits[b]` for every
     `2^b <= longest` and clears it in the others, keeping each summary word in step (set when a word becomes non-zero, cleared when it
     becomes zero). `publish_chunk`, `take_pages` and `free_pages` call it after they write the chunk's mask; a chunk taken out
     (`free_pages` returning it) clears all six bits.
   - `take_pages(n)`: `b = ceil_log2(n)`; find the first set bit of `fits[b]` at or after the hint (the summary word from the hint's
     summary bit on, then wrapping once: at most 16 + 64 word reads), read that chunk's mask once and take the **first fit** of `n` in it
     (it exists: the chunk's longest run is at least `2^b >= n`). An empty `fits[b]` is `None` at once and `with_room` maps a new chunk;
     no chunk without a run of `n` is ever read. The hint stays (the slot that served last).
   `spare_chunk` stays. Everything is under the existing central lock (`rt::sync::Mutex`, never across a system call); no new lock and no
   lock-free reader; the bitmaps and summaries are written only under it and charged as `.bss` of the program's image. The `ThreadCache`
   path is untouched.
4. **A slot someone else holds.** A program may `MAP_FIXED` inside the window. `Env::map` returns the status instead of a bool. In
   `with_room` (`heapcore/src/lib.rs:571-582`) a chunk map refused with INVALID_ARGS (an overlap) marks the slot reserved for good (never
   released) and tries the next slot, once per allocation call; a second refusal in the same call is a null return. QUOTA or NO_MEMORY is
   a null return at once.
5. **Tests that used the window** move their fixed addresses above `STACK_ARENA_END` (the T272 range, the documented place for a
   fixed address a program knows is free): `crash.rs:496,520,561,564-565`, `suite.rs:21439`, `posix2.c:270-271` (on the Linux host
   `0x38_0000_0000 + x` is free too; the transcript prints no address).
6. Memory is charged as today: chunks and runs to the program's job when mapped (`vmo_create` with job 0); the bookkeeping in `.bss`.
   No ABI or wire change but the new `abi::user` constant.

## Acceptance check (written first)

1. Host, `heapcore/tests/model.rs` (the `Sim` is sparse, a `HashMap` per mapping, and has a `limit`); it gains `map_anywhere` (the
   `Sim` places anywhere outside the window, records a RESERVE placeholder as uncharged, and asserts the lock is not held):
   - `nothing_but_memory_is_the_cap` replaces `the_range_is_the_cap_and_all_of_it_comes_back`: with `limit` 1 GiB, 1 MiB blocks until
     refused: 1,024 less what the small requests' chunks hold (today 127: the range), all given back; then one 512 MiB block succeeds and
     comes back. Fails today at 127.
   - `small_blocks_fill_more_than_the_old_range`: 600 MiB of 4 KiB blocks (more than 512 chunks) with `limit` 1 GiB: succeeds, every block
     distinct and in `[base, base + RANGE)`, all returned. Fails today (512 slots).
   - `an_aligned_large_block_costs_its_size`: `align` 64 KiB, 2 MiB and 16 MiB on sizes from 3 pages to 40 MiB: the address is aligned and
     the charged bytes grow by exactly the size.
   - `a_foreign_mapping_in_the_window_is_stepped_over`: the `Sim` refuses (overlap) the first chunk slot asked for: the allocation
     succeeds at another slot; a second refusal in the same call is a null return.
   - `kind(isize::MAX as usize + 1, 8) == None`, `kind(RANGE + 1, 8) == Some(Large(_))`.
   - `a_fragmented_heap_reads_one_chunk_per_run` (step count, at two sizes): the `Sim` counts reads of chunk-base words (the masks).
     Fragment `K` chunks so each keeps only 16-page free runs (allocate 64 KiB blocks, free every other one), then make 1,000
     allocations of 128 KiB: at most 1 mask read per allocation, for `K` = 200 and for `K` = 2,000 (the counts equal). As first planned
     (skip an open chunk with no run) it reads about `K` per allocation; today, the same.
   - `longest_run` against a bit-by-bit reference on 100,000 seeded random masks, and `fits` checked against a recomputation from every
     chunk's mask after each step of the model's random schedule (a model invariant).
   - The model's invariants (no overlap, alignment, no write into a live block, the lock never held across `map`, `unmap`,
     `map_anywhere`) cover the new paths; `heapcore/tests/schedules.rs` (shuttle) adds the large path's map and unmap windows.
2. QEMU, suite (`init/src/bin/suite.rs`, the kernel shard, so the 4 GiB boot `make os-ktest-big` runs it too):
   `a_programs_heap_grows_to_its_jobs_limit`: make a job with page limit `P` and start `hog` in it with `rt::spawn`; hog prints
   `hog: refused at N MiB` and exits 7 (a null return; a fault would end it otherwise), with `N` within 8 MiB of `P` less hog's image,
   stack and tables (read from the job's JOB topic after it ends). `P` = 64 MiB; and `P` = 600 MiB when the root job's room (JOB topic)
   allows it, which it does at the 4 GiB boot: fails today (stops at about 127). Run twice; the second `N` equals the first.
3. QEMU, shell test: see "Tests and docs".

Mutation check (PR description): restore `kind()`'s `size > RANGE` refusal: `nothing_but_memory_is_the_cap` and the 600 MiB suite case
fail.

## Tests and docs to update in the same PR

- `heapcore/tests/model.rs`, `heapcore/tests/schedules.rs` (above); `init/src/bin/hog.rs` doc comment; the fixed addresses in Today.
- **`scripts/s4e_shell_test.py:371-375` (the hog step).** LLIM1 lands first and quota-defaults second (LLIM0's order). LLIM1 only
  widens the step to what still stops hog, the launcher's 136 MiB job: "the hog got N MiB": `120 <= N <= 136`, the two runs equal, the
  comment saying the job stops it now, not the heap. **quota-defaults, landing second, rewrites the step** for a program job with no
  limit of its own (its ticket says how).
- SYSCALLS.md ANYWHERE paragraph: "above the runtime heap's window (`abi::user::HEAP_WINDOW_BASE` to `MAP_ARENA_BASE`)"; the `abi` doc
  comments of `MAP_ARENA_BASE` and `HEAP_WINDOW_BASE`; the module docs of `heapcore` and `rt::heap`.
- TEST-TOOLS.md `ctest malloc` row: the model's new cases. No INVARIANTS.md change (userland).

## Review and gates

Default review. No lock census (no kernel locking). About 1,100 to 1,500 lines (heapcore ~520, its tests ~400, rt ~150, the rest small).
May share one feature PR with LLIM5 (`mapcore` and libc's `mmap` calls: no files in common with this one).
