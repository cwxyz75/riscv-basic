---
id: ORG1
kind: slice
title: "obj0-registry 1: destruction without shared lists: a call's dying list instead of the release list, no graveyard (the destroyer cleans up), the removed-handle notes and the wakes in the call's answer, the peer-close logs as counters"
area: kernel
horizon: long
complexity: H
change_risk: H
epic: obj0-registry
blocked_by: [ODV1]
refs: [ORG0, OD326, OD329, LA3, LA7, KT9, SW1, L21c, KSC4, T206, T308, SCHED-SMP-SPEC, docs/records/notes/2026-12-08-obj0-inventory-registry.md, docs/prompts/lock-audit.md]
---

**What.** The registry's shared lists that every destruction writes and every section end reads (LA3 K3, K4, K7, K8, K9, K10, K20, K6, and
`obs.ans`/`spares` of K22) leave `Registry`. After this ticket no destruction pushes onto a registry-wide list, and no call does cleanup work that another
call left: owner answer 1 (Q-TAILDRAIN (a)) says nothing runs on an unrelated call's tail. Calls still hold `OBJ0` around their bodies until ORG4; this
ticket makes the state safe to reach without it. `K5` (`credits`) and `Shared::credits_owed` are already gone with LGS3 ("credits are immediate"); if they
are not, stop and file a decision item.

## 1. The release list (K8 `work`, K9, K10) becomes a per-call **dying list**, intrusive, no lock (pairs P8, P9, P23)

- **Scheme.** When a release takes a slot's count to 0 (`Registry::release_step`, `kcore/src/object.rs:2091`, and `release_hot`, `:3405`), the object is
  published not live and its generation moves on in that take, as today, but the **body stays in its slot** while the references it holds are released.
  The slot is pushed on the releasing call's own `Dying` list, linked through the slot's free-list word (`klock::slotpool::Links`: the word is unused
  while the slot is not free). A dying slot belongs to exactly one call, so the list needs no lock and no atomics beyond the slot's own `OBJ` take.
- **Paying.** `Dying::step(budget)` (new, `kcore/src/object.rs`): take the top dying slot under its `OBJ`; release up to `budget` of the references
  its body holds (each one a `refs -= 1` under that object's `OBJ`; a count that reaches 0 makes that object dying and pushes it on **this** list);
  when the body holds no more, finish the destruction: `leave_queues` per reference as released (in-flight counts, `Shared::infl_out`), the slot's
  queue and bindings, `peer_gone`, `untrack`, the credit (LGS3's immediate credit), `release_slot` (the slot to the epoch retire), and the kind's cleanup
  (section 2) with **no lock held**. Returns true when the list is empty.
- **Who holds a list.** The call context (`CallCx`, ORG4; until then a `Dying` in the `object_call` frame, `kernel/src/user/trap.rs:2250`, and in
  `hot::finish_full`, `kernel/src/user/hot.rs:365`), a teardown (LA6's `teardown_objects` loop keeps one in its frame), the collector thread (its own,
  in `collector::main`), a creating call's `collector::help` round (its own). `HandleTable::close`, `close_bounded`, `replace`, `remove_for_transfer`
  under `HT` only **push** (the count's decrement and, at 0, the publish and push): no body is torn down under `HT`. The loop that pays runs with no
  lock held, a preemption point (`irq::window`) between slices (T206, KW1), and the call returns only with its list empty.
- **Readers.** `owed()` (global) is deleted. A2's `settled` block (`trap.rs:2306`) and B1's loops test the call's own list. `collector::busy` and the
  collector's sleep predicate drop the `owed` term (no call's list is the collector's). `debug_stat` 326 reports a per-hart counter of references pushed
  minus paid (a statistic, summed, may be torn), 333 and 334 (`slices_paid`, `off_path_slices`) per-hart counters summed at the read (K9). K10
  `last_units` is the return value of `Dying::step` (tests only).
- **KT9.** Nothing is pushed anywhere that needs room: `work`, the `leaks` counted for a failed push onto it, and its share of `list_room` go.
  `Shared::list_room` and `note_list_room` keep only `mark_work` (ORG3 removes that too).
- **P8**: closed (no shared list; nobody pays another call's chain). **P9**: the settle block reads the call's own list. **P23**: `Answer::release` is
  pushed on the call's dying list by `finish_full`, as today per call (c).

## 2. No graveyard (K3, K4, `CLEANUP_HINT`, sites C3-C8) (pairs P3, P4)

- `Registry::bury`, `drain_dead`, `recycle`, `has_dead`, `graveyard`, `spare` are deleted (`object.rs:2300`, `:2396-2420`). The kind's cleanup runs
  **in the destroyer's context**, as the last step of `Dying::step` for that object (the VMO's store reference already works this way on the hot path,
  `release_vmo`). `wake.rs:bury` (`kernel/src/user/wake.rs:342`) becomes `user::destroyed(obj)`, called with no lock held, whose arms are each owner's:
  - `Vmo`: `vmofam::release_vmo` (LA5's; no change).
  - `Process` with `kill_on_close`: `request_kill(pid, -2000)` (LA6's), which **always defers** the teardown when called from `destroyed` (pushes on
    `deferred_teardowns`, U8, LA6's state, still under `OBJ0`), and the outermost payer runs `run_deferred_teardowns` after its list is empty
    (`wake.rs:398`, unchanged; it keeps T308's one-level nesting by U10).
  - `Job`: JBO1's arm: the exception end taken out
of the body (JBO2), the head's `obj` cleared and the object's record use released in one take of the job's per-job lock, the parent's `direct`
down (its structure reference released at 1 -> 0, pushed on the destroyer's dying list); the end is closed last, with no lock held.
  - `IoDomain`, `Interrupt` with a vector: 6.3 step 1 at once (`iommu::closed`, `iommu::vector_closed`: the quarantine, under `IOMMU` and `AIA`,
    OD337 (2)), then `deferred::DEVICE.queue_and_kick(&DEVICE_UNIT)` (ODV1 1.1, 1.2: the rest of the destruction is recorded in the IOMMU store as
    `Detaching` or `Revoking` by step 1, so the static item carries no payload; nothing is stored in the dying body, which is gone before the worker runs).
  - wired `Interrupt`, `Exception`, `Pager`: each arm calls its owner's function as today, in its own `bkl::section` where it reaches `UserState` (irq
    owners, exception rooms, pagers: LA4, LA6, LA5 state). Their owners take the sections out: the wired interrupt's (`aia::release` and the owner word)
    ODV3, the pager's OMM1, the exception's OLF4.
  - **Census:** `user::destroyed` runs under ORG5's `object_cleanup` path (kept from ORG5's wrap of `bury`): its arms' `OBJ0` takes are on
    `OBJ0 object_cleanup` (to go: OLF4, the last arm), its `AIA` and `IOMMU` takes on `AIA`/`IOMMU object_cleanup` (`exception 3, OD337`), whoever the
    destroyer is (a close, a teardown, a job kill, the collector, a call's `Answer::release`).
- `cleanup_dead`, `cleanup_dead_held`, `notify_held`'s cleanup call, `CLEANUP_HINT`, `cleanup_due`, `QUIET_NOTIFIES` and U9 `kernel_cleaning`
  (`begin_cleaning`, `end_cleaning`) are deleted (`wake.rs:263-340`). `notify()` keeps only the two reaps (counter-gated, section 4: the pager reap and
  the job-channel reap, each under ORG5's `object_cleanup` path) and `heap::service`.
- **P3**: gone with the graveyard. **P4**: gone with the hint (no call reads another call's cleanup).

## 3. Removed-handle notes (K7) and the section's answer (K22 `ans`, `spares`) (pairs P1, P7)

- `Registry::gone`, `handle_gone`'s push and `take_gone` (`object.rs:1642-1665`) go: `handle_gone` writes the note into the **answer of the caller**
  (`Answer::gone`, which the hot path already uses; room `MAX_MSG_HANDLES` prepaid by `Answer::fit`; a teardown's answer is fitted for
  `TEARDOWN_HANDLES`). The call's end (`user::call_end`, new in `kernel/src/user/wake.rs`, replacing `collect_wakes`' work for calls) runs
  `end_bindings_made_through` (`kcore/src/ipc.rs:3745`) over its own answer's notes, then delivers its wakes. **P1**: the window in which a binding
  outlives its handle is the call's own, as on the hot path today (c); the race "bind through the handle after the count was read" stays **held by
  `HT`**: `port_bind` keeps taking the caller's `HT` around `bind_checks` .. `bind_add`, and every removal takes it.
- `Observers::ans` and `spares` (`kcore/src/observe.rs:356-359`) leave the registry. The legacy sections (anything still under `OBJ0` after this
  epic) use **one section answer in `UserState`** (`s.ans`, with its spares), guarded by `OBJ0` exactly as the registry's was: there is one `OBJ0`
  holder, so one answer (the last epic deletes it with `UserState`). `UserState::objs` is reached as `s.objs()`, an `ObjsCx { reg: &Kobjs, ans: &mut
  Answer }` whose methods keep today's names; every `&mut Kobjs` method that settles takes the answer through it. A converted call (ORG4) brings its own
  answer, taken from the hart's `cold_ans` slot the way `hot::take_answer` does (`kernel/src/user/hot.rs:296`: take out of `percpu`, a new one if
  another thread on this hart holds it, `fit` before any lock, given back at the end). **P7**: closed by (c) (an answer per call, or the one holder's).
  **P7b**: the spares stay with the section answer only.

## 4. The peer-close logs (K20) become two counters (pairs P6, P9)

- `Registry::closed`, `CloseLog`, `close_watch_reserve`, `close_watch_unreserve`, `closed_take`, `closed_pending`, `closed_overflow`, `close_armed`
  are deleted (`object.rs:2162-2255`). `peer_gone` (`:2209`), in its pair take, stores PEER_CLOSED in the survivor as today and, if the survivor
  is watched, does `DEAD_PEERS[kind].fetch_add(1, Release)` (two `AtomicU64` in `Shared`) and reports `kind` in `Dying::step`'s result
  (`StepOut::dead_peer`), which the payer passes on with no lock held (OMM1 queues `PAGER_DEATHS` there). `watch_ended` goes (nothing is armed).
- The reapers swap the counter: `reap_closed_channels` (`ksys/src/pager.rs:677`) and `reap_closed_job_channels` (`ksys/src/exception.rs:1150`) run
  `if DEAD_PEERS[kind].swap(0, Acquire) != 0 { scan }`, where scan is today's overflow branch (every pager's end, `next_closed_pager`; every job whose
  head's `exc_state` bit 0 is set (`with_channel` > 0 first), the end read under the job object's `OBJ` (JBO2), `next_closed_job`), each checked with `channel_peer_closed`. A peer that dies during the scan bumps the counter again, so the next
  reap looks again (no loss). Cost: a scan of the pagers or of the jobs with exception channels, only after such a peer died (a pager's death; an
  exception channel's close, administrative by owner answer 2). Steady state: one atomic load per `notify`, no lock. KSC4's "a close costs what closed"
  is traded for no lock and no capacity (recorded in the OD row).
- `pager_create` and `job_exception_channel` / `process_exception_channel` stop reserving watch room. **P6**: closed (no log, no `armed`). The owner's
  check that the watched object is alive stays (c). **P9**'s reap part: as above.

## 5. Small fields

- K6 `short_binds`: an `AtomicU32` in `Shared` (a defect counter, Relaxed).
- `hot_ok`'s `close_watch().is_none()` (`object.rs:3383`) and the hot path's "watched survivor goes cold" in `take_with_peer` stay: a watched end is
  still destroyed on the full path, now because the counter bump is made there (keeps the hot path unchanged).

**Locks.** No new lock and no new class. Taken: the slot's `OBJ` (per take, as today), `PORTQ` under it for a port's queue; the dying list itself
none. Nothing is taken in IRQ context that was not before.

**Allow-list.** No row of any class leaves or is added in this ticket: the calls still hold `OBJ0` until ORG4, and the burials' `AIA` and `IOMMU` takes
already left the call paths in ORG5 (they are on `object_cleanup`, `exception 3, OD337`). The PR checks in its gate census that no burial take is back on
a call path.

**Requirements from other epics (fix plan, 2026-12-08).** Collected from the planners' cross-epic notes and the review; each is part of this ticket.
- **The burials**: their device arms queue `DEVICE_UNIT` to ODV1's worker after step 1 (section 2); their census path is ORG5's `object_cleanup`. This
  supersedes the earlier "16 row pairs leave in this PR" and "5 rows" texts: ORG5 moved them.
- **For the lifecycle epic**: `request_kill` called from `user::destroyed` always defers, and the outermost payer runs the deferred teardowns under ORG5's
  `thread_end` path (OLF3 replaces that with `deferred::TEARDOWN`); a teardown keeps its own dying list.
- **For the memory epic (OMM1)**: the peer-close counter's bump (section 4) is what OMM1 hooks the pager's death to: `peer_gone`'s bump for `CLOSE_PAGER`
  is reported in `Dying::step`'s result (`StepOut::dead_peer(kind)`), so the kernel's payer can queue an item for it with no lock held. Until OMM1,
  `notify()`'s counter-gated `reap_closed_channels` scans the pagers through `next_closed_pager` as today. The `Pager` arm of `user::destroyed` runs
  `pager_destroyed` in the closer's context under `object_cleanup` (OMM1 takes its section out).

**Acceptance, written first.**
- Host, `kcore/tests/dying_list_concurrency.rs` (loom and shuttle): two callers each close the last handle of one end of a pair of channels whose
  queues hold handles to each other and to a third object, and release on two threads; every object is destroyed exactly once, no reference is lost or
  paid twice, each caller's list is empty when it returns, the in-flight count ends at 0. **Negative control** `fault-dying-shared`: one global list
  with a take-out-and-put-back (today's `release_step` shape, P8) loses a reference under shuttle.
- Host, `kcore/tests/sweep_slices.rs` and `teardown_chunks.rs` updated: a chain of 10,000 is paid in slices of `RELEASE_UNITS` by its own caller.
- Host, `kcore/tests/closed_log.rs` rewritten: a watched peer destroyed on one thread while the reaper swaps on another; the reaper finds the dead end
  in this reap or the next, never misses it. Negative control: the counter stored instead of added (a bump lost) fails.
- Suite `destruction_cleans_up_in_the_closer`: a process closes the last handle of a VMO and of a pager on one hart while another process loops
  `object_signals`; the census rows (`debug_stat` 351) of `OBJECT_SIGNALS` for `VMOSTORE`, `IOMMU`, `AIA` do not rise (no cleanup on the unrelated call).
  Fails today (the cleanup runs on whichever call finds `CLEANUP_HINT`).
- The suite's leak oracle, `bomb`, the teardown tests and `kill_tree` stay green.
- Docs in place, in this PR: `docs/reference/INVARIANTS.md` KT9 (no release list or graveyard to reserve room in: a destruction pushes nothing),
  OW1 (the peer-close counters), WO1 (the section answer and the call answers), SW1/IF1 where they name the release list.

**Review.** **Fable**, in this PR. **Smoke checkpoint by hand after it merges** (ORG0 names this slice the riskiest).
**PR.** One PR into `epic/obj0-registry`.

**Left open by the first PR (#963, OD353 (6)).** Ticket section 3 is not built: the removed-handle notes (`Answer::gone`), `Observers::ans`/`spares` and the one `UserState` section answer
(`ObjsCx`, `wake.rs::call_end`) are still in the registry. Moving them touches about 1,400 call sites and changes no behaviour before ORG2 to ORG4; it is the first step of ORG2.
Also open: a count of outstanding shells in `Shared` for the leak oracle, a "collector is paying" term in `collector::busy()`, and a reserved slot for `request_kill_deferred`
(the Fable review's findings 2, 3 and 6).
