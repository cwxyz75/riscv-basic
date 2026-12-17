---
id: VID3
kind: slice
title: "A family's subtree is walked by a pre-order cursor over ordered child sets (no slot scan, no climb per node), and the copy log is indexed by thread"
area: kernel
horizon: long
complexity: H
change_risk: H
epic: vmo-ids
blocked_by: [VID1]
refs: [VID0, VID4, OD418, T361, KW1, ASF1, T335, OD281, COW3]
---

## Today

These are the walks that only `MAX_FAMILY_DEPTH` bounds, other than the climbs up a chain, which are VID4's:

- **`next_node_below`** (`kcore/src/aspace.rs:2620`, the mapwalk's "next node below `root` that maps these pages"):
  - it descends while the subtree is small (`descend`, `descend_next`, `SUBTREE_DESCENT_NODES` 64, `SUBTREE_DESCENT_DEPTH` 8,
    `:1399-1402`);
  - otherwise it **scans every slot of the family**, and for each one climbs to `root` (up to `MAX_FAMILY_DEPTH + 1` links, `:2659`) to
    see whether the slot is below it;
  - `base_under` (`:2239`) climbs the same way.

  `WALK_BUDGET` (`kcore/src/mapwalk.rs:44`, 128) is checked between slots, so one slot's climb is bounded only by the depth.
- **`below` / `for_each_below`** (`:4513-4533`) are recursive and only the tests call them.
- **The copy log.** `Vmos::copy_log: Vec<CopyEntry>` (`:1361`, entries `{tid, node, first, count}` at `:1573`):
  - `take_copy_within` (`:5394`) scans it backwards for one thread's entries, budgeted, so a sync costs the log's length;
  - `has_copies_of` (`:5345`) is a full scan;
  - `copy_log_retarget` (`:5502`) rewrites every entry that names a merged node.

  With many threads in one family making copy-on-write faults at once, the syncs are quadratic.
- `Vmo::children` is a `ChunkVec<u64>` (`:605`), unordered.

## Solution

1. **Ordered child sets.**
   - `Vmo::children` becomes `crate::fmap::FSet<u64>`, keyed by child id. Its room is made where `reserve_n` makes the list's room now
     (a child's attach cannot fail), and it is charged as part of the record, as the list is.
   - Every `children.push` and `retain` becomes `insert` and `remove`. "The first child" is `first()`. The merge's "one child left"
     test is `len() == 1`.
   - Re-measure `kcore/tests/record_bytes.rs` and update `job::VMO_RECORD_BYTES` with the figure.
   - If an `FSet` per node costs more than a few dozen bytes a VMO, keep a small inline form for up to two children: a hidden node
     has two in the common case. That form must still answer "next after" in O(1) or O(log). Say which in the PR.
2. **The subtree cursor.**
   - In `MapperWalk` (`kcore/src/mapwalk.rs:110`), the node position becomes `(node: VmoRef, base: u64)` and the `slot` field goes.
     `VmoRef` is VID1's; the node's uid makes a cursor whose node was freed and whose slot was reused detectable.
   - `next_node_below(root, cursor, budget)` returns, in pre-order:
     - the first child of the current node, if it has one;
     - otherwise the next sibling after it (`parent.children.range((Excluded(cur), Unbounded)).next()`);
     - otherwise the parent's next sibling, and so on up, never above `root`.
   - Each move adjusts `base` by the link's offset (down: plus the child's offset into the parent; up: minus it). Each move costs one
     unit of `WALK_BUDGET`, a climb one unit a link.
   - A step that spends the budget answers the mapwalk's existing "not yet" with the cursor kept (ASF1).
   - A node is below `root` because the cursor got to it from `root`, so there is no per-node climb, and `base_under` goes.
   - Delete `descend`, `descend_next`, `SUBTREE_DESCENT_NODES`, `SUBTREE_DESCENT_DEPTH` and the slot scan.
   - **On resume**, if `fam(cursor.node)` finds the node gone (the uid check), the walk restarts from its own mark, as the slot cursor
     does today when its slot changed. Nodes made after the walk began may or may not be visited, and nodes freed are skipped. These are
     the slot cursor's semantics today (T335 slice C), unchanged. The mapwalk's `bound` (the greatest owner when the walk began) still
     bounds what a walk owes.
   - Delete `below` and `for_each_below`, and give the tests that used them the cursor.
3. **The copy log by thread.**
   - `copy_log` becomes `FMap<u64 /* tid */, CopyRun>`, where `CopyRun` holds that thread's entries. The common case is one run, so keep
     an inline first entry and a `Vec` for the rest (KT13: the record's size).
   - The fault that logs reserves the room it reserves now.
   - `take_copy_within(tid, ...)` takes from that thread's run alone: O(log threads) to find it, then budgeted over its own entries.
   - `has_copies_of(tid)` is `contains_key`. `copy_log_is_empty` is `is_empty()` on the map.
   - **`copy_log_retarget(from, to)`** (the merge's rewrite of the entries that name the merged node) scans every entry today. Keep a
     second index, `tids_by_node: FMap<u64 /* node */, FSet<u64 /* tid */>>`: the threads with an entry naming that node. Its room is
     reserved with the entry and given back when the entry goes. Retarget visits only those threads' runs and moves their set to
     `to`. If the index costs more than the scan saves at the acceptance check's sizes, put the numbers in the PR and ask. Do not leave
     the scan in silently.
   - The truncation and rollback at `:6126` and `:6265` (a step that is undone) become a remove of the entries the step added. Record
     which `(tid, index)` it added, not a length.
   - The family cell has a byte budget (`kcore::vmofam::FAMILY_CELL_BYTES`, asserted in `kernel/src/vmofam.rs`). The map's head lives in
     `Vmos`, which the cell holds: re-measure, and raise the budget with its comment if needed.
4. **INVARIANTS.** KW1's mapwalk sentence names the subtree cursor's units (a move, a link). The ASF1 row (the mapwalk's resume) names
   the cursor's `VmoRef` and its restart.

## Acceptance check (written first)

Host, `ksys/tests/family_walk_cost.rs` (new, in the style of `ksys/tests/job_walk_cost.rs`), with step counters on the walks. Each case
runs at two sizes and must fail today:

- **The mapwalk's subtree.** A root with 10 and with 1,000 descendants, as a chain and as one level of siblings, of which one maps the
  pages. The units per `next` step stay at most `WALK_BUDGET + STEP_SLACK` at every size, and a whole walk costs about nodes plus
  links, not slots times depth. Fails today at 1,000 deep (a slot's climb exceeds the budget). The chain of 1,000 needs VID4's removal
  of the depth limit: build it with `MAX_FAMILY_DEPTH` lifted by a test-only constructor, or mark this case `#[ignore]` until VID4 and
  have VID4 un-ignore it.
- **The copy log.** 1,000 threads, each with one entry. A sync of one thread looks at O(log 1,000) map nodes plus its own entries,
  against 10 threads. Fails today: a sync looks at every entry.
- **Retarget.** A merge whose node is named by 3 of 1,000 threads' entries visits 3 runs.

Mutation checks, each of which must fail one case: restore the slot scan in `next_node_below`; make `take_copy_within` walk every
run. The existing `vmofamily_model.rs` and the mapwalk tests pass.

## Review and gates

Fable review, own PR (the mapwalk's cursor and the copy-on-write sync). No new lock and no new lock take: the walks change shape under
the family lock they already hold. The engineer runs the new tests once, targeted. The suite runs at the epic gate.
