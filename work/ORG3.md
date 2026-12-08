---
id: ORG3
kind: slice
title: "obj0-registry 3: the collector's state under COLLECTOR alone; triggers and the lift by atomics; the collector sleeps prepare-first; the barrier only greys; the roots walked under the epoch; pressure objects synced by the collector"
area: kernel
horizon: long
complexity: H
change_risk: H
epic: obj0-registry
blocked_by: [ORG2]
refs: [ORG0, OD316, OD324, OD306, KSC6, SFU7, SW1, MM10, T206, T177, LA3, docs/records/notes/2026-12-08-obj0-inventory-registry.md]
---

**What.** The collector's fields of `Registry` (K2 `threshold`, K11-K17 the whole-graph sweep's state, K21 `wanted`, K26 the pass protocol) and
of `UserState` (U16 `off_path_slices`, U17 `root_scan_next`, `root_cursor`, `sweep_grace`) move under the collector's own lock `COLLECTOR` (exception 2,
OD316; in the order by owner answer 13), with atomic mirrors for what calls read. Sites D1-D3 take no `OBJ0`. Calls never take `COLLECTOR` except a
creating call short of room (`collector::help`, exception 2).

## 1. Where each field lives

- **Under `COLLECTOR`** (the `PASS` spin, `kernel/src/user/collector.rs`, extended to a `Collector { pass: kcore::collect::Pass, sweep: Sweep }`):
  K11 `mark_work`, K12 `cursor`, K13 `grey_cursor`, K14 `scan`, K15 `swept`, K16 `roots_pending`, K17 `mark_incomplete`, the K26 words that only the
  collector writes and reads (`leaks_sweeping`, `slices`, `unproductive`), U17 (`root_scan_next` becomes a root cursor `(shard,
  bucket, pid, slot)`, below), `sweep_grace`, and the collector thread's own dying list (ORG1). `kcore::collect::Pass::step` and the sweep take
  `&Registry` (shared) and `&mut Collector`.
- **Atomics in `Shared`** (written under `COLLECTOR` with `Release`, read by calls with `Acquire`, no lock): K2 (`hint_threshold` exists; `threshold`
  goes), K21 (`hint_wanted` exists; `wanted` goes), and new mirrors `began_at`, `ended_at`, `last_freed`, `unfinished`, `leaks_swept`, `lift_for`, `leaks` (the last
  two are also **written by calls**: `ask_and_lift` sets `lift_for` with `store(true, Release)`, `note_leak` does `fetch_add(1, Relaxed)`), and
  `pass_active` (mirror of `Pass::active() || sweep phase != Idle`, set by the collector when a pass or sweep begins and cleared when it ends).
  `Shared::phase` and `epoch` are already atomics. U16 and K9's slice counts are per-hart counters (ORG1).
- A reader may see `ended_at` new and `last_freed` old (two loads): `room_step` reads `ended_at` first with `Acquire`, the collector stores
  `last_freed` before `ended_at` with `Release`, so a reader that sees the new `ended_at` sees its `last_freed`.

## 2. The triggers and `room_step` (pairs P10, P11)

- `collect_due`, `overdue`, `on_pressure`, `on_refusal`, `garbage_possible`, `lift_wanted`, `request_pass_after`, `want_pass`, `room_step`
  (`kcore/src/object.rs:2443-2625`) take `&self` and read and write only the atomics above. `want_pass` is `hint_wanted.store(true, Release)`; the
  caller kicks the collector after its locks (as today). The collector clears `hint_wanted` with `swap(false, AcqRel)` **in the step that begins a
  pass**: a request stored before the swap is covered by that pass, one after it stays for the next (KSC6's rule, kept by the order of the two atomics).
- **P10**'s pass part: `room_step` reads `events`, `unfinished`, `ended_at`, `last_freed` once each, in that order, and decides from those values (b): a
  pass that ends between its loads makes it wait one more round, never answer early. `RoomWait` itself is the call's (ORG4 moves U5 into the call
  context).
- **P11, the lift:** callers no longer call `thread::set_priority` on the collector. `lift_in_section` (`collector.rs`) becomes `ask_lift()`:
  `lift_for.store(true)`, `LIFTS` counted, and the caller kicks. The collector thread, at the start of every unit under `COLLECTOR`, computes
  `lift_wanted(level)` and sets **its own** priority (`set_priority(current, BOOST_PRIO or COLLECTOR_PRIO)` only when it changes; `BOOSTED` is a plain
  field of `Collector`). **Only the collector thread does this** (`main`'s loop checks `thread::current() == COLLECTOR_TID`): `collector::help`, which
  runs one unit on a creating call's thread, never sets a priority (it would set the caller's). One writer of the priority, so flag and priority cannot drift (b). A lift asked while the collector sleeps takes effect when it
  wakes (the kick), which is when it would matter. (This also takes the `TT`/`RQ` takes of `set_priority` off the calls that trigger.)

## 3. The collector's sleep (pair P12)

- `collector::main` stops using `wait_deadline_private` with `with_state`: it calls `thread::wait_prepared` (ODV1 1.5, the plan's one prepare-first sleep;
  no lock; a kernel thread skips the suspend stop and the copy sync), whose `ready` is: read `hint_wanted`, `pass_active` and
  `Shared::leaks != leaks_swept` (atomics, `Acquire`). That function **prepares to block first, then** calls `ready`, and sleeps if it is false. Every setter stores first, then kicks (`wake_id` after its locks), so a request after the reads
  finds the thread prepared and the sleep returns at once (SCHED-SMP-SPEC 3.7). The `owed` term goes (ORG1: no shared release list).
- D1 `collector::busy` reads the same atomics (no lock).

## 4. The barrier and the marker (pair P21)

- `Registry::shade` (`object.rs:2697`) stops pushing onto `mark_work`: every barrier user goes through `Shared::shade` (the grey path, `:1409`:
  sets the cell's mark word to `epoch | GREY` by compare-and-swap and counts `greys`). The marker finds greys with `next_grey` (it exists) and blackens
  them with a swap (`blacken`), pushing their references on `mark_work`, which is now only the marker's (under `COLLECTOR`). **P21**: closed (b): the
  mark word is the only shared state, written by CAS.
- `Shared::list_room` loses its last member (`mark_work`): it is deleted with `note_list_room`; `admit_live` checks the cap and the koids only.
  `mark_work` grows by doubling under `COLLECTOR` (an allocation in a background thread's own state); a failed growth sets `mark_incomplete` (T177),
  as a failed reserve does today.

## 5. The roots (pair P22; sites D2's `sweep_slice`)

- `sweep_slice` (`ksys/src/state.rs:227`) walks the process index **under the epoch** instead of `procs.range`, with **the plan's one ordered walk of
  the process table**, built here (review minor 10): `klock::ptab::Shared::next_at_or_after(pid, &pin) -> Option<&ProcHead>`, the lowest pid at or above
  `pid` over every shard and bucket. Each bucket list is kept sorted by pid: an insert links the head in place (today's insert, under its present lock;
  OLF1's `PROCS` keeps the rule). OLF1 (`forget_hart`, `report_processes`) and OMM4 (`ledger::read`) use this function and add no other walk. Per
  slice: one pin; find the next head (cursor: the last pid + 1); take its table's `HT` (`ProcHead::handles`, `COLLECTOR` before `HT` in the order) and shade up to `budget` slots from the cursor; let `HT` and the
  pin go. **Safety of the table:** `ProcHead::handles` (`ptab.rs:556`) requires the process alive; the teardown (LA6, `lifecycle.rs`) unlinks the head and
  waits a grace period (`wait_walkers`, PT2) before the body (and its `HtCell`) is dropped. This ticket checks that order in
  `kernel/src/user/lifecycle.rs` (teardown's memory part) and, if the body's drop comes before the grace period, moves the drop after it (no other change to
  the teardown). A process made during the walk is shaded as made (SW1); one that went is skipped: (c), as today.
- The kernel's table roots: under its `HT` (instance 0, ORG4); until ORG4, under `OBJ0` as today (that one take moves with ORG4).

## 6. Pressure objects follow the level in the collector

- `collect_wakes` (`kernel/src/user/wake.rs:107`) stops calling `sync_pressure_signals` and `level_moved_objs`. A call's end (ORG4's `call_end`, and
  `collect_wakes` for legacy sections) that sees `PRESSURE.moved()` (two atomic loads, no lock) kicks the collector. The collector, in its unit, if
  `level != shown`, runs ORG2's walk and `on_pressure(level)`, then `set_shown(level)`. One walker (the thread). The ask and lift of SFU7 at a level change
  are the collector's own decision then (it sets `hint_wanted` and its priority itself).

**Locks.** `COLLECTOR` only (exception 2, one instance, already in the order: after `OBJ0`, before `HT`; owner answer 13 puts it into the spec). Under
it: `HT` (roots), `OBJ` (marks, dooms), `PORTQ`, the per-job locks (pressure walk: **no**, the walk runs with `COLLECTOR` let go, one job lock at a
time, then `OBJ`), `TT`/`RQ` for the collector's own priority. Callers: only `collector::help` (a creating call short of room) takes it. Not in IRQ context.

**Allow-list rows removed** (when ORG4 also lands, as the collector's unit takes no `OBJ0` after this ticket): `OBJ0` on `collector` (1 row). The
`COLLECTOR` rows stay (exception 2). Check with the PR's gate census that `collector` shows no `OBJ0`.

**Acceptance, written first.**
- Host, `kcore/tests/inflight_concurrency.rs` and `sweep_slices.rs` run the pass and the whole sweep with `&Registry` while two other threads create,
  close and move handles (shuttle): nothing reachable is freed; the oracle `inflight_oracle.rs` agrees. Negative control: `Registry::shade` that only
  pushes on a list the marker does not read (no grey) frees a reachable object.
- Host, a loom model of the sleep (`kcore/tests/collector_sleep.rs`): a requester stores `hint_wanted` and kicks while the collector prepares, reads
  and sleeps; the request is never lost. Negative control: read before prepare.
- Host, the lift: requesters on three threads and the collector on one (shuttle); after the pass ends and nothing asks, the priority equals
  `COLLECTOR_PRIO`. Negative control: the caller sets the priority (today's `lift_in_section`) drifts. A case where `collector::help` runs on a caller's
  thread: the caller's priority is unchanged after it (review minor 8).
- Host, `klock/tests/ptab_model.rs` extended: random inserts and removes against a `BTreeMap`; `next_at_or_after` answers the reference's next key at
  its linearisation point; every bucket stays sorted.
- Suite: `collector_*` tests, `room_*` (KSC6) tests and `pressure_*` tests stay green; `debug_stat` 320-331 keep their meaning.

**Review.** **Fable**, in this PR. **PR.** One PR into `epic/obj0-registry`.
