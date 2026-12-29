---
id: WN1
kind: slice
title: "A wake that finds no room in an answer goes on that answer's own chain through the observer records; the scan of every record goes"
area: ipc
horizon: long
complexity: H
change_risk: H
epic: signals
blocked_by: []
refs: [Q-FA9, SGN0, CONCURRENCY, OSP4, KT9]
---

## Today

`Obs::collect` (`kcore/src/observe.rs:3119-3134`) puts a woken thread's id in `ans.notify.threads`. With no room it flags the record owed
(`RecArena::set_owed`, `obsrec.rs:462`), counts it (`ObsCounters::owed`) and sets `ans.owed`. The caller then runs `Shared::take_owed`
(`kcore/src/object.rs:2113-2126`), which walks **every** record. Seven kernel sites do so: `call.rs:351-352`, `collector.rs:397-398`,
`hot.rs:456-457` and `492-494`, `pagers.rs:200-201` and `276-277`, `wake.rs:89-91`. That is a scan of a whole class on a wake path, which
SGN0's antipattern list forbids, and WN3 would make it the normal path of a wait (a wait's own section has no room for thread ids).

## The change

1. **Two fields in `obsrec::Cell`** (`obsrec.rs:93-120`), beside `refile_next` and `refile_queued`, which are the same pattern:
   `wake_next: AtomicU32` (NIL) and `wake_queued: AtomicBool`. They are **not** part of `Rec`: `RecArena::set`, `Rec::fresh` and
   `obs_retire` never touch them. `RecArena::grown` debug-asserts no record is queued. The cell grows from 80 to 88 bytes; update the
   size comment and `hview.rs:196` if it names the size.
2. **`Answer`** (`observe.rs:722-749`) loses `owed: bool` and gains `wake_head: u32, wake_tail: u32` (NIL). It is a chain of records in
   arrival order, private to this answer.
3. **`collect`** keeps its first two branches (room in the vector; the registry's own answer growing by one). The third becomes:
   `if !recs.wake_queued(rec).swap(true, AcqRel) { recs.wake_next(rec).store(NIL, Relaxed); append at wake_tail }`. When the swap
   returns true the record is already on some answer's chain: do nothing more. That owner's delivery clears the flag before it wakes,
   so its wake comes after this match wrote its word and unlinked the record, and the thread sees it.
4. **Delivery**: `Answer::drain_wakes(&mut self, recs: &RecArena, f: &mut dyn FnMut(Tid))`. For each record from the head, in this
   order: read `wake_next`; swap `wake_queued` to false (`AcqRel`: a `Release` store loses a wake, the loom model); read the record's thread now (`recs.thread(i)`); if it is not
   `u64::MAX`, call `f`. Then head and tail are NIL. The thread is read at delivery, not at collection: a record retired and handed to
   a new thread meanwhile gets a spurious wake, which every waiter tolerates (`thread.rs:3352-3353`).
5. **Replace all seven sites** with `ans.drain_wakes(shared.recs(), ...)`, called unconditionally after the vector's wakes, with the
   same wake function each site uses today (`wake_many`, `wake_many_quiet`, `wake_ids`). In `wake_answer` (`call.rs:333-356`) a
   chained record is woken with `wake_many_sync` when `sync` is set, as the vector's are.
6. **Delete**: `Shared::take_owed`, `Answer::owed` and `clear_owed`, `ObsCounters::owed`, `take_owed_one`, `RecArena::set_owed`,
   `take_owed`, `is_owed`, `Cell::owed`, and the owed lines of `obs_retire` (`observe.rs:644-646`). `ObsCounters::lost` stays.
7. **`Answer::clear`** (`observe.rs:922-928`) debug-asserts the chain is empty and does not reset it. `Answer::is_empty` counts a
   non-empty chain as not empty. `shrink_room` leaves the chain alone.
8. Rewrite the module comment's paragraph "The room of a caller's answer, and the bound" (`observe.rs:24-32`).

## Races, and why each is safe

- **Two collectors, one record.** A record is on one object's list; a collector unlinks it under that list's lock. A second collection
  needs the thread to have registered again, under another lock. The swap on `wake_queued` decides which chain owns the record;
  only the winner writes `wake_next`.
- **Owner draining while another collector links the same record.** The owner reads `wake_next` before it clears the flag, so a
  collector that wins the flag afterwards cannot change what the owner follows.
- **Retire while chained.** `obs_retire` pushes the record on the free stack through `free_next`, a different word. The flag stays
  set until the owner drains it.
- **Interrupt answers** (`Answer::with_room`, X8): a chain append allocates nothing and takes no lock, so it is legal there.

No new lock. No ordering stronger than the two swaps' `AcqRel` (claim and clear).

## Not to do

Do not remove the vector (`notify.threads`) or `Answer::fit`'s thread room: sections that have room keep the fast path and the host
tests that read `answer.threads()` stay as they are. Do not add a global list or a per-hart list. Do not wake under an object lock.

## Acceptance

Write the tests first; each fails before the change.

- **Host, `kcore/tests/observer_model.rs`:** `a_wake_past_the_room_is_chained_and_delivered_once` (an answer with room for 0 threads,
  three matches: three wakes in arrival order, chain empty after); `a_record_matched_twice_before_delivery_is_woken`;
  `a_retired_record_on_a_chain_wakes_nobody_it_should_not` (retire, admit another thread on the record, drain: the wake goes to the
  new thread or to none, never to a freed id).
- **Host, concurrency (`observer_concurrency`, shuttle, and the loom `latch` build):** two answers and one record registered, matched,
  re-registered and matched again while the first drains: no wake lost, no chain corrupted. **Negative control:** feature
  `fault-wake-chain-no-flag` (the append skips the swap) makes this test fail; CI runs it as the other `fault-` controls are run.
- **A test that the scan is gone:** `Shared::take_owed` no longer exists (the build is the check), and
  `scripts/lock_census.py check` passes.
- **Suite, at `-smp 2` and `-smp 4`:** the existing wake tests pass unchanged; new `wakes_past_an_answers_room_all_arrive` (64 threads
  waiting on one event, signalled by a call whose section was fitted before they were admitted).
- One lock-census boot (`make os-ktest-4`, TESTING rule 4).
- **Fable review, own PR** (kernel, concurrency).
