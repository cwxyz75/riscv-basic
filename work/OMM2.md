---
id: OMM2
kind: slice
title: "obj0-memory 2: the walks' fence in the fenced VMO's family: the walker and the sleepers under the family's VMO lock, sleepers on their own stacks, the join and the end ordered by that lock"
area: kernel
horizon: long
complexity: H
change_risk: H
epic: obj0-memory
blocked_by: [OMM1]
refs: [OMM0, OD283, OD284, OD285, OD326, T335, SCHED-SMP-SPEC, KERNEL-V1-SPEC, docs/records/notes/2026-12-08-obj0-inventory-memory.md]
---

**What.** LA5's F7 (`UserState::walkers`, `ksys/src/state.rs:138`), F8 (the five fence fields `fence, fence_woken, fence_prev, fence_next,
fence_lent`, in `UserState::fence_links` since TTB3 moved them out of `UThread`), the rows M23 to M25 (`kernel/src/user/fence.rs:wait`, `enter`, `ended`) and the pair P8. Today the record of each
fenced VMO (its walker and the head of its sleepers) is in `UserState`, the sleepers are linked through their `UThread` records, and
"check the walk has not ended, join" and "the walk ended, collect the sleepers" are ordered by `OBJ0` (`fence.rs` comment: "in one
hold of the object lock").

**Design: inventory candidate H7a.** Everything moves to the fenced VMO's family, under its `VMO` lock: the lock that already holds
the fence's mark (`protect_begin`, `supply_hold`, `snapshot_fence`) and under which a walk's last section bumps `WALKS_ENDED`
(`kcore::aspace::WALKS_ENDED`). **No new lock.** The family is the VMO's for life (a family is a VMO and the children made from it,
`kernel/src/vmofam.rs:1`), so its lock is a stable home.

- **The walker.** `kcore::aspace::Vmos` keeps, per VMO record, `walker: Option<Tid>` (pure, in the family). `fence::register`
  (`ksys/src/fence.rs:31`) becomes `Vmos::set_walker(id, tid)` in the section that puts the fence up (`snapshot_call_in`,
  `map_final_in`, `pager_supply_first`, `pager_writeback_begin_call`); a second walk of the same VMO overwrites it (today's
  takeover). `fence::reserve` (room for records) is deleted: nothing is allocated.
- **The sleepers.** `FamCell` (`kernel/src/vmofam.rs:44`) gains `fence_sleepers: klock::waitlist::WaitList<FenceSleeper>` (OMM1's
  list), changed only under the family's `VMO`. A `FenceSleeper` lives in the sleeper's frame in `user::fence::wait`:
  `{ tid, vmo, woken: AtomicBool, lent: bool, links }`. F8's map, `UserState::fence_links` (TTB3), is deleted with its entry made at
  `register_thread` and removed at `leave`; `ksys::fence::forget` is deleted: a thread cannot end while its node is linked, because the
  wait's exit always unlinks it (a kill wakes it, and it leaves first).
- **The family stays alive.** The sleeper takes a pin on the family cell when it joins and drops it when it leaves (MLK3's atomic
  pin), so the cell holding its node is not freed while the node is linked, whatever becomes of the VMO.

**Join (`enter`), under one hold of the family's `VMO`** (`Session::local`, the family found by the fenced VMO's id through MLK3's
epoch lookup): if `WALKS_ENDED != need.page` (the value the refused access saw), leave: the walk ended (or another family's did:
a spurious retry, harmless as today). Else if `Vmos::walker(vmo)` is `None`, leave (no walk). Else link the node, read the
walker, and lend: `thread::pi_op(|d, sink| d.donate_into(me, walker, ...))` **under the family's lock**. O9, answered by the
census record 5.1: `VMO` (10) comes before `PI` (13) in `klock::Class`, so `PI` under a family's lock is in order; after TTB2 `PI`
is per-thread locks in the same place. `lent` is recorded in the node. A refused lend (DN1/DN2) leaves the node linked with
`lent = false` and counts `DONATIONS_REFUSED`, as today.

**Sleep.** `thread::wait_prepared` (ODV1 1.5, the plan's one prepare-first sleep) with `ready = node.woken || own_cell.ending() & 1 != 0`. An interrupt does not end a
fence wait (unchanged).

**End (`ended`), after the walk's last section** (`calls.rs:walk_run`, `:544`): under the family's lock, unlink up to 16 nodes whose
`vmo` is one of the walk's VMOs, store `woken = true` (`Release`), copy their ids; let the lock go; `wake::wake_ids`; then revoke each
lend with `thread::pi_op` and `fence_unlend` (no lock but the graph's, so the walker, back at its own priority, holds no lock the
woken need); again until a pass finds fewer than 16. Then `Vmos::clear_walker(vmo, me)` if it is still `me`. A sleeper woken by an
earlier walk's end while a second walk holds the VMO finds `WALKS_ENDED` moved, retries its access, meets the second walk's
fence and joins again: today's behaviour.

**Leave**, after the sleep: under the family's lock, unlink the node if `woken` is false (a kill); take back its lend if `lent` and the
graph's target is still that walker (`fence_unlend`); drop the family pin.

## The pair

**P8.** The join checks `WALKS_ENDED` and `walker` and links in one hold of the family's lock; the walk's last section bumps
`WALKS_ENDED` and takes the mark down in a hold of the same lock; the end's collection takes the same lock after. So a sleeper either
joins before the bump's hold (and is collected after it) or looks after it (and sees the counter moved). Fix (a). The lend's
revoke, whichever end comes first, is guarded by `lent` in the node and by the graph's target check (both today's rules).

## Readers

`woken` is read by its sleeper with `Acquire` with no lock; everything else of the list under the family's lock only. `walker` is
read under the family's lock only.

## Allow-list

**The copying calls' rows leave in this PR** (10, which ORG4 relabelled `to go: OMM2`: `CHANNEL_WRITE`, `CHANNEL_READ`, `CHANNEL_READ_TXID`,
`CHANNEL_CALL`, `SOCKET_WRITE`, `SOCKET_READ`, `PORT_QUEUE`, `PORT_WAIT_MANY`, `DEBUG_WRITE`, `OBJECT_SET_NAME`): OMM1 took their pager waits off
`OBJ0` and this ticket the fence. `fence_restart` is on the same paths, so this PR also takes its sections out: `vmofam::take_need`/`put_need` with no section (MLK3's
per-thread slots) and `bkl::section(killed_now)` as the lock-free `killed_now()` (ORG4). No call row leaves by itself (the fault path's full trap and the calls still
hold `OBJ0` around these; OMM3). Sites:
the entry point `enter@kernel/src/user/fence.rs` leaves the `OBJ0` entry-point list (it no longer takes the lock), and the `OBJ0`
Sites count drops by `wait`'s two, `enter`'s one and `ended`'s two: 5 (M23 to M25).

## Acceptance, written first

- **Host model** `kcore/tests/fence_model.rs` (loom and shuttle; the family's lock as a model mutex, `WALKS_ENDED` an atomic): a
  walker that bumps and collects, two sleepers that check and join, a second walker that takes the VMO over. Properties: no sleeper is
  left linked after the last walk's end; each sleeper is woken by an end that came after its join; every lend made is revoked once.
  Negative controls, each must fail: the join checks `WALKS_ENDED` in one hold and links in another; the end collects before the bump.
- **Suite** `fenced_writers_wake_at_the_walks_end_on_four_harts`: a SNAPSHOT of a 64 MiB VMO mapped writable in four processes on four
  harts, each writing in a loop; every writer resumes, the walk's end wakes them all, and the walker's effective priority (the reading OD284's suite
  already uses) is back to its own afterwards (no lend left). Existing T335 and OD284 suites stay green.
- **Kill while fenced**: suite `killed_fence_sleeper_leaves_the_family_list`: a writer is killed while fenced; the walk ends; the
  families' count of linked fence sleepers (a new `debug_stat` reading, the next free number, written into SYSCALLS.md) is 0.

**Review.** **Fable**, in this PR (the donation graph under a family's lock, a pin held across a sleep, the trap's wait).
**PR.** One PR into `epic/obj0-memory`.
