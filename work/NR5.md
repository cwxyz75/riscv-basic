---
id: NR5
kind: slice
title: "An address space names the calls in flight on its ranges (an unmap, a REPLACE): unmap, protect and REPLACE wait for the one holding their range, lending it priority; a killed unmapper ends its hold, and a REPLACE takes over the regions it left"
area: kernel
horizon: long
complexity: H
change_risk: H
epic: no-retry
blocked_by: []
refs: [NR0, NR6, OD419, T306, OD201, OD284, AS1, CONCURRENCY, INVARIANTS, SYSCALLS, SCHED-SMP-SPEC]
---

## Today

- **There is no range lock and no record of a call in flight.** Each region carries two marks (`kcore/src/aspace.rs:7552-7582`; the
  record is at most 56 bytes, asserted at :7550). Holes carry nothing.
  - `dying: bool` is set by `mark_dying` (:8682). Nothing ever clears it; the region goes only when `unmap_step` removes it.
  - `replacing: u32` holds the token of the REPLACE that holds it. The token comes from `replace_token`, a counter per space (:7680),
    and 0 means none.
  - Neither mark names a thread.
- **Locking.** Everything is under the target's own `AS` lock (`klock/src/aslock.rs:134`, `AsCell`). There is one per process, and
  `AS` comes before `PI` in the order.
- **Where a range conflict answers RETRY.**
  - `replacing_in(start, end)` (:9472) checks for regions with `replacing != 0`. Its users:
    - unmap: `unmap_range_in` :8563, `unmap_begin` :8618, `unmap_begin_in` :8655, `unmap_region_begin` :8673;
    - protect: `protect_begin_in` :8921;
    - so `process_unmap` (`ksys/src/proc.rs:1378`, :1405) and `process_protect` (:2306) answer RETRY.
  - Unmap and protect do not conflict with a dying region: a second unmap marks it again and clears it too.
  - `overlapping()` (:9515) treats `dying || replacing` as busy. It is used by `replace_begin_in` (:9546), so a REPLACE answers RETRY
    through `replace_status` (proc.rs:1932, from `process_replace_begin` :1966).
- **Who can cause it.** `process_map`, `process_unmap` and `process_protect` reach their target through `map_target` (proc.rs:1278,
  right `MAP_INTO`). The unmapper or replacer may be a sibling thread, or a thread of another process that holds such a handle.
- **A killed unmapper strands its regions.** `process_unmap_call` (`kernel/src/user/calls.rs:1315-1352`) stops its steps when the
  caller is killed (`caller_killed`, BAD_STATE). The regions it has not cleared stay `dying` for good, until another unmap or the
  process's teardown. Until then a REPLACE over them answers RETRY every time.
- **The REPLACE side.** REPLACE's steps (`replace_run`, calls.rs:1098-1131) have no kill check. On an error the REPLACE runs
  `process_replace_abort`, which puts the regions back.
- **Out of scope here.** The end-of-REPLACE conflict (a map into a hole, `replacing_count`, :9683-9700) and the refault restarts
  (`REPLACE_RESTARTS`) are NR6's.

## The change

1. **An op table per address space.** Add `ops: SpaceOps` to `AddressSpace`, under `AS`.
   - Each entry is `Op { token: u32, kind: Unmap | Replace, tid: Tid, start, end, sleepers: WaitList head }`.
   - Index it by token in a structure with O(log n) lookup (a `BTreeMap<u32, Op>` or a slot table). NR6 adds an interval index by
     `start`.
   - The number of entries is bounded by the threads that are in an unmap or REPLACE call on this space at once.
   - Make room before the call's first section (`try_reserve`), and charge it with the process's kernel bytes, as a region's record
     is charged (OD201). With no room the answer is NO_MEMORY with nothing changed.
   - `process_unmap` takes a token from the same counter `replace_token` uses. Rename the counter `op_token`.
2. **A region names its op.** Replace `dying: bool` and `replacing: u32` with `held: u32` (the token, 0 for none) and one kind bit
   (dying or replacing).
   - Keep the 56-byte assertion. The two fields shrink to one word and a bit.
   - Every read of `dying` or `replacing` becomes a read of `held` and the kind.
3. **A conflict is a wait.** Where today's code answers Busy (the sites under *Today*), it now:
   - looks the region's token up in `ops`, in the same `AS` hold;
   - if the op is live, posts a need for it, `Need::SpaceOp { pid, token }`, and answers the internal refusal;
   - if the token has no live op, the region is orphaned (step 5): unmap and protect go on as they do now for a dying region, and a
     REPLACE adopts it.
4. **Generalize the need, then sleep and remake.**
   - Today the need is `PagerNeed { pager, vmo, page }` with magic pager values. Make it an enum `Need { Page, Fence, Look, SpaceOp }`
     (NR1 and NR2 touch the same type; whichever lands first introduces the enum).
   - `dispatch_and_retry`'s remake loop handles `SpaceOp` through a new `user::spaceop::wait(pid, token)`, modelled on
     `user::fence::wait`:
     - pin the target process (epoch pin; a process gone means ended);
     - under its `AS`, look the token up; if it is absent, it ended, so remake;
     - otherwise link the sleeper's stack node into `op.sleepers` and, in the same hold, `donate(me -> op.tid)`, taking `PI` after `AS`
       as the order allows; then sleep on `node.woken || killed`;
     - on wake, revoke the lend and remake the call.
   - A sleeper that is killed unlinks itself under `AS` and revokes, as `fence::forget` does.
5. **An op's end.**
   - The end runs in the call's last section, or in its abort, or when the unmapper is killed. It removes the op from `ops` and
     detaches its whole sleeper list in O(1), under `AS`.
   - After letting `AS` go, the ending thread wakes the detached sleepers in batches of 16, with interrupts windows between. Only the
     op's own sleepers: no filtering, no wake of anyone else.
   - **A killed unmapper** stops its steps as now, but **ends its op first** on the way out, so its sleepers are woken. The regions it
     had not cleared keep their mark with a token that has no op. They are orphaned.
   - Unmap and protect treat an orphaned dying region as they treat a dying region now.
   - A REPLACE that meets an orphaned region **adopts** it. It counts the region among the old ones it clears (it counts against
     `REPLACE_MAX_OLD` like any other) and re-marks it with its own token.
   - A plain map over an orphaned region answers INVALID_ARGS (overlap), as over a dying region today.
6. **Interrupts and kills of the waiter.** A sleeper woken by `thread_interrupt` answers INTERRUPTED: nothing of its call happened.
   A kill ends the thread.
7. **No scan.** Every lookup is by token. A space's op list is never walked to find a sleeper, and no space is visited but the
   target's (and the caller's, where the call already holds both).

## Acceptance

- **Host:** `kcore/tests/space_ops_model.rs` (new).
  - Random unmaps, REPLACEs and protects from several actors over one space, run a step at a time with interleaving.
  - Every refused step waits on the op that holds its range and is woken exactly when that op ends.
  - Kills at random points: an orphaned region is adopted by a later REPLACE or cleared by a later unmap.
  - No region is ever left marked by a live token after its op ended.
  - A sleeper never woken is the failure.
  - Mutation checks: an end that forgets to detach its sleepers, and a killed unmapper that does not end its op.
- **Loom:** `ksys/tests/spaceop_lend.rs`. The lend is made and taken back on wake, on kill of either side and on the op's abort.
- **Suite.**
  - `an_unmap_held_off_by_a_replace_waits_and_succeeds`.
  - `a_protect_held_off_by_a_replace_waits_and_succeeds`.
  - `a_replace_held_off_by_an_unmap_waits_and_succeeds`. The unmap is by a stranger process holding MAP_INTO.
  - `a_replace_over_a_killed_unmappers_regions_takes_them_over`. A stranger's unmap is killed part-way, and a REPLACE over the range
    then succeeds and leaves only its own mapping.
  - Each asserts that no RETRY is seen. The priority variant pins a low-priority unmapper and a high-priority REPLACE to one hart.
- **Docs:** SYSCALLS.md `process_map` (REPLACE), `process_unmap` and `process_protect` lose these RETRYs, and their work classes say
  what they wait for. INVARIANTS gains the op table's row (what it protects, its bound, the lend), and the DN rows name the space-op
  wait.
- **Lock census and Fable review** (NR0).
