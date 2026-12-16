---
id: LLIM5
kind: slice
title: "libc-limits 5: the mmap piece table is a map keyed by address (an arena-backed balanced tree with fallible reservation, and a count of the pieces holding each handle), not a scanned and shifted Vec"
area: libc
horizon: long
complexity: M
change_risk: M
epic: libc-limits
blocked_by: []
refs: [LLIM0, LLIM4, OD406, OD408, OD220, S11-MMAP, S11-FORK, T306, T317]
---

**What.** The C library's table of `mmap` pieces (`mapcore::Table`) is a `Vec<Piece>` sorted by address. Every `mmap`, `munmap`,
`mprotect` and `msync` scans it whole and shifts it on each insert and remove. That is O(pieces) per call, with no count limit to bound
it (the scan review of 2026-12-16 found it; the same pattern as KLIM10 to KLIM13). After this item each call costs O(log pieces + the
pieces the call touches), and the "nothing can fail after the kernel call" guarantee (`reserve`) stays.

## Today

- `mapcore/src/lib.rs:100-221`: `pub struct Table { pub pieces: Vec<Piece>, pub keep_shared: bool }`.
  - `touching` (`:121`), `cut` (`:141`), `holds` (`:195`) and `covered` (`:206`) walk every piece.
  - `cut` does `Vec::remove` and up to two `Vec::insert`s per piece it touches (each one a memmove of the tail).
  - `insert` (`:200`) is a `partition_point` and a `Vec::insert` (memmove).
  - `releases` (`:178`) calls `holds` (a full scan) for every piece that went, and dedupes `rel` with `contains` (O(k²)).
- libc reaches into `pieces` directly (`libc/src/compat.rs`):
  - `make_writable` (`:1183-1240`): an `any` scan, then a `find` scan from the start on every turn of its loop;
  - `mprotect`'s commit loop (`:1290-1325`): index walk, `remove`, `insert`;
  - `undo_commits` (`:1342-1349`): a `find` scan per fresh piece;
  - `msync` (`:1389`): a full walk with `done.contains`;
  - `pieces_for_fork` (`:543-547`): a clone of the whole table;
  - `fork_child_fix` (`:552-567`): `iter_mut`, a whole-table pass;
  - `mmap` and `munmap` at `:794-845`, `:989-1107`, `:1163-1240`: through `cut_room`, `cut`, `insert` and `reserve`.
- Every call holds `MAPS: rt::sync::Mutex<Table>` (`compat.rs:614`). No other lock is involved.
- Tests: `mapcore/tests/model.rs` (a random model against a page reference, `covered`, decommit, never decommitting a file);
  `ctest mmap`, `ctest posix2`.

## Design

1. **`mapcore::tree::Tree<K: Ord + Copy, V>`: an arena-backed AVL tree.** It is new and generic in `mapcore`. It stays pure, `no_std`
   and `forbid(unsafe_code)`.
   - **Layout.** `nodes: Vec<Node<K, V>>`, where `Node { key, val, left: u32, right: u32, parent: u32, height: u8 }` and `u32::MAX` means
     none. `free: u32` is the head of a free list threaded through `left` of free nodes, with `nfree` its length. `root: u32`, `len`.
   - **Reservation.** `reserve(n) -> bool` guarantees `n` more inserts without allocating: `nodes.try_reserve(n.saturating_sub(nfree))`.
     `insert` uses a free node or pushes into the reserved room. It never allocates beyond what `reserve` made room for: a debug
     assertion checks this, and in release the `Vec` push stays a push.
   - **Operations, all O(log n).** `insert(k, v) -> Option<V>` (replace), `remove(k) -> Option<V>`, `get(k)`, `get_mut(k)`, and
     `floor(k)` (the greatest key ≤ `k`). Iteration in key order uses `first()`, `next(idx)` and `prev(idx)` through the parent links,
     O(1) amortised per step. There is also `iter()` in key order and `iter_mut()` (values only; keys are not mutable).
   - **No recursion.** Rebalancing walks up the parent links.
2. **`Table` keeps two trees.** Its fields become private:
   - `pieces: Tree<usize, Piece>`, keyed by `base`;
   - `holds: Tree<u64, u32>`, keyed by handle: how many pieces name the handle as `vmo` or as `src` (0 handles are not counted). Every
     insert and every removal of a piece keeps it in step: increment, or decrement and remove at zero.
   - `keep_shared` stays.
   Each piece takes one node in each tree it names a handle in, so `reserve(n)` reserves `n` in `pieces` and `2n` in `holds`.
3. **The operations, rewritten.**
   - `touching(lo, hi)`: from `floor(lo)` (counted if it reaches past `lo`) forward while `base < hi`.
   - `cut(lo, hi, gone, rel)`: the same walk, collecting the touched keys first (at most `touching` of them; `cut_room` made the room).
     Each touched piece is removed and its head and tail re-inserted, so a piece split in the middle costs 1 remove and 2 inserts, not two
     memmoves.
   - `releases`: `holds` lookups. `rel`'s `Close` entries are deduplicated by a sort and a dedup at the end, not by `contains`.
   - `insert(p)`: a tree insert plus the `holds` increments.
   - `covered(lo, hi)`: the walk from `floor(lo)`.
   - `holds(h)`: `self.holds.get(&h).is_some()`.
   - New `split_at(addr) -> bool`: when a piece strictly contains `addr`, it becomes two at `addr`. This needs 2 reserved nodes, as
     `reserve(2)` gives now. It returns whether it split.
   - New `range_mut(lo, hi, f: impl FnMut(&mut Piece))`: visits the pieces inside `[lo, hi)` after the two splits.
   - New `next_from(at, hi, pred) -> Option<Piece>`: the first piece at or after `at` that touches `[at, hi)` and satisfies `pred`.
   - New `to_vec()` (address order) and `iter_mut()`.
   - New `rename(old, new)`: moves `old`'s `holds` count to `new` (for `fork_child_fix`).
   - **No merging, as today.** A piece is one stretch of one mapping of one kind, and adjacent pieces stay separate.
4. **libc call sites** (`libc/src/compat.rs`).
   - `make_writable`: `next_from(at, hi, has)` replaces both scans. Its first `any(has)` check becomes `next_from(lo, hi, has).is_some()`.
   - `mprotect`'s commit loop: `split_at(lo)` and `split_at(hi)` after `reserve(2)`, then `range_mut(lo, hi, ...)` commits each
     uncommitted piece in place. `fresh` keeps what was committed, and `undo_commits` takes `&mut Table` and clears `committed` through
     `get_mut(&f.base)`.
   - `msync`: the walk from `floor(lo)`. The `done` list is sorted and deduplicated rather than tested with `contains`.
   - `pieces_for_fork`: `to_vec()`, still in address order (LLIM4's `fork` lookups rely on it).
   - `fork_child_fix`: `iter_mut()` over the pieces, with LLIM4's sorted `remap` searched by `binary_search_by_key`, and `rename` per
     remap entry. If LLIM4 has not landed yet, the linear `remap` find stays and LLIM4 replaces it.
   - `mmap` and `munmap` keep `cut_room`, `cut`, `insert` and `reserve` as they are.
5. **Memory.** The trees live on the process's heap through libc's allocator, charged to the program's job as now. A piece node is about
   80 bytes against 56 today, and a `holds` node about 24. `reserve` keeps every growth before the kernel call, so a refusal is ENOMEM
   with nothing done, as now.
6. **Locks.** `MAPS` as today: no new lock and no lock-free reader.

## Acceptance check (written first)

1. Host, `mapcore/tests/tree.rs`:
   - A seeded model of 100,000 random `insert`, `remove`, `floor`, `next` and `prev` operations against a `BTreeMap`. After every step:
     the AVL balance and heights, the parent links, and key order.
   - `reserve(n)` then `n` inserts: the `nodes` capacity does not change.
2. Host, `mapcore/tests/model.rs`:
   - `random_maps_and_cuts_agree_with_a_page_reference` is extended with `split_at`, `range_mut` and `rename`.
   - `holds` is checked against a recount from the pieces after every step.
3. Host, `mapcore/tests/steps.rs` (visit counts at two sizes; fails today). A test-only counter in `Tree` counts the nodes visited.
   - Setup: `N` = 1,000 and `N` = 100,000 one-page pieces with one-page gaps.
   - Workload: 1,000 seeded random one-page operations of each kind: `cut` and re-`insert` (a `MAP_FIXED` over one piece), `covered`,
     `holds`, `split_at` (on a two-page piece), `next_from`.
   - Expected: at most `4 × log2(N) + 16` visits per operation at both sizes, so the counts at 100,000 are less than 3 times those at
     1,000. Today's `Vec` visits about `N` per call (the counter is applied to a reference copy of today's code kept in the test).
4. QEMU: `ctest mmap` and `ctest posix2` pass unchanged (the pieces table's behaviour is the same). No new C program: a program with
   100,000 mappings would need 100,000 VMO handles, past the shell session's job, and the host counts above are the scale check.

Mutation check (PR description): make `touching` walk from the first piece rather than `floor(lo)`. The step test at 100,000 fails, and
the model still passes, which shows the step test is what catches the scan.

## Tests and docs to update in the same PR

- `mapcore/tests/model.rs`; the new `tree.rs` and `steps.rs`; `mapcore`'s module docs (the table is a map keyed by address).
- TEST-TOOLS.md: the `mapcore` row gains the step-count test.
- No SYSCALLS.md or INVARIANTS.md change (userland, and no kernel call changes).

## Review and gates

Default review. No lock census (no kernel locking). About 900 to 1,100 lines (`mapcore::tree` ~350, `Table` ~150, libc ~120, tests
~400). It can share LLIM1's feature PR: LLIM1 touches `heapcore`, `rt/src/heap.rs`, `abi` and the tests that used the window, and LLIM5
touches `mapcore` and `libc/src/compat.rs`'s `mmap` family, so no files are in common. It lands before LLIM4, whose `fork` lookups use
the address-ordered `pieces_for_fork`.
