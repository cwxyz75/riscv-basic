---
id: LLIM4
kind: slice
title: "libc-limits 4: main on the 8 MiB grow-down stack, RLIMIT_STACK, and RLIMIT_NOFILE hard 1,048,576 with a two-level shared-description directory"
area: libc
horizon: long
complexity: M
change_risk: M
epic: libc-limits
blocked_by: [LLIM5]
refs: [LLIM0, LLIM5, OD406, OD408, OD373, OD374, OD393, KLIM4, KLIM5, S9-SPEC]
---

**What.** Once KLIM4 gives every program an 8 MiB grow-down main stack (16 pages committed per fault; a refused commit ends the
process, as Linux) and KLIM5 lets `fork` clone any handle table, the C library stops making a stack of its own for `main`, reports the
real stack in RLIMIT_STACK, and raises RLIMIT_NOFILE's hard limit to Linux's `nr_open` default.

**This ticket owns libc's side of the main stack** (KLIM4 says so too): KLIM4 makes the stack the kernel and `rt::spawn` give a
program; LLIM4 removes `MAIN_STACK_BYTES` and the stack switch (`on_big_stack`) and makes RLIMIT_STACK report the real stack. KLIM4
does not touch `libc/`.

## Today

- `libc/src/thread.rs:28-30` `MAIN_STACK_BYTES = 1 MiB`; `on_big_stack` (`:162-186`) maps a 1 MiB stack ANYWHERE and runs `main` on it
  because the loader's stack is 256 KiB; `libc/src/start.rs:165-170` calls it.
- `libc/src/compat.rs:2117` `getrlimit(RLIMIT_STACK)` = 1 MiB for both; `setrlimit` accepts only what `getrlimit` says (`:2131-2140`).
- `libc/src/fd.rs:47-51` `DEFAULT_SOFT 1024`, `HARD_LIMIT 65536` (OD373), packed in `LIMITS` (u32 halves: 1,048,576 fits); `:689-691`
  `PER_CHUNK 256`, `CHUNKS = HARD_LIMIT / PER_CHUNK` (256); `:710` `static DESC: [AtomicUsize; CHUNKS]` (the shared open-file
  descriptions a `fork` shares; chunks made on demand, never unmapped); `claim_slot` (`:778`) calls `fdtable::claim`
  (`fdtable/src/lib.rs:207-221`), which scans from chunk 0 on every claim: O(open descriptions) a claim, quadratic for a `fork` of a process
  with many descriptors once the ceiling is 1M.
- `fdtable::Table::lowest` (`fdtable/src/lib.rs:87-103`) walks slots from `first_free` under `FDS`; `is_descriptions` (`fd.rs:800-805`)
  scans `DESC` once per region in `fork` (`fork.rs:454`), beside a linear `pieces` find (`:441-445`), `made` find (`:464-467`) and
  `seen.contains` / `pieces.iter().any` per piece (`:403,410`); `compat::fork_child_fix` finds each piece's VMO in `remap` linearly.
- The default thread stack stays 256 KiB (`thread.rs:27`; owner, 2026-12-15): not changed here.
- Tests: `libc/tests/c/fdthreads.c:240-281,575-602` (`setrlimit` to 4096 and 1500, `__OS_RLIMIT_NOFILE`), `pollmany.c:455-457`;
  `fdthreads.expected`, `pollmany.expected` (none prints the hard limit).

## Design (OD408)

1. **Stack.** Delete `on_big_stack` and `MAIN_STACK_BYTES`; `main` runs on the main stack KLIM4 gives (one ANYWHERE mapping and two
   system calls fewer per program start). `getrlimit(RLIMIT_STACK)` answers `[S, S]`, `S` the main stack's size as the `abi::user`
   constant KLIM4 defines (libc names the constant, never a literal). `setrlimit(RLIMIT_STACK)` keeps "the same value is accepted, any
   other is EPERM" (the spawner makes the stack). `sysconf(_SC_ARG_MAX)` is LLIM3's 2,097,152 (= S / 4, as Linux): unchanged here.
2. **Descriptors.** `HARD_LIMIT` = 1,048,576 (Linux's `nr_open` default); the soft limit stays 1,024 (OD373, OD393: `select` programs
   keep working).
3. **The lowest free number is found by a two-level bitmap, not a walk** (scan review 2026-12-16: `Table::lowest`,
   `fdtable/src/lib.rs:87-103`, walks open slots from its `first_free` hint, so after a `close(k)` the next-but-one `open`, `accept`,
   `pipe` or `dup` walks to the next hole, and `F_DUPFD` above the hint always walks; it does so under `FDS`, which every descriptor
   lookup takes, `libc/src/fd.rs:413`). `fdtable::Table` gains, as Linux's `open_fds` and `full_fds_bits`:
   - `used: Vec<u64>`: bit `fd` set while number `fd` is open or reserved;
   - `full: Vec<u64>`: bit `w` set while `used[w]` is all ones.
   `first_free` goes. `lowest(from, limit)`: in word `w = from / 64` the first clear bit at or after `from % 64`; if none, the first clear
   bit of `full` after `w` (word by word with `trailing_zeros`), and in that `used` word its first clear bit; if `full` has none, the number
   is `slots.len()` (the table grows). Work: at most 2 `used` reads plus `len / 4096` `full` words (256 at 1,048,576 numbers), against up
   to `len` slots today. `occupy`, `take`, `cancel`, `replace` and `fill` keep both in step (a set that fills a word sets its `full` bit;
   any clear clears it); `grow` extends `slots`, `used` and `full` together with `try_reserve` (refused: `NoMemory`, as now; nothing
   changes on a refusal); `duplicate` builds the child's bits from the open slots it copies (a reservation is left out, as now). The bits
   are on the process's heap beside `slots` (1 + 1/64 bits a number) and are written only under `FDS`: no new lock.
4. **Shared descriptions: two levels, a free count per chunk, a new chunk before a wrap.** The shared descriptions get two levels:
   `static DIR: [AtomicUsize; 64]`, each entry a page-sized anonymous mapping of 512 `AtomicUsize` chunk pointers, made on demand and
   published by compare-and-swap as chunks are now (the loser unmaps its page). A directory page is private memory, so a `fork` child has a
   copy whose pointers name the same shared chunks. Capacity 64 × 512 × 256 = 8M slots. Each chunk starts with a header in the chunk's
   own shared mapping (`CHUNK_BYTES` grows by it; charged with the chunk as now): `used: AtomicU32` (slots taken) and `taken: [AtomicU64;
   4]` (bit `i`: slot `i` taken); a fresh zeroed chunk is all free. Claiming slot `i` sets its bit with `fetch_or` (a load first; a lost
   race tries the next clear bit), increments `used`, then initialises the slot (`refs` 1, offset, robust mutex) as `claim_slot` does
   now; the slot's `refs` stays the count of holders. Every `refs` 1 → 0 transition (`fd.rs:356`, `:846`, `:863`) goes through one new
   `release_slot(i)`: clear the bit with `fetch_and`, decrement `used`, and push `i` on this process's `FREED: Mutex<Vec<u32>>` (grown with
   `try_reserve`; refused: not remembered, the wrap below finds it). `fdtable::claim` becomes `claim(hint, chunks, made, try_in, make)`:
   1. pop `FREED` and try that exact slot (another process of the family may have taken it: pop the next);
   2. from `hint` (a per-process `AtomicUsize`: the chunk of the last successful claim) forward: a made chunk with `used < 256` is tried
      (at most 4 bitmap words), a full one costs **one load** of `used` and is skipped, the first chunk **not made** is made and claimed
      from: a fresh chunk is preferred to a wrap only while every made chunk from the hint on is full;
   3. at the end of the directory, a wrap from chunk 0 to the hint, one `used` load per made chunk (slots other processes of the family
      freed); none free: `None` (ENOMEM 12, as now).
   So a `fork` of n descriptors is O(n), a claim never probes a slot of a full chunk (the old 256 compare-and-swaps per full chunk go),
   and the worst claim reads one word per made chunk (`descriptions / 256`). No lock is added; the chunk header is lock-free atomics in
   shared memory as the slots are.
5. **`fork`'s per-region lookups are searches, not scans** (`libc/src/fork.rs:398-470`; scan review 2026-12-16: `is_descriptions`
   scanned `DESC` once per region, and LLIM1 makes every block over 128 KiB a region of its own). Before the "nothing allocates" point:
   - `fd::description_chunks() -> Vec<u64>`: the bases of every made chunk, collected from `DIR` once and sorted; `is_descriptions(base)`
     is replaced by `binary_search` in it (O(log chunks) a region);
   - the region's piece: `pieces_for_fork()` returns the pieces in address order (it does today, and LLIM5 keeps it), so `find(g.base)`
     is a `partition_point(|p| p.base <= at)` and a check of the piece before it;
   - the anonymous private VMOs: one pass collects `(vmo, committed)` of every `Anon { shared: false }` piece, `sort_unstable`s it by VMO
     and makes one child VMO per run of equal VMOs (`committed` is the OR over the run): `seen.contains` and the inner `pieces.iter().any`
     (O(pieces²)) go;
   - `made` is sorted by the parent's VMO and searched with `binary_search_by_key` (was `iter().find` per region); the same sorted table
     is the `remap` that `compat::fork_child_fix` (`libc/src/compat.rs:552-567`) searches with `binary_search_by_key` per piece (was
     `iter().find`).
   All temporaries are on the process's heap, made before the snapshot as `regs` is, and refused with ENOMEM as now. A fork is
   O((regions + pieces) log) after this.
6. The limit's passage to programs started by `posix_spawn` or `exec` (`__OS_RLIMIT_NOFILE`, OD374) is unchanged.

## Acceptance check (written first)

- Host, `fdtable` (step counts, each at two sizes; all fail today):
  - `claim_resumes_from_its_hint`: 100,000 claims over a pool of 1,000 chunks try at most 2 slots per claim in all, and read a chunk's
    `used` at most twice per chunk in all.
  - `a_full_chunk_costs_one_read`: with `K` chunks full (`K` = 100 and 1,000) and one slot freed by "another process" (not on `FREED`)
    in chunk 0, a claim reads `K` `used` words and tries 1 slot; with the hint at chunk `K` and chunk `K + 1` unmade, a claim makes it
    and reads at most 2 words (no wrap). Today: 256 tries per full chunk.
  - `a_slot_this_process_freed_is_reused_first`: 10,000 cycles of claim then release of the same slot among `K` full chunks: 1 slot tried
    per claim, for both `K`.
  - `lowest_is_a_bitmap_search`: a `Table` with `N` = 10,000 and `N` = 100,000 numbers open; 10,000 cycles of `take(k)` (`k` seeded
    random), `insert`, `insert`, `take` of the last: the words read per `insert` are at most `2 + len / 4096` (counted by a test-only
    counter), and the numbers given equal a reference that walks the slots. Today about `N / 2` per insert at both sizes. `F_DUPFD` from
    `N / 2` with everything below `N` open: at most `2 + len / 4096` words.
  - The existing `Table` tests, and a seeded model of 100,000 random `insert`, `reserve`, `fill`, `cancel`, `replace`, `take` and
    `duplicate` checked against a plain `Vec<bool>` reference after every step (the bits and `full` recomputed and compared).
- Host, `mapcore/tests/fork_lookups.rs`: the fork lookups are pure `fn`s over slices in a new `mapcore::fork` module (libc builds only
  for the user target; `fork.rs` and `fork_child_fix` call them): the
  lookups for `R` = 1,000 and `R` = 10,000 regions against 1,000 chunks and `R` pieces count comparisons: at most `R × (log2 chunks +
  log2 R + 4)` in all (about 10× between the sizes, not 100×), and they answer as the old linear versions do on a seeded random layout.
- QEMU, LLIM2's `ctest limits` gains (on the OS only, printed as predicates so the Linux transcript agrees where the host's figures
  differ):
  - `getrlimit(RLIMIT_NOFILE)` hard ≥ 1,048,576 (fails today: 65,536); `setrlimit` soft 200,000 (fails today: over the hard limit);
    `dup2` a pipe's write end to descriptor 150,000 (a shared description: no new handle); `fork`; the child writes through 150,000 and
    the parent reads it: "a descriptor past 65536 crosses a fork". The handle-table size itself is KLIM5's acceptance.
  - `main` recurses 1,536 deep through a function with a 4 KiB local array (6 MiB of stack) and returns; `getrlimit(RLIMIT_STACK)` soft
    ≥ 8 MiB (the Linux host's default is 8 MiB). Fails today (the 1 MiB stack's guard page faults).

## Tests and docs to update in the same PR

`fdthreads.c` comment at `:3` (the hard limit's figure, if named) and `fdthreads.expected` if a line changes; `limits.expected`;
TEST-TOOLS.md `ctest fdthreads` and `ctest limits` rows and the `fdtable` row (the step-count tests) (OD373's 65,536 becomes OD408's 1,048,576). S9-SPEC 9.1 and 12 were amended by
the planning PR.

## Review and gates

Default review. No lock census (userland: the chunk header is lock-free atomics; `FDS` and `FREED` are libc's own mutexes, no
kernel lock). About 900 to 1,200 lines (fdtable ~250 and its tests ~300, libc fd.rs ~200, fork.rs, compat.rs and `mapcore::fork` ~180, the C test
and docs ~100). Lands after LLIM5 (it uses the address-ordered `pieces_for_fork` LLIM5 keeps).
