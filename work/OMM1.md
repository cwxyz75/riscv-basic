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
refs: [OMM0, OD326, OD312, OD316, OD276, OD284, OD254, T248, T317, T324, KSC2, KSC4, MM9, PG1, SCHED-SMP-SPEC, KERNEL-V1-SPEC, docs/records/notes/2026-12-08-obj0-inventory-memory.md, docs/prompts/lock-audit.md]
---

**What.** LA5's F1 to F5, F11, F12, the pairs P6, P7, P15, P16, P17, and the two reads every memory wait makes under `OBJ0` today
(`killed_now`, `interrupted_now`). Today the pagers' waits, unsent requests, woken list, swap areas and id table are fields of
`UserState` (`ksys/src/state.rs:100`, `:129`, `:131`), and the lost-wake protection of a pager wait is `OBJ0` itself
(`thread::wait_deadline_private`, `kernel/src/thread.rs:2261`: "`ready` runs ... with the big lock held"). After this slice no pager
or swap state is read or written under `OBJ0` and no correctness argument leans on it. The calls that reach that state still open
`OBJ0` sections for their handles (OMM3 removes those).

SCHED-SMP-SPEC amendment 2026-12-06 (e): "pagers ... are under their own objects' locks". This slice builds that: **the lock of a
pager's state is the `OBJ` lock of its pager object** (one instance per pager; a swap area is a pager, so also one per area; owner
answer 4). **No new lock class.** It is never taken in interrupt context.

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
- Tests and the peer-close log's fallback (`pager_leftovers`, `closed_pagers_scan`) walk the registry's live objects of kind
  `Pager` (the registry epic's iteration).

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
  touches a node after letting the lock go.
- There is **no woken list (F4 goes)**: `wake_pager_waiters` (`waits.rs:688`, M26) and `Pagers::has_woken` are deleted, and with
  them P16's input to `CLEANUP_HINT`.
- **No room is reserved**: `Pagers::reserve_room` and T248's reservation at thread creation are deleted. A wait can no longer fail
  for want of memory.

**The swap state (F5)** is in the area's box under its pager's `OBJ`: `room_check`, `room_area`, `wake_room`
(`ksys/src/swap.rs:414`, `:425`, `:260`), `out_stage`, `answer`'s `out_done` and `in_done`, `in_begin`, `mark_sent`, `has_unsent`,
`writes_all`. `wake_room` ends the room waits (`vmo == ROOM_VMO`) of every area as today, one area's lock at a time. `swap_out_stage`
walks `AREA_OBJ` and takes each candidate's lock in turn for `cover && free_index && has_room`. The ledger's cover and room tests are
LGS2's (NOTES (e)).

**A process's end (O3) and a thread's interrupt, with no lock.**
- O3, answered from the code: no. The attention word (`kcore/src/attention.rs:37`) is a counter bumped after any mark (kill, stop,
  suspend); it says "look again under the lock" and encodes no state. So `klock::aslock::AsCell` (`klock/src/aslock.rs:134`) gains
  `ending: AtomicU32` (bit 0 killed, bit 1 exit code set; reset by `arm`, which reuses pooled cells). Written with `fetch_or(Release)`
  **in the same sections that set the fields, before the attention bump**: `kernel/src/user/wake.rs:508` (`exit_code`), `:523`
  (`killed`), `kernel/src/user/lifecycle.rs:827`, `:833` (`exit_code`), `:850` (`killed`). Read with `Acquire`
  (`AsCell::ending()`). `Process::killed` and `exit_code` stay (LA6's) and agree with it.
- `UThread::interrupt` moves into the kernel thread record: `KThread::interrupt: AtomicBool` (`kernel/src/thread.rs:107`), read by
  `thread::interrupt_pending(tid)` and changed by `thread::set_interrupt(tid, on) -> bool` (a swap; `INTERRUPT_FLAGS` is incremented or
  decremented by the swap's outcome, `fetch_add`/`fetch_sub`, replacing `n_interrupts` and `sync_interrupts`). Both take `TT` to
  find the record (TTB1's class and TTB1's to remove). Every use site changes: `ksys/src/state.rs:643`, `:647`, `:752`, `:813` to
  `:828`; `ksys/src/wait.rs:979` to `:984`, `:1243` to `:1251` (these get a `&dyn Fn(Tid, bool) -> bool` for the swap);
  `kernel/src/user/mod.rs:697`, `:705`; `waits.rs:956`; `lifecycle.rs:871`, `:875`, `:880` to `:885`, `:928`; `calls.rs:2043`.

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
  finds the page and does not link. The sleep is new `thread::wait_prepared(ready, deadline)`: `cow_sync()` and `suspend_blocks()`
  first (as `wait_deadline_futex` does, their own takes theirs), then `prepare_block_on`, `ready()`, the sleep, as
  `wait_deadline_futex_quiet` (`kernel/src/thread.rs:2322`), interrupts off, **no `bkl::section`**. `ready = node.result != 0 ||
  own_cell.ending() & 1 != 0 || (in_call && thread::interrupt_pending(me))`: atomics and one `TT` read, no `OBJ0`. If the registry
  epic built an equivalent for LA3 B5, use it and do not add a second. The 10 ms retry of an unsent request (`waits.rs:740`) stays;
  its look at the claim is under the pager's `OBJ`.
- **P15 (a dead pager).** `alive = false` under the pager's `OBJ` before anything else of the death; a waiter, flusher or notice that
  finds it false answers `PEER_CLOSED` or drops the request. `end_obj` is never written after the `ktable` close: the claim reads
  `alive` under the lock, and destruction clears it before it closes the handle.
- **P16.** `cleanup_due` (`kernel/src/user/wake.rs:269`) loses `closed_pending(CLOSE_PAGER)`, `closed_overflow(CLOSE_PAGER)` and
  `pagers.has_woken()`.
- **P17 (the room wait).** `room_check` and the link of a `ROOM_VMO` node are one hold of the area's `OBJ`; `wake_room` ends them under
  the same lock: fix (a).

## 3. A pager's death and destruction, off the call tail (owner answer 1)

- **Its channel's reader went.** Today the `CLOSE_PAGER` log (`ksys/src/pager.rs:154`) is reaped by `notify_held`
  (`wake.rs:277`) on the tail of whatever call comes next. The registry's peer-close watch keeps its log; the tag becomes the pager's
  raw `ObjId`; the site that logs it also queues the static deferred item `PAGER_DEATHS` (the devices epic's interface: "queue a
  work item to the deferred-work thread; the thread runs it under the locks it names"). The item is a static with an atomic
  queued flag: queueing allocates nothing and takes no lock, so the watch (under the channel's `OBJ`) gains no edge.
  **`PAGER_DEATHS` takes:** the registry's log (its own lock, the registry epic's design); per pager, its `OBJ` (`alive = false`,
  every waiter ended, woken 16 at a time with the lock let go); for an area, its window's family `VMO` sections (`swap_died`: I/O
  undone, window unpinned) and the ledger's credits (`JOBS` until LGS3), frames through `FRAME`/`PALLOC` as MLK1 and MLK2 leave
  them; then the `AREA_*` slot cleared. **No `OBJ0`.**
- A waiter or flusher whose own write finds the peer closed marks the pager dead itself (its own discovery: the ends of that pager's
  waits) and queues `PAGER_DEATHS` for the area's I/O.
- **Its last handle went** (`wake.rs:bury`, the `KObj::Pager` arm, M45): `ksys::pager::pager_destroyed` takes the body by value and
  does the above and then the `ktable` close of `end`. It runs wherever the registry epic runs `bury`; it opens no `OBJ0` section.
- Deleted: `ksys::pager::reap_closed_channels`, `next_closed_pager`, `closed_pagers_indexed`, `notify_held`'s pager section and its
  `wake_pager_waiters`.

## 4. Readers

- A waiter reads its own `result` with `Acquire` after it wakes: one word, never torn.
- `swap_attach` publishes the area (`Release`) after its box is complete; a reader that sees the slot sees the whole area.
- `alive`, `waiters`, `area` are read only under the pager's `OBJ`.
- `ending` and `KThread::interrupt` are single words; a reader may see a kill a moment late, which only delays the wake by the
  attention protocol's kick (unchanged).

## 5. Allow-list

No `OBJ0` row leaves the list in this slice (the calls' handle sections stay until OMM3; the census cannot tell sections apart).
The `OBJ0` **Sites** count drops by the takes deleted, about 16, stated exactly in the PR: `wake_pager_waiters` (1), `notify_held`'s
pager section (1), `bury`'s pager arm (1), `pager_wait`'s eight `any_state` and one `bkl::ensure` (9), `swap_make_room`'s swap
reads (2), `thread_interrupt`'s and `take_interrupt`'s flag work where it was the only use (the PR counts).

## Acceptance, written first

- **Host model** `kcore/tests/pager_waitlist.rs` under loom and shuttle: two waiters of one page, a supplier, a canceller and a
  flusher on separate threads, with a fake channel that counts writes. Properties: one write per page however many wait; every
  waiter ends exactly once; no waiter that linked before the supplier's end stays linked after it; a waiter that looked after the
  move does not link; a failed write leaves the request on a linked waiter. Negative controls, each must fail: the supplier ends the
  waits before it moves the frames; the waiter links without the presence check under the same hold; the flusher writes without the
  `sending` claim.
- **Host model** of `klock::waitlist` under Miri and loom: link, unlink and end-and-collect from two threads; the loom model frees the
  node as soon as its owner sees `result != 0`, and Miri finds no use after free.
- **Host test** `klock/tests/aslock.rs`: `ending` reset by `arm`; set-then-bump order (a reader that sees the new attention value
  sees `ending`; negative control: bump first, the model's `fault-attention-bump-first` pattern).
- **Suite** `pager_request_once_per_page_on_four_harts`: four threads on four harts fault the same absent page of a user pager's VMO;
  the pager reads exactly one request; all four resume. **Suite** `pager_death_runs_off_the_call_tail`: a pager's channel reader
  closes while a thread on another hart waits; the waiter takes the PAGER exception within 100 ms, and the census cell (`OBJ0`,
  `CHANNEL_READ`) on a third, unrelated thread's 1,000 reads made meanwhile does not move.
- The pager, swap, writeback, notice, interrupt and memd suites stay green (CI).

**Review.** **Fable**, in this PR (a new intrusive list with `unsafe`, a new sleep primitive, the claim protocol, two `OBJ` users).
**PR.** One PR into `epic/obj0-memory`.
