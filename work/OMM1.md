---
id: OMM1
kind: slice
title: "obj0-memory 1: pagers and swap areas leave UserState (their state in the pager object under its OBJ, waiters on their own stacks, a request written once, a pager's death off the call tail); a process's end and a thread's interrupt readable with no lock"
area: kernel
horizon: long
complexity: H
change_risk: H
epic: obj0-memory
blocked_by: [ODV0]
refs: [OMM0, ODV1, ORG1, ORG4, ORG5, TTB3, OD326, OD312, OD316, OD276, OD284, OD254, OD337, T248, T317, T324, KSC2, KSC4, MM9, PG1, SCHED-SMP-SPEC, KERNEL-V1-SPEC, docs/records/notes/2026-12-08-obj0-inventory-memory.md, docs/prompts/lock-audit.md]
---

**What.** LA5's F1 to F5, F11, F12, the pairs P6, P7, P15, P16, P17. The two reads every memory wait made under `OBJ0` (`killed_now`,
`interrupted_now`) are already lock-free when this epic starts: ORG4's `AsCell::killed` and TTB3's per-thread interrupt flag. Today the pagers' waits, unsent requests, woken list, swap areas and id table are fields of
`UserState` (`ksys/src/state.rs:100`, `:129`, `:131`), and the lost-wake protection of a pager wait is `OBJ0` itself
(`thread::wait_deadline_private`, `kernel/src/thread.rs:2261`: "`ready` runs ... with the big lock held"). After this slice no pager
or swap state is read or written under `OBJ0` and no correctness argument leans on it. The calls that reach that state still open
`OBJ0` sections for their handles (OMM3 removes those).

SCHED-SMP-SPEC amendment 2026-12-06 (e): "pagers ... are under their own objects' locks". This slice builds that: **the lock of a
pager's state is the `OBJ` lock of its pager object** (one instance per pager; a swap area is a pager, so also one per area; owner
answer 4). **No new lock class.** It is never taken in interrupt context. A family's `VMO` is taken under a pager's or a swap area's `OBJ`
(the presence check of P7, the swap stage): SCHED-SMP-SPEC amendment 2026-12-08 (l) (OD337 (3)) allows it; "`OBJ` and `VMO` never nest" holds
for every other object.

## 1. Where each piece goes

**The pager object's body** (`kcore::ipc::PagerObj`, `kcore/src/ipc.rs:240`) grows; all of it under the object's `OBJ`
(`kcore::object` `with_obj`, `kcore/src/object.rs:1890`, over the registry's shared cells):
- `waiters`: head and tail of an intrusive FIFO of the threads waiting for pages of this pager (below). Replaces F2 and F3.
- `alive: bool`: false from the moment the pager is found dead or is destroyed (P15). Every path checks it first, under the lock.
- `end_obj: ObjId`: the kernel end of the request channel, read once in `pager_make` (`ksys/src/pager.rs:77`) from its `ktable`
  handle. The `ktable` handle stays (it is the registry's root that keeps the end alive) and is closed at destruction; every
  write goes by `end_obj`, with no table (F11).
- `area: Option<Box<kcore::swap::Area>>`: set by `swap_attach` (F5). The area's `io` slots, window and pins move out of
  `kcore::swap::Swap::areas` (`kcore/src/swap.rs:114`); `Swap` keeps only pure functions, each over one `&mut Area`.

**Ids (F12) and O7.** Pager ids stay small sequential numbers: `static NEXT_PAGER: AtomicU64` (starts at 1, `fetch_add(1,
Relaxed)`) replaces `UserState::next_pager`. O7, answered from the code: a swap slot is `area << SWAP_AREA_SHIFT | local` with
`SWAP_AREA_SHIFT = 40` (`kcore/src/job.rs:470`), and `swap_attach` refuses `pager >= 1 << 20` (`ksys/src/swap.rs:132`). An
`ObjId` does not fit 20 bits, so the inventory's H1a (the id is the `ObjId`) is rejected; the number stays and the object is
carried beside it.

**Id to object with no table (F1 goes).** Nothing looks a pager up by number:
- `Vmos::create_pager_in` (`kcore/src/aspace.rs:3781`) records the pager's `ObjId` beside its number; `pager_of` (`:3798`)
  returns `(pager, key, obj)`.
- `kcore::aspace::PagerNeed` (`kcore/src/aspace.rs:109`) gains `obj: u64` (the raw `ObjId`), set where the family makes a need;
  0 for `FENCE_PAGER`, `LOOK_PAGER` and `ROOM_VMO` needs (a room wait names its area by number and finds it in `AREA_*`).
- The swap areas: `static AREA_OBJ: [AtomicU64; AREAS_MAX]` and `static AREA_NO: [AtomicU64; AREAS_MAX]` (8 slots).
  `swap_attach` claims a slot by compare-and-swap of `AREA_OBJ[i]` from 0 to the object (`AcqRel`), then stores `AREA_NO[i]`
  (`Release`). A reader loads `AREA_OBJ[i]` (`Acquire`), then `AREA_NO[i]`, then `AREA_OBJ[i]` again and skips the slot if it
  changed or `AREA_NO` is still 0. The area's death clears `AREA_NO[i]` then `AREA_OBJ[i]` (`Release`). No lock: attach and death
  are one CAS each, and a reader that reaches a dead area's object finds `alive == false` under its `OBJ`. A swap slot's area number
  is mapped to its object by a scan of the eight slots.
- **The pagers of a job** (review M4: the iteration that replaces the pager table for the dead-pager scan and the tests): each payer job's ledger
  record (LGS3's `JobRec`, under its per-job lock) gains `pagers: ObjList`, a list of the job's live pager objects' `ObjId`s, the same structure ORG2
  gives `pressure_objs` (room reserved with the pager's own charge at `pager_create`, so the insert allocates nothing under the lock, KT9). Inserted by
  `pager_create` after the object exists (the job's lock alone), removed by `pager_destroyed` (the job's lock alone). A walk (`next_pager(job, after)`)
  copies up to 16 `ObjId`s with their generations under the job's lock, lets it go, then takes each pager's `OBJ` with a generation check. Jobs are
  walked by index (`MAX_JOBS`, the job heads), one job's lock at a time. `pager_leftovers` (M47) and the dead-pager scan (section 3) use it.

**The waiters (F2, F3, F4) on the waiter's own stack.** `pager_wait` (`kernel/src/user/waits.rs:705`) builds a `PagerWaiter` in
its own frame: `{ tid, vmo, page, req: u8 (0 none, 1 unsent, 2 sending), result: AtomicU32 (0 waiting, 1 supplied, 2 + status
code: failed), links }`. It is linked and unlinked only under the pager's `OBJ`, and never outlives the frame: the wait's exit
always unlinks it or finds it unlinked by an ender. The list is a new `klock::waitlist::WaitList` (intrusive, doubly linked,
pinned nodes; its `unsafe` stays in `klock`, which already runs Miri, loom and shuttle). The rules stay pure in `kcore::pager`, as
functions over a `trait Waiters` (an abstract sequence), so `Pagers`' host tests run against a `Vec` model and the real list:
- **once per page**: the first waiter of `(vmo, page)` links with `req = unsent`; a later one finds a linked waiter of the same key
  and links with `req = none`. "Requested" stays derived (a linked waiter names the page).
- **oldest first**: the FIFO is the order of the requests.
- **cancel** (killed, interrupted): unlink; if the node's `req` was `unsent` or `sending` and another waiter of the page is linked,
  that one takes `unsent` (as `Pagers::cancel` keeps a request while someone waits, `kcore/src/pager.rs`).
- **end** (`supply`, `fail`, `destroy`, T317's shrink, a swap answer, `wake_room`): matching nodes are unlinked, `result` stored with
  `Release`, their ids copied into a 16-entry array on the ender's stack; the ender lets the `OBJ` go, wakes them
  (`wake::wake_ids`, `kernel/src/user/wake.rs:217`), takes the lock again for the next 16, until none matches. The ender never
  touches a node after letting the lock go. **Every ender takes the pager's `OBJ` only after its family section has ended** (review minor 9):
  `supply` moves the frames in the family's sections, lets the family's `VMO` go, then takes the pager's `OBJ` (P7); T317's shrink
  (`vmo_set_size` shrinking a pager-backed VMO) ends its family section first and then, for the pages it removed, takes the pager's `OBJ` to end
  their waits; the swap stage's answer (`swap_done`) ends the family section that records the page and then takes the area's `OBJ`. No ender takes
  a pager's `OBJ` inside a family's `VMO` (the order puts `OBJ` first; amendment (l) allows `VMO` under `OBJ`, not the reverse).
- There is **no woken list (F4 goes)**: `wake_pager_waiters` (`waits.rs:688`, M26) and `Pagers::has_woken` are deleted, and with
  them P16's input to `CLEANUP_HINT`.
- **No room is reserved**: `Pagers::reserve_room` and T248's reservation at thread creation are deleted. A wait can no longer fail
  for want of memory.

**The swap state (F5)** is in the area's box under its pager's `OBJ`: `room_check`, `room_area`, `wake_room`
(`ksys/src/swap.rs:414`, `:425`, `:260`), `out_stage`, `answer`'s `out_done` and `in_done`, `in_begin`, `mark_sent`, `has_unsent`,
`writes_all`. `wake_room` ends the room waits (`vmo == ROOM_VMO`) of every area as today, one area's lock at a time. `swap_out_stage`
walks `AREA_OBJ` and takes each candidate's lock in turn for `cover && free_index && has_room`. The ledger's cover and room tests are
LGS2's (atomic, on `main` since `ledger-scale`).

**A process's end and a thread's interrupt, with no lock.** Built before this epic: ORG4's `AsCell::killed`/`exit_code` (with the derived
`ending()`), written before the attention bump (it answers O3: the attention word encodes no state), and TTB3's per-thread interrupt flag
(`interrupt_pending_own()`, `set_interrupt(tid, on)`), reached with no `TT` and no `THREAD`. This ticket only reads them: `pager_wait`'s `ready`,
`swap_make_room`'s and `pager_wait`'s kill checks, `ksys::pager`'s interrupt checks. Nothing about them is built here.

## 2. The two-step pairs

- **P6 (a request written once).** Two `OBJ` locks of different objects at once are allowed only in ascending `ObjId`
  (`klock::Class::allows_two`) and the channel write takes the pair's two, so the write is **not** made under the pager's lock.
  Fix (b), a claim: the flusher (`pager_flush`, `swap_flush`, `ksys/src/pager.rs:416`, `:458`), under the pager's `OBJ`, takes the
  oldest node with `req = unsent`, sets `req = sending`, copies the request, lets the lock go; writes with a new
  `kcore::ipc_hot::kernel_write(cells, end_obj, data, jobs)` (the checks of `channel_write_checks` minus the table and handles, then
  the enqueue with none; the pair's `OBJ`s, `PORTQ` if a port is bound, the message's charge); takes the pager's `OBJ` again and, if
  the node is still linked, sets `req = none` (written) or back to `unsent` (full, or no room in the pager's job: the request waits,
  as today). If the node left meanwhile, a failed request is put on the next waiter of the page, if any. A flusher that finds the
  oldest request `sending` stops (order kept). A swap area's I/O slots carry the same claim (`Io::sent` becomes `0 unsent,
  1 sending, 2 sent`).
- **P7 (the lost wake-up).** `pager_wait_begin` (`ksys/src/pager.rs:578`) holds the pager's `OBJ` across `alive`, the page's
  presence in its family (`still_needed`, `swap_still_needed`, under `VMO`, which comes after `OBJ` in 3.3) and the link. The
  supplier moves the frames in its family's sections and **then** takes the pager's `OBJ` to end the waits
  (`pager_supply_finish`, `:289`). A waiter that looked before the move is linked before the ender's scan; one that looked after
  finds the page and does not link. The sleep is ODV1's `thread::wait_prepared(ready, register, deadline)` (the plan's one prepare-first sleep;
  no second is added): `register` is the link under the pager's `OBJ` above; `ready = node.result != 0 || own_cell.ending() & 1 != 0 ||
  (in_call && thread::interrupt_pending_own())`: atomics only, no `TT`, no `OBJ0`. **Every pager wait has a 10 ms deadline** (re-review major 4:
  today only a wait with an unsent request has one, `waits.rs:738-746`, the rest wait to `u64::MAX`): each tick re-tries an unsent request (under the
  pager's `OBJ`, as today) and looks for the pager's death (section 3). It costs one wake per waiting fault per 10 ms, which is little next to the
  pager's own round trip. Chosen over a lift of the memory worker because it needs no new lift registration per waiting fault and answers the
  waiter whatever the worker's priority and whoever else is running.
- **P15 (a dead pager).** `alive = false` under the pager's `OBJ` before anything else of the death; a waiter, flusher or notice that
  finds it false answers `PEER_CLOSED` or drops the request. `end_obj` is never written after the `ktable` close: the claim reads
  `alive` under the lock, and destruction clears it before it closes the handle.
- **P16.** Closed by ORG1 (no `CLEANUP_HINT`, no `cleanup_due`) and this ticket (no woken list, `has_woken` deleted): nothing is left to edit.
- **P17 (the room wait).** `room_check` and the link of a `ROOM_VMO` node are one hold of the area's `OBJ`; `wake_room` ends them under
  the same lock: fix (a).

## 3. A pager's death and destruction, off the call tail (owner answer 1; review M4, M3)

What ORG1 left: no peer-close log, no tag and no lock; a counter per kind, `DEAD_PEERS[CLOSE_PAGER]`, bumped by `peer_gone` in the destroying take of the
pager's channel end, and reported in `Dying::step`'s result (`StepOut::dead_peer`); `notify()`'s counter-gated `reap_closed_channels`, which scans the
pagers through `next_closed_pager` (the pager table this ticket deletes).

- **Its channel's reader went.** The payer of a dying list (ORG4's `call_end`, a teardown, the collector) that gets `dead_peer(CLOSE_PAGER)` from
  `Dying::step` queues the static item **`PAGER_DEATHS`** on ODV1's `deferred::MEMORY` (`queue_and_kick`, no lock held there; legal under any lock
  anyway). `PAGER_DEATHS`'s run: `if DEAD_PEERS[CLOSE_PAGER].swap(0, Acquire) == 0 { return Done }`; else walk every job's `pagers` list (section 1,
  16 at a time, one job's lock at a time, never with a pager's `OBJ`), and for each pager: under its `OBJ` read `alive` and `end_obj`, let it go;
  `channel_peer_closed(end_obj)` (one take of the end's `OBJ`); if closed, under the pager's `OBJ` with the generation re-checked: `alive = false`,
  every waiter ended (16 at a time, woken with the lock let go); for an area, `swap_died` (its window's family `VMO` sections: I/O undone, window
  unpinned; the ledger's credits are LGS3's atomics; frames through the caches); then the `AREA_*` slot cleared. A peer that dies during the walk bumps
  the counter again and queues the item again (no loss). Cost: a walk of the pagers only after a pager's reader died, as ORG1's scan. **No `OBJ0`.**
  `notify()`'s `reap_closed_channels` is deleted (nothing runs on another call's tail).
- **The waiters do not wait for the worker** (review M3: the memory worker runs at priority 8 with no lift for them): `pager_wait`'s 10 ms tick
  (every waiter has one, section 2 P7) reads the end's PEER_CLOSED (`end_obj`, one `OBJ` take of the end after the pager's is let go); if it is set, the waiter ends its pager's
  waits itself as above (`alive = false` under the pager's `OBJ`, the others woken) and queues `PAGER_DEATHS` for the area's I/O. A waiter or flusher
  whose own write finds the peer closed does the same. So a dead pager's waiter is answered within 10 ms of the death whatever the worker's priority.
- **Its last handle went** (`user::destroyed`'s `Pager` arm, ORG1; M45): `ksys::pager::pager_destroyed` takes the body by value, does the above,
  removes the pager from its job's `pagers` list, and closes the kernel table's `end` handle (ORG4's `HT` 0). It opens no `OBJ0` section: the arm's
  section goes (it runs under ORG5's `object_cleanup` path).
- Deleted: `ksys::pager::reap_closed_channels`, `next_closed_pager`, `closed_pagers_indexed`, `notify`'s pager reap and `wake_pager_waiters`.
- **Census:** `PAGER_DEATHS` runs under `memory_worker`. Its takes (`OBJ`, a family's `VMO`, the per-job lock, refills) are of no covered class, so
  `memory_worker` gains no row from it.

## 4. Readers

- A waiter reads its own `result` with `Acquire` after it wakes: one word, never torn.
- `swap_attach` publishes the area (`Release`) after its box is complete; a reader that sees the slot sees the whole area.
- `alive`, `waiters`, `area` are read only under the pager's `OBJ`.
- `killed` (ORG4) and the thread's interrupt flag (TTB3) are single words; a reader may see a kill a moment late, which only delays the wake by the
  attention protocol's kick (unchanged).

## 5. Allow-list

The calls' handle sections stay until OMM3, so no call row leaves here. **The pager waits take no `OBJ0` after this ticket** (`pager_wait`,
`pager_after_call`); the copying calls' rows that ORG4 relabelled `to go: OMM2` stay for their fence waits until OMM2. `notify`'s pager reap leaves
`object_cleanup`. The `OBJ0` **Sites** count drops by the takes deleted, about 16, stated exactly in the PR: `wake_pager_waiters` (1), the pager reap
(1), `user::destroyed`'s pager arm (1), `pager_wait`'s eight `any_state` and one `bkl::ensure` (9), `swap_make_room`'s swap reads (2).

## Acceptance, written first

- **Host model** `kcore/tests/pager_waitlist.rs` under loom and shuttle: two waiters of one page, a supplier, a canceller and a
  flusher on separate threads, with a fake channel that counts writes. Properties: one write per page however many wait; every
  waiter ends exactly once; no waiter that linked before the supplier's end stays linked after it; a waiter that looked after the
  move does not link; a failed write leaves the request on a linked waiter. Negative controls, each must fail: the supplier ends the
  waits before it moves the frames; the waiter links without the presence check under the same hold; the flusher writes without the
  `sending` claim.
- **Host model** of `klock::waitlist` under Miri and loom: link, unlink and end-and-collect from two threads; the loom model frees the
  node as soon as its owner sees `result != 0`, and Miri finds no use after free.
- **Suite** `pager_request_once_per_page_on_four_harts`: four threads on four harts fault the same absent page of a user pager's VMO;
  the pager reads exactly one request; all four resume. **Suite** `pager_death_runs_off_the_call_tail`: a pager's channel reader
  closes while a thread on another hart waits **with its request already sent**; the waiter takes the PAGER exception within 100 ms (its 10 ms tick,
  whatever the worker's priority: a hog thread at priority 20 runs on every hart meanwhile, and the waiting thread runs at priority 30, above the
  hog, so that it, not the worker, is what the test measures), and the census cells (`OBJ0`, `CHANNEL_READ`) and (`OBJ0`, `object_cleanup`)
  do not move for a third, unrelated thread's 1,000 reads made meanwhile.
- **Host model** `kcore/tests/dead_pager_scan.rs` (shuttle): pagers created and destroyed in two jobs while their ends die and the scan runs; every
  dead pager is found by the run that follows its bump, or by a waiter's tick; none is found twice. Negative control: the counter stored instead of
  swapped (a death lost).
- The pager, swap, writeback, notice, interrupt and memd suites stay green (CI).

**Review.** **Fable**, in this PR (a new intrusive list with `unsafe`, a new sleep primitive, the claim protocol, two `OBJ` users).
**PR.** One PR into `epic/obj0-memory`.
