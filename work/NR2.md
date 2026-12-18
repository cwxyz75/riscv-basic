---
id: NR2
kind: slice
title: "A VMO held by a range call (decommit, shrink, memory-pressure drop) names its holder, one holder per VMO at a time; a call it refuses waits like the fence and is made again; WALKS_ENDED becomes a per-VMO end counter"
area: kernel
horizon: long
complexity: H
change_risk: H
epic: no-retry
blocked_by: [VID0]
refs: [NR0, OD419, OD284, OD283, OD291, T207, T321, T335, VID1, CONCURRENCY, INVARIANTS, SYSCALLS, SCHED-SMP-SPEC]
---

## Today

- **Two marks on the VMO record**, both under the family's `VMO` lock (`kcore/src/aspace.rs`):
  - `busy: Option<(u64, u64)>` (:621) is the range calls' mark: a decommit or shrink in batches, with its cursor and end.
    - Set by `Vmos::range_begin` (:6704; the refusal check `held_off` is at :6740, the set at :6780), advanced by `range_step`
      (:6798, :6887), cleared by `range_end` (:7035).
    - **No thread is recorded.**
    - `range_end` may drop the last reference, so the VMO can vanish there (:7071).
  - `walk: u8` (:624) holds the walk bits (`WALK_SUPPLYING`, `WALK_SNAPSHOT`, `WALK_PROTECT`, :657-669), with `walker: Tid` (:625-629)
    set by the section that raises the fence.
  - `held_off(v) = busy || walk != 0` (:4105).
- **Who holds `busy`:**
  - `vmo_decommit` and `vmo_set_size`: the calling thread (`kernel/src/user/calls.rs:539` `vmo_range_call`, then
    `ksys::vmo_range_begin`, `range_batches` and `range_finish_call`).
    - It is preemptible between batches (`irq::window()`).
    - It ignores kills and never blocks on anything unbounded.
  - The memory-pressure drop (`ksys/src/reclaim.rs:158` `reclaim_begin`, :169 `reclaim_end`; driven by `calls.rs:684` `reclaim_step`
    and `reclaim_drop` at :721). It runs at most 64 pages, stays busy across `between.point()`, and runs on one of three threads:
    1. **the hart's idle thread** (`thread.rs:1092`), which is never switched out in the middle of the pass;
    2. a faulting user thread (`trap.rs:1818`);
    3. a syscall thread under pressure (`retry_after_reclaim`).
- **Who is refused, and how.**
  - `walk_refused` (:6678) posts the fence's need **only when walking**. A range-busy refusal posts nothing, so it reaches the user as
    a bare RETRY.
  - The calls refused for a range-busy VMO:
    - `vmo_decommit` and `vmo_set_size` (`range_status`, `ksys/src/proc.rs:859`);
    - `process_map` and `process_clone_region` of a VMO of another job (`map_admit` :2947-2967, `clone_v1` :3793-3820);
    - `vmo_create_child` and the SNAPSHOT clone (`child_prepare` :2988, `child_check` aspace.rs:4704);
    - `pager_supply` (`supply_judge`, aspace.rs:1025, through `SupplySide.busy`, :4028; no fence posted).
- **The marks overlap.** `protect_begin` (:4172) and `writeback_begin` (:3936) check only `walking`, and `child_attach_paid` checks
  neither. So a range call and a walk can be on one VMO at once and share the one `walker` word.
- **`WALKS_ENDED`** (:1606) is a single global atomic, bumped by every walk's end on every hart. `fence::join` compares against it.
  A walk ending in another family makes a sleeper here remake its call for nothing, and the atomic is written on a per-event path,
  which NR0 rules out.

## The change

1. **One holder per VMO.** Replace `busy` and `walker` by one record on the VMO:
   `holder: Option<Holder { kind: Range { at, end } | Walk(bits), tid: Option<Tid> }>`.
   - Keep the walk bits' meaning. A second walk may still take the record over in a first walk's tail, as OD284 (2) says.
   - A range call and a walk now exclude each other.
     - `range_begin` refuses a walked VMO.
     - Every walk's begin refuses a range-held VMO: `protect_begin`, `writeback_begin`, `supply_hold`, the SNAPSHOT fence.
   - A refusal is a wait (step 3), never RETRY.
   - Keep the VMO record's size assertion. If `Holder` does not fit the space the two fields free, say so in the PR and pack it.
2. **The holder names itself.** `range_begin` records `tid = section_thread()`.
   - For the idle thread's reclaim pass it records `None`. That pass cannot be switched out, so it ends within `IDLE_STEPS`; a waiter
     sleeps without lending.
   - `fence::join` decides "nothing to wait for" from `holder.is_none()`, never from a zero tid. Today's `walker == 0` test would make
     a waiter on the idle pass remake at once, which is a spin.
   - Lending to a holder in another process goes through the donation graph, as the fence does now.
3. **Every refusal for a held VMO posts the fence's need, and nowhere answers bare RETRY.**
   - `walk_refused` posts for any holder. Rename it `held_refused`.
   - Each refusal site listed under *Today* calls it.
   - `supply_judge` must say which side is held (source or destination), so the right VMO is fenced.
   - `map_admit` and `clone_v1` also check the stranger case once **before** building a large mapping's tables (`map_commit`, `tables_prepare`).
     A conflict known at the start then waits before any table is built. The late check stays: a remake undoes and rebuilds, which is
     correct, only slower.
4. **A per-VMO end counter replaces `WALKS_ENDED`.**
   - Add `ended: u32` (wrapping) to the VMO record. Bump it, under the family lock, wherever a holder lets go: `range_end`,
     `reclaim_end`, and every walk's end (`walk_ended`).
   - The need carries the VMO's counter as read in the refusing hold (it carries `WALKS_ENDED` today, in `PagerNeed.page`).
   - `join` compares against the VMO's own counter in its hold. A VMO that is gone is "ended", as now.
   - Delete `WALKS_ENDED` and `walk_ended`'s global bump. Keep a `debug_stat` row counting ends if one exists today (per-hart, not shared).
5. **The holder wakes exactly its sleepers.**
   - After `range_end` or `reclaim_end`, with no lock held, the holder runs `user::fence::ended(&[vmo])`, as a walk does.
   - `ended` already collects only the sleepers of the given VMOs from that family's list, 16 per hold. It must tolerate a VMO that
     `range_end` freed: the sleepers are still on the family's list, keyed by `VmoRef` after VID1.
   - `clear_walker` becomes "clear the holder if it is still mine".
6. **Kills.** A decommit or shrink is bounded and keeps ignoring kills, so its end is certain. A waiter that is killed leaves the list
   and takes back its lend (`fence::forget`, as now).
7. **No new lock.** Everything above is under the family's `VMO` lock, which every one of these paths already holds, and then `PI`
   for the lend, in the order the fence already uses (`VMO` before `PI`).

## Acceptance

- **Host model:** extend `kcore/tests/fence_model.rs` (or a sibling, `fence_range.rs`).
  - A range holder, walks and sleepers on several VMOs of one family. Every sleeper is woken by its own VMO's end and by nothing else.
  - A holder that frees its VMO at its end still wakes its sleepers.
  - A sleeper that arrives after the end does not sleep.
  - A sleeper never woken is the failure.
  - Mutation check: drop the bump in `range_end` and see the model fail.
- **Loom:** `ksys/tests/fence_lend.rs` gains the range holder. The lend is taken back on wake, on kill and on the holder's death.
- **Suite:** `a_decommit_under_way_refuses_the_calls_that_would_race_it` (`suite.rs` ~:14867-14933) becomes
  `a_decommit_under_way_holds_off_the_calls_that_would_race_it`.
  - Thread A decommits a large VMO.
  - Meanwhile thread B makes `vmo_set_size`, `vmo_create_child`, a stranger's `process_map`, and `pager_supply`.
  - Each succeeds after A's end, and none returns RETRY.
  - B at a higher priority than A, pinned to A's hart, still finishes. That is the lend.
- **Suite:** a VMO under a memory-pressure drop (drive one with the existing reclaim test hooks), and a `vmo_decommit` made meanwhile,
  which waits and succeeds.
- **Docs:**
  - `SYSCALLS.md`: the error lists of `vmo_decommit`, `vmo_set_size`, `vmo_create_child`, `process_clone_region`, `pager_supply`
    and `process_map` lose the range-busy RETRY; their work classes say "waits for the call holding the VMO".
  - `INVARIANTS.md`: the DN rows name the range holder as a donating wait.
- **Lock census** run as NR0 says. **Fable review.**
