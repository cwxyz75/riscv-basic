---
id: ORG2
kind: slice
title: "obj0-registry 2: creation from the hart's slot cache with slot tickets; tracked objects in the job tree; CPU-clock timers in buckets (CPUTIMERS); observer admission without a table; the port bindings' pairs in one take"
area: kernel
horizon: long
complexity: H
change_risk: H
epic: obj0-registry
blocked_by: [ORG1]
refs: [ORG0, OD326, OD313, OD316, LA3, LGS3, CNT1, KT9, T257, OF2, TM1, WOB1, SCHED-SMP-SPEC, docs/records/notes/2026-12-08-obj0-inventory-registry.md]
---

**What.** The rest of `Registry`'s own fields that a call reaches, other than the collector's (ORG3): K1 `stash`, K18 `tracked`, K19 `timers`, K22
`idx`/`free`/`used`, and the port bindings' two-step pairs P2a-P2e on the cells. After this ticket every `Registry` method a call uses takes `&self`
apart from the collector's.

## 1. Creation (K1 `stash`; pair P15)

- **Admission** is `Shared::admit_live` for the full path too (the compare-and-swap on `live` against `cap` and the koids left that the hot path
  already uses, `kcore/src/object.rs` `Shared::create`): exact, no `CREATE_SLACK` reasoning needed. `Registry::admit` (`:1795`) calls it.
- **Slot tickets.** `reserve_for(n)` (`:2314`) no longer reserves tables (ORG1 removed them) or stashes: it takes `n` slot indices from the hart's slot
  cache (`SlotCells::take_free`, the per-hart cache of `klock::slotpool`; a refill or growth is `SLOTLIST`/`SLOTGROW`, exception 1, OD323) into a
  `SlotTickets` value of **the call's** (`[Option<u32>; 2]`, in `Quota`, `kcore/src/ipc.rs:1325`). `create_charged` (`:1834`) takes the object's slot from
  the tickets it is given (`create_charged(&self, t: &mut SlotTickets, obj, job)`). A refused call gives unused tickets back with `give_free` (never
  published: no epoch needed). K1 `stash`, `stash_slots`, `stashed` are deleted. **P15**: closed (each creation owns its slots; no shared vector).
- **Promises (T257).** `promise()` (`:2362`) takes one ticket and returns it to the promise's holder; `pay_promised` (`ipc.rs:1355`) and the exception
  room (`ksys/src/exception.rs`, the room record) keep the `SlotTicket`; `create_promised(ticket, obj, job)` places into it, `unpromise(ticket)` gives it
  back. `Shared::promised` stays (the cap counts promised objects).

## 2. Tracked objects (K18): pressure objects move into the job tree (pair P16; LA3 O4)

- **O4, answered from the code:** `tracked` is never held with a cell's lock: `create_charged` inserts after `Shared::place` has let the slot go,
  `untrack` runs after `release_step`'s slot take, and `tracked_next` walks hold no borrow between steps (`object.rs:2281`; `sync_job_signals`,
  `sync_pressure_signals`, `kcore/src/ipc.rs:4519`, `:4564`, take one object per step). So no order position was needed; the field leaves instead.
- **Job objects:** none tracked (JBO1: a job has one object, named by its head; `sync_job_signals` walks the heads, LGS3). Only pressure objects remain, below.
- **Pressure objects:** listed in the **payer job's** record the same way (`pressure_objs`), made by `memory_pressure_create` under that job's lock.
  `sync_pressure_signals` runs in the **collector thread** (ORG3 moves the level's trigger there): it walks the jobs by index; for each job it copies up to
  16 listed `ObjId`s (with their generations) under the job's lock and **lets the job's lock go**, then settles each object under its own `OBJ`, checking
  the generation (an object destroyed meanwhile is skipped); then the next 16, then the next job; then `set_shown(level)`. `OBJ` is never taken under a
  per-job lock (the order puts `OBJ` before the per-job lock). Two harts never walk at once (one thread). **P16**: (a) one walker; and the creation
  inserts the object into its job's list under the job's lock, lets it go, and then stamps the object with `PRESSURE.level()` under the object's own
  `OBJ` (read after the insert), so an object made during a walk that passed its job is created at the new level (b).
- `Registry::tracked`, `reserve_tracked`, `tracked_next`, `untrack`'s map part are deleted.

## 3. Timers (K19; pair P17; sites F1-F9)

- `TimerSet` leaves `Registry` into a static (`TIMERS`, a leaked `Arc` like `TIMER_QUEUES`, `kernel/src/user/timers.rs:28`); `View::new` takes it from
  there. Its queues are as today (per hart, `TIMERQ`).
- **The CPU list** (`cpu: Vec<CpuEnt>`, `kcore/src/timer.rs:1049`) is split into 64 buckets by a hash of the subject (`Subject::Thread(tid)` or
  `Subject::Process(tag)`), each a `klock::Spin` of **new class `CPUTIMERS`**, instance = bucket index (**never two held**). Place in the order:
  **after `TIMERQ`, before `AS`** (it is taken after a timer's `OBJ` is let go, and under it the scheduler's alarm is written: `cpu_rearm` ->
  `thread_alarm`/`process_alarm`, `TT`/`RQ`, later classes). **IRQ: yes**: `cpu_tick` takes it from the timer interrupt, interrupts off, as every spin
  lock. It is a per-instance class like `FUTEX` (64 buckets), not a single instance; justified because two subjects share a bucket only by hash.
- `MAX_CPU_TIMERS` becomes a machine-wide `AtomicUsize` count admitted by a compare-and-swap loop (exact); a bucket's `Vec` is reserved for the cap
  at boot / 64 rounded up, grown under the bucket lock by doubling only at an R point (`timer_set` on a CPU clock).
- **Which buckets the tick takes.** `thread::raise_cpu_hit` (`kernel/src/thread.rs:1781`) records, in the hart's `percpu`, the subject(s) whose alarm
  passed (the running thread and its process: at most two; a third sets `scan_all`). `cpu_tick` (`timers.rs:116`) takes only those buckets, one at a time,
  pops what is due, lets the bucket go, and raises each timer under its `OBJ` (TM1 generation as today); `scan_all` takes each bucket in turn.
  No `OBJ0`, no `in_trap_uncharged` section.
- Paths: `timer_set`, `timer_cancel`, `timer_take` on a CPU clock (`cpu_sync` after the timer's `OBJ` is let go: one bucket take), the destruction of a
  CPU-clock timer (`destroy`, ORG1's dying step, no lock held), `subject_gone` (LA6's thread or process end: one bucket), `cpu_tick` (one or two
  bucket takes per alarm that fired, not per tick). **P17**: tolerated (c) by the arming generation, as today; the list and the body are still two takes.
- F1 `tick`'s fallback arm (`bkl::in_trap` + `with_state`, a defect path) is deleted (the debug assertion stays). F3 `evacuate` (`timers.rs:132`) calls
  `timers_migrate` over the static (`TIMERQ` and `OBJ` only), no `bkl::ensure`. F4-F9 (`probe::*`, test builds) use the kernel table (ORG4) and a view.

## 4. Observer admission (K22 `idx`, `free`, `used`; pair P14)

- `Observers::idx` is deleted: the thread's record index lives only in the thread's scheduler record (`thread::set_obs_rec`, read lock-free by the
  waits as today). `obs_rec_of(tid)` (`kcore/src/observe.rs:1471`) callers use `thread::obs_rec(me)`; the stall report (G8) walks `Shared::recs`.
- `free`/`used` become a **lock-free stack of free record indices** linked through a word of each `Rec` (a Treiber stack whose head is one `AtomicU64`:
  index in the low 32 bits, a tag in the high 32 bits bumped on every push and pop, so ABA cannot pass). `Shared::recs` is sized at boot for the
  thread backstop (`set_obs_capacity` once, `kernel/src/user/mod.rs` `fresh_state`) and never grows in the kernel; the host tests size theirs.
- `obs_admit` (`observe.rs:1406`): pop an index (empty: NO_MEMORY, the wait polls as `Registered::Poll`), `recs.set(slot, Rec::fresh(tid))`,
  `obs_counters().threads.fetch_add(1)`, then `thread::set_obs_rec`. `obs_retire` (`:1452`): `obs_forget`, take the owed flag, `Rec::fresh(MAX)`,
  `fetch_sub(1)`, push the index. The answers' room (`refit`) goes: a caller's answer is fitted from the counters at its start (ORG1). **P14**: closed
  (admission is the thread's own record plus one CAS on a shared stack; no map). No lock, no new class.

## 5. Port bindings (pairs P2a-P2g; `kcore/src/ipc.rs:3537-4100`)

- **P2a** (`port_bind_made`, `:3670`): the `find_key`, the `over` refusal and `room(true)` move into the `with_port_settled` take that charges and calls
  `take_slot`, so check and take are one `PORTQ` hold. The first `with_port` take goes.
- **P2b**: `bound_reserve(obj)` (`object.rs:1667`) adds one to a `reserved` count kept with the object's binding list under its `OBJ` (allocating the room
  there, an R point); `bound_add` consumes one reserved unit in its take; a refusal after the reserve calls `bound_unreserve`. Two binders each hold
  their own unit, so `short_binds` cannot rise from a race.
- **P2c** (`port_unbind_in`, `:3824`): read `(obj, slot, slot_gen)` for the key under `PORTQ`, let it go, then take the object's `OBJ` and the port's
  `PORTQ` in the order (`OBJ` before `PORTQ`: "an object's lock may take its ports' `PORTQ`"), check the slot's generation and key again, remove. On a
  mismatch start again from the read (each retry means another call bound or unbound that key: progress, KW1).
- **P2d** (`port_rearm_in`, `:4015`): the `debug_assert` after the recheck is deleted; not found answers as if the unbind came first (c).
- **P2e** (`prune_port`, `:3537`): the dead chain's head is **popped** under `PORTQ` (take 1), so two pruners never hold the same binding; take 2 the
  object's `OBJ` for `bound_remove`; take 3 `PORTQ` to `free_slot`. The `debug_assert!(false, ..)` goes.
- **P2f** held by the atomic meter; **P2g** tolerated (c), the caller's `HT` keeps the handle (and so the object) alive.

**Allow-list.** None leaves here alone (the calls hold `OBJ0` until ORG4). New class `CPUTIMERS` is per instance and not on the list; its place is
approved (SCHED-SMP-SPEC amendment 2026-12-08 (i), OD335).

**Acceptance, written first.**
- Host, `kcore/tests/hot_create_concurrency.rs` extended: full-path creations (tickets) and hot creations on four threads (shuttle) up to the cap; `live`
  never passes `cap`, no slot is used twice, every refused call's tickets are back in the pool. Negative control: `create_charged` taking from a shared
  vector without a lock (the old stash) double-uses a slot.
- Host, `kcore/tests/promise_pool.rs`, `promise_cover.rs` updated for tickets.
- Host, `kcore/tests/cpu_clock_concurrency.rs` extended: arm, cancel and expire CPU timers of eight subjects over four threads; every timer fires at most
  once per arming (TM1), the cap is exact. Negative control: `cpu_tick` taking only the running thread's bucket and not its process's misses a process
  timer.
- Host, `kcore/tests/observer_concurrency.rs`: admit and retire on four threads with the stack; no index handed out twice; negative control: the head
  without its tag (ABA) under shuttle.
- Host, `kcore/tests/port_concurrency.rs`: bind, unbind, rearm and prune of one key on two threads (shuttle); no duplicate key, no binding left on a
  freed slot, `bound_short_inserts` stays 0. Negative control: `port_bind_made` with the old first take (check, release, take) makes a duplicate key.
- Suite `job_and_pressure_signals_follow` (existing job-signal and pressure tests) stay green; `timer_cpu_*` suite tests stay green.

**Review.** **Fable**, in this PR. **PR.** One PR into `epic/obj0-registry`.
