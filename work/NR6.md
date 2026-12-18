---
id: NR6
kind: slice
title: "A REPLACE reserves its whole range: a map, a clone or a fault that meets it waits for the REPLACE's end, lending it priority; the refault ring, REPLACE_RESTARTS and replace_reclear go"
area: kernel
horizon: long
complexity: H
change_risk: H
epic: no-retry
blocked_by: [NR5]
refs: [NR0, NR5, OD419, T306, OD201, MM8, CONCURRENCY, INVARIANTS, SYSCALLS]
---

**The owner's ruling (2026-12-17, OD419).** A call that overlaps a range a REPLACE is clearing waits for the REPLACE to end, then is
judged against the result. This is Linux's order, where `mmap_lock` serializes the two calls.

## Today

- **A map into a hole of the range.** A REPLACE marks only the regions already in its range (`replacing` token, NR5's `held`).
  Holes are not regions. A `process_map` or `process_clone_region` by a sibling or a MAP_INTO holder can therefore land in a hole
  while the REPLACE clears.
  - The REPLACE finds it at its end: `replacing_count()` (`kcore/src/aspace.rs:9683-9700`) runs in `replace_prepare_in`, through
    `replace_swap_in` (`ksys/src/proc.rs:2090-2098`).
  - It answers RETRY (`replace_status`), after the whole clearing was done.
- **Refault restarts.** A fault that maps a page of a region being replaced is allowed, and it is counted:
  - `note_refault` (aspace.rs:10184) bumps the space-wide `refaults` u64, from `fault_map` :10139-10147;
  - `refault_at` keeps a ring of `REFAULT_RING` = 8 windows.
- The REPLACE's step compares `space.refaults()` with the count it saw (`call.seen`). On any change it **restarts its whole clearing
  pass** from `start` (`process_replace_step`, proc.rs:2003-2006).
  - After `REPLACE_RESTARTS` = 8 restarts it answers RETRY.
  - Because the count is space-wide, a fault into a **different** concurrent REPLACE also restarts this one.
- `replace_reclear` (proc.rs:2118-2160) re-clears the ring's windows at the end, under the hold kept to the swap.

## The change

1. **The REPLACE's op is a reservation of its range.**
   - NR5's `Op` already carries `start` and `end`. Add an interval index to `SpaceOps`: a `BTreeMap<start, token>`, which is enough
     because the ranges of live ops never overlap (step 2 keeps it so).
   - "Does `[a, b)` overlap a live REPLACE?" is one `range(..b).next_back()` lookup plus a check of its end. It costs O(log ops) and
     O(1) when no op is live: keep a count and skip the lookup when it is 0, so the common map pays nothing.
   - Unmap ops go in the index too, so a REPLACE's begin finds an overlapping unmap the same way, and not only through regions.
2. **Begin.** `replace_begin_in` checks the index as well as the regions. An overlapping live op means wait on it (NR5's
   `Need::SpaceOp`). Otherwise the REPLACE inserts its range, in the same hold that marks its old regions.
3. **Maps and clones wait for it.**
   - `process_map` (plain and REPLACE), `process_clone_region`, and the large mapping's table rounds (`ksys/src/rounds.rs`) all check
     the index in the hold that would insert their region.
   - An overlap with a live REPLACE means waiting on it, then remaking the call. Remaking is safe: nothing is inserted before this
     check, and the large mapping's built tables are undone and rebuilt as on any refusal today.
   - After the REPLACE ends, the remade map is judged against the new state. Normally that is an overlap with the REPLACE's new
     region, so INVALID_ARGS, which is what Linux's ordering gives.
   - `replacing_count()`'s "a region not ours" case becomes unreachable. Make it a `debug_assert!`.
4. **Faults wait for it.**
   - A fault on a page of a region held by a live REPLACE (`fault_map`'s replacing case) posts `Need::SpaceOp` for that token and
     sleeps, lending to the replacer, exactly as a fault the fence refuses sleeps today.
   - When it wakes, the fault is taken again and sees the new mapping. That is the Linux behaviour: faults block on `mmap_lock`.
   - A fault by the replacer itself on its own range cannot happen inside the call. If one can (a kernel copy in the call through
     that range), `debug_assert!` against it and have it treated as a fault on the old mapping, as today.
5. **Delete the refault machinery.**
   - Delete `note_refault`, `refaults`, `refault_at`, `REFAULT_RING`, `refaulted_since`, `refaulted_window`, `replace_reclear`,
     `REPLACE_RESTARTS` and the step's restart.
   - The clearing pass then runs once, from `start` to `end`, in `UNMAP_STEP_PTES` steps with windows between, which is bounded per
     step by KW1.
   - Nothing can map into the range while the pass runs. Faults wait, maps wait, and the regions are marked.
6. **The cost to faults.** A fault now waits on the replacer for at most the length of the REPLACE's clearing. That is the price the
   owner chose (Linux pays the same). The lend makes the replacer run at the faulter's priority.
7. **No scan.** Every check is one index lookup in the target's own space. No space other than the target is touched.

## Acceptance

- **Host:** extend NR5's `space_ops_model.rs` with maps, clones and faults racing REPLACEs.
  - A map or fault overlapping a live REPLACE waits, and is then judged against the REPLACE's result.
  - The clearing pass never restarts.
  - Mutation check: drop the index check from `process_map`, and the model sees a map land inside a replaced range.
- **Host:** `ksys/tests/proc_calls.rs`. The RETRY assertions for the hole case and the restart cap go, replaced by the waits.
- **Suite.**
  - `a_map_into_a_range_being_replaced_waits_for_the_replace`. A sibling maps into a hole of a large REPLACE's range. The map waits,
    then answers INVALID_ARGS, and the REPLACE succeeds.
  - `a_fault_on_a_range_being_replaced_waits_and_sees_the_new_mapping`. A sibling reads in a loop from the range while another thread
    replaces it with a VMO of a different content. Every read shows the old or the new content, never a fault, and the REPLACE ends
    with no restart, counted by a `debug_stat` row of clearing passes per REPLACE that must read 1.
  - The priority variant: a low-priority replacer and a high-priority faulter on one hart.
- **Docs:**
  - SYSCALLS.md `process_map`: the REPLACE paragraph loses its restarts and its last RETRY, and gains "a map, clone or fault that
    meets a REPLACE's range waits for it". Fix the stale "after eight restarts it is RETRY too" sentence at :1242.
  - INVARIANTS: MM8 and the REPLACE rows say faults wait for a replacer.
- **Lock census and Fable review** (NR0).
