---
id: FA7
kind: slice
title: "doofs, fsfmt and fsd: every allocation inside a transaction is NoMemory and rolls back, rollback itself allocates nothing, tree ranges stream, the caches and fsd's maps are fallible, a failed release is kept for retry"
area: fs
horizon: long
complexity: H
change_risk: H
epic: falloc
blocked_by: [FA6]
refs: [FA0, FA1, FA4, FA6, OD422, FI1, T379, OD454]
---

## Today (research of 2026-12-17)

- **fsd** runs `doofs::Fs` over `fsfmt` (fsd.rs:52). doofs depends on memfs for `Error`, `Kind` and `Limits`.
- **All state is in a copy-on-write B-tree** with keys `01 inode`, `02 dir name`, `03 extent`, `08 attr` and `0a index` (doofs
  lib.rs:5-15).
- **Every mutating operation runs in `txn_with`** (:407-443). It snapshots the tree root and counters and calls `pool.begin()`; on
  error it calls `pool.rollback()` and restores the root. **That is already the undo log FA0 allows.** Inside a transaction, every
  fsfmt allocation can become `NoMemory` and roll back with no reservation, as long as rollback works. This covers:
  - `Node` encode and decode;
  - `k_dirent` keys;
  - `put` copies;
  - `Tree::insert` (fsfmt/tree.rs:251-290);
  - `builtin_keys` (attrs.rs:104).
- **Three gaps:**
  - **Rollback allocates.**
    - `free.extend(log)` (fsfmt/pool.rs:202);
    - `take` logs into a `BTreeSet` (:163);
    - `retire` pushes (:262);
    - `end` pushes (:189).
  - **NoSpace retries.** On NoSpace, `txn_with` retries after `vol.commit()` (:433). NoMemory must not take that branch.
  - **State outside the transaction:**
    - `retain` does `refs.entry().or_insert` on every open (:803), infallibly;
    - the page cache (`doofs::cache`: :256, :305, :595, :633);
    - the block cache (`bcache` inserts :186-270, `Box::new([0; BLOCK])` :261, `Suspended` `push_back` :406);
    - fsd's own maps: `vmos`, `mapped`, `shared`, `stuck` (fsd.rs:172, :837, :934, :983).
- **Unbounded operations**, which the transaction covers:
  - a replace-rename or unlink that reaps a big file. `truncate_blocks` collects **all** extents through `Tree::range_at`, returning a
    `Vec`, up to max_file/4 KiB = 1024 entries at defaults (:957). `drop_attrs` collects all of a node's attributes
    (attrs.rs:277-292);
  - `make_index` (attrs.rs:295), which ranges over every `K_ATTR` on the volume.
- **`release`** (:808) reaps in a transaction on a connection's close. If it fails, the orphan record stays and is reaped at the next
  mount.
- **The listings:**
  - **READDIR** (fsd.rs:1398-1424): up to 128 names.
  - **ATTR_LIST** (:1650-1666): collects **all** attribute names, bounded only by `max_meta` (about 60,000 names), then filters.
  - **QUERY** (:1685-1721): up to `MAX_QUERY` = 1000 hits, each with a path up to `MAX_DEPTH` (4096) components.
  - Each is collected, converted, encoded and copied again. `Tree::range` returns `Vec<(Vec<u8>, Vec<u8>)>` (fsfmt/tree.rs:48, :184).
- **Startup:** mount, the orphan reap in `Fs::open`, and `why!(format!)` (:2010-2014).

## The change

1. **fsfmt and doofs on falloc.** Every allocation returns `NoMemory`, which doofs maps to its error type, and the transaction rolls
   back.
2. **Rollback allocates nothing.**
   - Reserve `free`'s capacity to the volume's block count at mount: one reservation, at startup.
   - Make the pool's log an `FVec` reserved to its maximum per transaction. Derive the bound from the transaction's work limit; if a
     transaction can exceed it, the op fails with NoMemory before it starts.
   - `take`'s `BTreeSet` becomes an `FSet` reserved the same way. `retire` and `end` push into reserved room.
3. **`txn_with`** distinguishes NoSpace, which commits and retries as now, from NoMemory, which rolls back and returns.
4. **Streaming ranges.** `Tree::range` becomes a visitor over the tree (`for_each_in(range, |k, v| -> Continue)`) that allocates
   nothing beyond the node reads already in a transaction:
   - `truncate_blocks` and `drop_attrs` free extents and attributes as they visit;
   - `make_index` fills the index as it visits.
5. **Listings into one reserved reply.** READDIR, ATTR_LIST and QUERY append entries from the visitor straight into a reserved buffer
   of `REPLY_HEADER + page`, with `push_entry` and helpers for names and hits:
   - ATTR_LIST pages by cookie with no collect-all;
   - QUERY builds each hit's path into a reserved scratch buffer of the reply's size, and stops at the page.
6. **The caches and fsd's maps:**
   - `refs`, the page and block caches, and `vmos`, `mapped`, `shared` and `stuck` move onto `FMap`/`FSet`/`FBox`.
   - Each insert reserves first. A cache insert refused for memory **skips the caching**, which is a performance loss and correct.
   - An open whose `refs` insert is refused answers NO_MEMORY.
7. **A failed `release`** goes on a retry list reserved per open connection: one slot each, reserved when the connection opens. fsd
   tries it again on the next request or the next idle loop pass, so the orphan does not wait for a remount. This is a retry after
   other work, not on a timer.
8. **Startup** (mount, the orphan reap, `why!`) uses `or_abort` and `try_format!`.

## Acceptance

- **A `failalloc` sweep for every doofs mutating operation**, including a reaping replace-rename and `make_index`, checked through
  `doofs/tests/differential.rs`'s oracle:
  - NO_MEMORY at each point;
  - the volume's tree and pool state equal to the state before;
  - the child-process run shows no abort.
  - **Mutation checks:**
    - a rollback that skips the pool log;
    - `txn_with` treating NoMemory as NoSpace.
- **Host:** the pool's rollback runs under a heap that refuses everything, and the state is restored.
- **Suite:** `fsd_out_of_memory_refuses_and_lives`. fsd in a capped job serves creates, renames, attribute sets and listings until
  refused, then a fresh connection lists everything intact. Also a remount after it shows no orphan left behind by a failed release.
- doofs, fsfmt and fsd leave the not-yet list.
- **Fable review**, and **Opus re-review of the rollback** (FA0).

**2026-12-20 (OD433).** Runs after `streams`. STR10 replaces `mapped`, `shared`, `stuck` and the holder counts with a signal, adds block reservations to `fsfmt/src/pool.rs`, and writes back in runs. The reservation must obey this ticket's rule that rollback allocates nothing. STR10's queue of parked `MakeRoom` requests and held faults has its room reserved before a request is taken: a `MakeRoom` with no room is NO_MEMORY at once, and a fault's request is never dropped for want of a slot. The listings and the suspended-request list move in STR8. Read "Today" again against the code before starting.
