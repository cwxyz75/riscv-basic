---
id: VID4
kind: slice
title: "Every climb up a copy-on-write chain is one budgeted primitive, sliced with a shape counter (restart twice, then one hold); MAX_FAMILY_DEPTH, TooDeep and the recursive height go"
area: kernel
horizon: long
complexity: H
change_risk: H
epic: vmo-ids
blocked_by: [VID3]
refs: [VID0, VID3, OD416, OD399, T361, KERNEL-V1-SPEC, INVARIANTS, KW1, ASF1, COW1, COW3, SYSCALLS]
---

## Today

`MAX_FAMILY_DEPTH = 64` (`kcore/src/aspace.rs:427`). It is the depth limit (`VmoError::TooDeep`, `:404`; mapped to BAD_STATE at
`ksys/src/proc.rs:2904, 3030, 3742` and `ksys/src/vmo.rs:686, 709`) **and** the only bound on every climb up a chain, all under the
family's lock:

| Climb | Where | Called from |
|---|---|---|
| `lookup_hit_inh` / `lookup_hit` | `:3393-3425` | the fault (`fault_lookup`, `:9991`), reads and writes through the kernel (`:4411`, `:5968`, `:6222`, `:6371`, `:6414`, `:6483`), the merge (`:6936`) |
| `pager_need` | `:3428` | a lookup that found nothing |
| `pager_in_chain` | `:3450` | `vmo_create_child` |
| `neighbour_frame` | `:3365` | the fault-around |
| `post_swap_need` | `:3616` | a lookup that found `Swapped` |
| `touch` | `:3668` | every use of a page |
| `uncommitted_prefix` | `:4541` | `fork` (`process_clone_region`) |
| `depth` | `:4485` | the COW3 audit (`:5578`) |
| `height` | `:4498` (recursive, every descendant) | every SNAPSHOT `child_prepare` (`:4720-4732`), only for the depth check |

After VID3, the subtree walks no longer use the constant. This ticket removes the rest.

## Solution

1. **One climb primitive.**
   - Add `Vmos::chain_find(&self, at: ChainAt, budget: &mut usize) -> ChainStep`. `ChainAt { node: u64, page: u64, own: bool,
     first_inherit: Option<u64> }` is the cursor. `ChainStep` is either
     `Found { node, page, entry: Entry, own }` (the node and page that hold the answer, or `Entry::None` with the node where the
     chain ended: past `inherit`, or the root), or `More(ChainAt)` (the budget ran out, so here is where to go on).
   - One link costs one unit. The budget per slice is `mapwalk::WALK_BUDGET` (128).
   - Express every climb in the table above through it:
     - `lookup_hit` is `chain_find` plus the mapping of `Entry` to `Hit`;
     - `pager_need` continues from `Found`'s node when the entry is `None` (the first node with a pager on the way up is part of the
       same climb: give `chain_find` a flag to stop at a pager node);
     - `post_swap_need` and `touch` **take `Found`'s node and page from the climb their caller just made** and do not climb again;
     - `neighbour_frame` (the fault-around) is a hint: one slice, and on `More` it maps nothing. It never resumes.
   - **`pager_in_chain` needs no climb at all.** Give `Vmo` a bit, `pager_above` (set when the node or any ancestor has a pager). It
     is computed in O(1) from the parent whenever a link is made or changed: attach, merge relink, snapshot. The query reads the bit.
     Fold it into an existing flag byte if the record's size needs it (KT13, `record_bytes`).
2. **The family's shape counter** (OD416 (3)).
   - `Vmos::shape: u64` is bumped by one (a `u64` bumped once a change never reaches its end; `saturating_add` keeps
     clippy's arithmetic rule) on **every change a lookup can see**:
     - an entry of any node's `committed` inserted, removed or changed in kind (`None`, `Frame`, `Hole`, `Swap`; a frame replaced by
       another frame counts too);
     - a node's `parent`, its link offset or `inherit` changed;
     - a node made or freed;
     - a merge;
     - a snapshot attach.
   - Put the bump in the few `Vmos` helpers those changes go through. Find them with
     `grep -n "committed\.\(insert\|remove\|set\|take\|replace\)\|\.parent = \|\.inherit = " kcore/src/aspace.rs`.
     If a site changes an entry directly, route it through a helper rather than add a bump beside it, so no future site can forget.
   - A frame's used, dirty or write-protect bits do not change what a lookup returns, so they do not bump.
   - **Debug oracle:** in debug builds, a resumed walk whose shape did not move compares its final answer with a fresh unsliced climb
     (`debug_assert_eq!`). A missed bump shows up in the host tests and the debug boots, not as silent corruption.
3. **Slicing a walk.** A caller that gets `More`:
   - records `(cursor, shape)`;
   - ends its section, lets go of what the fault's or call's own slice pattern lets go (the mapwalk's tail, ASF1: the family lock, then
     the switch point);
   - opens the section again (by its `VmoRef`, VID1);
   - if `shape` is unchanged, continues from the cursor;
   - if not, starts again from its start.
   - **After two restarts it finishes in one hold:** it calls `chain_find` with `budget = usize::MAX` and does not end the section. That
     hold is bounded by the family's nodes, and so by the live-objects backstop, which KW1 accepts as a bound. Say so in the call's
     work class. Count such holds in a `debug_stat` (new, `scripts/check_docs.py`'s atomics row), so a run that leans on them shows up.
   - Nothing returns RETRY, nothing waits, and no fence is put up (CONCURRENCY.md 1, 2, 5).
   - **Which callers slice:**
     - the fault (`fault_lookup`): it resumes;
     - the kernel's reads and writes and the per-page steps of calls: each page's climb may take several slices, at the call's
       existing preemption point between pages;
     - `uncommitted_prefix` (`fork`): it resumes;
     - the merge's lookup (`:6936`) runs inside a merge step, which must not end its section mid-merge: it uses the one-hold form
       directly, bounded the same way, and the PR says so. If the engineer finds a way to slice it without a half-done merge being
       visible, prefer that.

     List every caller in the PR with what it does.
4. **Then delete the constant.** Delete `MAX_FAMILY_DEPTH`, `VmoError::TooDeep` and its five mappings, `height`, the
   `longest > MAX_FAMILY_DEPTH` test in `child_prepare` (`:4720-4732`) and `depth` (if the audit was its only caller).
   - The COW3 audit (`:5578`) drops the depth clause and checks instead that every node is reachable from a root by parent links
     within the family's node count. This is a cycle check: it catches a corrupt link that would make a climb loop for ever.
   - Fix the `FAMILY_MAX_VMOS` comment (`:1553`): bounded by the job's quota and the encoding figure, no longer by the depth.
5. **References in the same PR.**
   - INVARIANTS **COW3**: "no chain is deeper than 64 links" becomes "every chain reaches a root within the family's node count (no
     cycle); a climb is sliced with the family's shape counter (OD416)". Its test column names the new tests and drops "depth ignoring
     descendants".
   - INVARIANTS **KW1** names the climb's budget and the one-hold escape.
   - SYSCALLS `vmo_create_child` (`docs/reference/SYSCALLS.md:910`): delete "No chain of children ... is more than 64 links
     (BAD_STATE)" and "BAD_STATE (too deep)". `process_clone_region` (`:914`): delete "too deep" and replace the sentence on "about 64
     live SNAPSHOT children" with what is true after VID5, or with "no limit" if VID5 has not landed. Keep the two PRs consistent.
   - The module docs that cite the depth (`grep -rn "MAX_FAMILY_DEPTH\|64 links\|64 deep" kcore ksys kernel docs/reference`).

## Acceptance check (written first)

- Host, `ksys/tests/family_walk_cost.rs` (VID3's file), new cases:
  - **A chain of 1,000.** 1,000 SNAPSHOT children, each made of the one before and each written on one page. A fault-shaped lookup of
    a page only the root has costs at most `WALK_BUDGET` links per slice and about 1,000 links in all. A SNAPSHOT of the deepest child
    does work that does not grow with the source's subtree: `height` is gone, so count nodes visited at a subtree of 10 and of 1,000.
    Fails today: `TooDeep` at 65, or a stack overflow in `height`.
  - Un-ignore VID3's 1,000-deep subtree case.
- Host, **the sliced walk against every mover**, `kcore/tests/chain_slices.rs` (new): a deterministic interleaving harness. A walk
  of a 300-deep chain is stopped after each slice. Between slices, one mover from this list is applied: a merge on the chain, a
  SNAPSHOT of a visible ancestor, a supply into a visible ancestor, a copy-on-write insert in a chain node, a swap-out and a swap-in of
  an ancestor's page, a decommit of a visible ancestor. The walk's final answer must equal an unsliced `chain_find` at the instant the
  walk ended. Run it with the movers in every slot position. Mutation checks: remove the bump from each mover's helper in turn, and
  each must fail this test; remove the restart limit, and the "keeps changing" case does not end (with a step cap in the test, per the
  bounded-loops rule, it fails).
- Suite (QEMU, at the epic gate):
  - `a_chain_of_1000_snapshots_reads_its_root` (new): one process makes a chain of 1,000 SNAPSHOT children with `vmo_create_child`
    (each of the one before, all kept, each written once), maps the deepest, reads a page only the root holds and writes it, and
    gets the right bytes both times. Fails today: BAD_STATE at about 64. This is a VMO chain, not 1,000 processes: the test machine's
    process backstop (RAM / 1 MiB) is below 1,000.
  - `fork_keeps_200_children_alive` (new): a process forks 200 children that stay alive, writing one page between forks, and all exit
    0. Fails today at about 63.

## Review and gates

Fable review, own PR. **The fault path's locking changes** (a fault ends its family section and opens it again inside one fault), so
this ticket runs the owner-approved lock census: one `make os-ktest-4` with `OS_CENSUS_OUT=<file>` and
`scripts/lock_census.py check <file>` before the PR is opened, stated in the PR. The new host tests run once, targeted. The suite runs at
the epic gate.
