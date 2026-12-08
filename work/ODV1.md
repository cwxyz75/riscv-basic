---
id: ODV1
kind: slice
title: "obj0-registry 0b (planned as obj0-devices 1): deferred work as intrusive items on a lock-free queue, a kernel thread per kind, the plan's one prepare-first sleep; device teardown, vector settling and moves off every call tail"
area: kernel
horizon: long
complexity: H
change_risk: H
epic: obj0-registry
blocked_by: [ORG5]
refs: [ODV0, ORG0, OD312, OD326, OD329, OD335, OD337, Q-TAILDRAIN, IOMMU-SPEC, SCHED-SMP-SPEC, T274, docs/records/notes/2026-12-08-obj0-inventory-devices.md, docs/records/notes/2026-12-08-lock-census.md]
---

**What.** Owner answer 1 to `Q-TAILDRAIN` (2026-12-08): deferred device-domain, teardown and notice work runs in a background kernel thread
(exception 2 of SCHED-SMP-SPEC amendment 2026-12-06 (e)), woken by the call that makes the work pending; the closing call returns without
waiting; "destroyed" means "begun" until the thread finishes, and the object's state shows it. Nothing runs on an unrelated call's tail.
This slice builds the mechanism once, for every epic that has such work, and moves the device work onto it. The memory epic (OMM1, OMM4) adds its
items to the memory worker made here, and the lifecycle epic (OLF3) its teardown item to the teardown worker made here. It is built at the head of
`obj0-registry`, after ORG5, because ORG1's destructions queue the device arms to it.

Census (gate run 47982348379): `call_tail_drain` was entered 8,480 times; per entry `OBJ0` 0.95, `AIA` 0.93, `IOMMU` 1,487 (the fence
polls), `JOBS` 4.45, `VMOSTORE` 16.5, `FRAME` 1,714, `PALLOC` 227, `HEAP` 3.7.

## 1. The design: a queue of intrusive items, one worker thread per kind, machine-wide

This section is the one design of deferred work for the whole fix plan (review M2, M3). Its consumers use it as written here: ORG1 (the device arms
of a destruction), OMM1 (`PAGER_DEATHS`), OMM4 (`DRAIN_WORK`, `NOTICE_WORK`, the drain's help), OLF3 (process teardown), ODV2 (placement and
moves). It also builds the plan's **one prepare-first sleep**, `thread::wait_prepared` (review M8), which ORG3, ORG4, OMM1 and OMM2 use.

**Three kinds, three threads, machine-wide** (not per hart):
- `deferred::DEVICE` (this ticket): device-domain destructions, vector retirement and credits, placements and moves. A unit may wait for an IOMMU
  fence (up to `IOMMU_FENCE_BOUND`, 100 ms), so nothing else waits behind it.
- `deferred::MEMORY` (thread made here, items added by OMM1 and OMM4): dying VMOs' drain, pagers' dirty notices, pagers' deaths.
- `deferred::TEARDOWN` (thread made here, item added by OLF3): process teardowns that no thread's own end runs.

Why per kind and not one thread: a device fence must not hold up a drain that a refused call is waiting for, and a teardown (which closes a whole handle
table) must not hold up either. Why not per hart: the work is rare (0.05 percent of call entries reach the drain today) and comes in bursts tied to
lifecycle events; the device work is serialised by the IOMMU unit anyway; per-hart workers would need their work moved at hart offline. The queue
names no hart, so a later change to more workers changes no producer.

### 1.1 The item and the queue (`klock::workq`, new; `unsafe` kept in `klock`, which already runs Miri, loom and shuttle)

```
pub struct Item { next: AtomicPtr<Item>, state: AtomicU8, run: fn(&Item) -> Unit }   // state: IDLE 0, QUEUED 1
pub enum Unit { Done, More }
pub struct Queue { head: AtomicPtr<Item> }                                             // one per kind, a static
```
- **An item is embedded in what it is about** (a static for the device and memory kinds: `DEVICE_UNIT`, `DRAIN_WORK`, `NOTICE_WORK`, `PAGER_DEATHS`;
  a field of the body for a teardown: `ProcBody::teardown_work`, OLF3). Queuing allocates nothing and never fails (KT9).
- **`queue(&Queue, &Item) -> bool`**: `if item.state.swap(QUEUED, AcqRel) == QUEUED { return false }` (already queued: a no-op, the once-only
  guard), then a lock-free push: `loop { h = head.load(Acquire); item.next.store(h, Relaxed); if head.compare_exchange_weak(h, item, Release,
  Relaxed).is_ok() { break } }`. True means "newly queued". Legal **from any context**: any lock held, interrupts off, IRQ context.
- **`take_all(&Queue) -> Batch`**: the consumer's `head.swap(null, Acquire)`, then the list reversed, so a batch runs **in queue order** (the order of
  the successful pushes). Only the kind's worker and the kind's helpers (1.4) take.
- **Running an item**: read `next` first, then `item.state.store(IDLE, Release)`, then `run(item)`. A queue made during the run therefore queues it
  again (it runs again later: no work is lost). The consumer never touches the item after `run` returns, and `run` is the item's last user when it
  frees what holds it (a teardown frees its body at the end of its own run).
- **Order guarantees**: items of one kind run in queue order, one at a time, on the kind's thread; an item whose `run` returns `More` is queued again at
  the tail, so a long item interleaves with the others; an item never runs twice at once (only the worker runs items; helpers run **units** of the
  kind's work, 1.4, not items). Kinds are not ordered against each other.
- **Reclamation**: an item lives as long as its owner; the owner frees it only from the item's own `run` or after `state == IDLE` and the owner's own
  rule says it will not be queued again (a static never is freed).

### 1.2 The kick, delivered without loss

- The worker sleeps in `thread::wait_prepared` (1.5) with `ready = !queue.is_empty()`. A producer queues, then **kicks** (`thread::wake(worker tid)`)
  when `queue` returned true.
- A wake may not be made under an object lock (`thread::wake`'s `debug_assert_no_object_lock`). A wake in IRQ context is legal once the IRQ's locks
  are let go (`wake::deliver_irq_wakes`, `wake.rs:79-94`, makes such wakes), but not from inside them. So `queue_and_kick(&Item)`:
  - with no lock held (`klock::held_count() == 0`), in a thread or in IRQ context: it wakes the worker at once;
  - otherwise it sets the kind's bit in a per-hart word, `PerHart::kicks: AtomicU8`, and `deferred::kick_owed()` makes the wake later, with no lock
    held. `kick_owed` (one load of the per-hart word when nothing is owed) is called at **every** point where the hart is known to hold no lock:
    `call_end` (ORG4), `hot::deliver`, `wake::with_irq_view` and `wake::deliver_irq_wakes` (after the IRQ's wakes), `user::deliver_wakes` (the legacy
    sections' end), `thread::switch_done` (after every switch) and `irq::window()` (every preemption point), and at the trap's exit to user mode
    (`trap_handler_inner`'s last step). Every system call, interrupt and fault ends in one of those, so an owed kick is made before the hart returns to
    user mode or switches, never lost (review M2: `post_owed`'s kick at the legacy points alone was lost after ORG4).

### 1.3 The thread's loop and its priority

```
loop {
    wait_prepared(|| !self.q.is_empty(), Registered::None, u64::MAX)   // prepare first, then look (SCHED-SMP-SPEC 3.7)
    for item in take_all(&self.q) {                                      // queue order
        run_item(item)                                                   // a More re-queues it at the tail
        self.completions.fetch_add(1, Release); self.wake_completion_waiters();
        kick_owed(); irq::window();                                      // KW1: a preemption point between items, nothing held
    }
    self.apply_lift()                                                    // 1.4: back to DEFERRED_PRIO when no waiter lifts it
}
```
- The worker holds no lock across an item boundary. Its base priority is `DEFERRED_PRIO = 8` (the collector's): background, below a default user thread.
- **The lift** (a waiter that must wait for this worker raises it, review M3): `lift: AtomicU64` packs `(waiters << 8) | prio`. A waiter does
  `fetch_update(waiters + 1, max(prio, its effective priority))` and then `apply_lift()`; when it stops waiting, `fetch_update(waiters - 1, prio or 0
  when waiters reaches 0)` and `apply_lift()`. `apply_lift()` sets the worker's base priority to `max(DEFERRED_PRIO, lift.prio)` through
  `thread::set_priority` (TTB2: a base change under the worker's own `PI` node lock, then the walk), reading `lift` **under that node lock**, so the last
  writer always writes the current word and a lift cannot be lost or left behind. This is the collector's lift (SFU7, ORG3) applied to a worker; it is
  not a donation edge (SCHED-SMP-SPEC 4.8's donating waits are unchanged).

### 1.4 Help: a caller that must wait for the work (no refusal, no spin)

Exception 2 of amendment (e) lets a creating call short of room help a background thread. The contract (review M3):
- **A kind declares whether its work is helpable.** Helpable work is divided into **units**, each claimed by one runner with a compare-and-swap, run
  **with interrupts off and no switch point**, bounded (a unit is the stretch a spin lock would cover), and finished before the claim is let go. A unit
  is therefore never preempted: whoever holds a claim is running on some hart.
- **The memory kind's drain is helpable** (OMM4): a unit is one `vmofam::drain_step(RANGE_STEP)` on one dying family, claimed by popping the family
  from the store's dying queue. Producers push lock-free (MLK3); **a pop is one short hold of `VMOSTORE`** (MLK3: the consumers' lock; exception 2,
  since only the worker and a helper short of room pop), so two runners never pop the same unit and a lock-free multi-consumer pop (with its ABA
  problem) is not needed. A family with more to drain after its unit is pushed back (lock-free) before the claim ends. A helper pops and runs units itself until the queue is empty. If the
  queue is empty but units are in flight on other harts (`inflight > 0`, counted per kind), the helper sleeps on the kind's **completion** (below) until
  `inflight == 0`: the units in flight are running, interrupts off, so the sleep is short and needs no lift.
- **The device kind is not helpable** (a unit may wait for a fence for up to 100 ms with preemption points between polls). A caller that must wait for it
  (`iodomain_create` that finds a destruction of its own device in progress: section 2) **sleeps on the kind's completion with the lift of 1.3**, then
  looks again. Each look follows a completed item; the destruction it waits for is finite (IOMMU-SPEC 6.3), so the loop ends.
- **The teardown and notice kinds have no helper**: nothing waits for them but an `object_wait` on the object's signal, which is an ordinary wait.
- **Completion waits**: `Worker::wait_completion(ready)` is `wait_prepared` whose register step pushes a `CompletionNode { tid, woken: AtomicBool,
  next }` on the kind's lock-free `waiters` list (the same `klock::workq` push, on the waiter's own stack). After each item or unit the finisher swaps
  the list out, and for each node copies `tid`, stores `woken = true` (`Release`) and then wakes `tid`; it never touches a node after its `woken`
  store. A waiter leaves only after it has seen `woken` (`Acquire`): a killed or timed-out waiter stays until the next completion, which is at most one
  item or unit away. No lock is taken.
- **Census**: a helper's units run under the worker's census path (`census::enter_off(path)`, the old tag put back after), so a call that helps gains
  no allow-list row (OMM4).

### 1.5 The plan's one prepare-first sleep: `thread::wait_prepared` (review M8)

`thread::wait_prepared(ready: impl FnMut() -> bool, register: impl FnMut() -> Registered, deadline: u64) -> bool`, new in `kernel/src/thread.rs`:
1. Interrupts on, nothing held: for a user thread, `suspend_blocks()` and `cow_sync()` (each one atomic load when nothing is pending; they may block or
   take their owners' locks here, never inside the window). A kernel thread skips both. Neither takes `OBJ0` when this is built: `suspend_blocks` is
   lock-free since TTB3; `cow_sync`'s shared parts are on `call_tail_drain` and its `copy_sync` loses its section in ORG4 (until then a sync a thread owes
   takes `OBJ0` on its own path, which the registry's rows still allow).
2. `irq::off`: `sched().prepare_block_on(hart())` **first**.
3. `ready()`; if true: `cancel_block_on`, return true. Then the deadline: if passed, `cancel_block_on`, return false.
4. `register()`: `Registered::None` (nothing to register) or `Yes` sleeps to the deadline; `Poll` sleeps at most 1 ms; `Met` cancels and loops (the
   `MET_RUN` back-off to a 1 ms poll stays, `thread.rs:2350`'s rule).
5. `sleep_until_on(hart(), until)`; `reschedule()` if it says so. Loop from 1.

**The closures' contract** (its doc comment): they run with interrupts off and the thread prepared; they take no `OBJ0` and reach no switch point (no
`bkl::section`, no `irq::window`, no sleep); they may take per-instance locks (`OBJ`, `PORTQ`, `HT`, `AS`, a family's `VMO`) and allocate (failure:
`Registered::Poll`). A waker stores its fact first and wakes by id after its locks; with the thread prepared first, the wake is never lost
(SCHED-SMP-SPEC 3.7). It replaces this ticket's earlier `wait_lockfree` and OMM1's `wait_prepared`; ORG3's collector, ORG4's wait protocol (which is this
function with its `register`), OMM1's pager waits and OMM2's fence waits call it. `wait_deadline_futex_quiet` stays the quiet futex path's own (it runs
inside a trap with its own entry rules) and is not used elsewhere. `wait_deadline_registered_held` (today's body, for callers that still hold `OBJ0`)
stays until its last caller goes (ODL2 deletes it with `bkl`).

### 1.6 Pure model and census

- `kcore/src/deferred.rs` (`no_std`, `forbid(unsafe_code)`): the item state machine, the lift word and `PendingSet` (below) as pure functions over
  atomics, for the host and loom models; `klock::workq` holds the pointers.
- `PendingSet { words: Box<[AtomicU64]> }`, sized once at boot: `set(i) -> bool` (`fetch_or`), `take_from(i) -> Option<usize>` (clears with
  `fetch_and`). ODV2 uses one for placement and move requests, consumed by `DEVICE_UNIT`'s run.
- **Census paths**: `device_worker`, `memory_worker`, `teardown_worker` (`census::path`), one per worker thread, as the collector has `collector`.

## 2. The device worker (`deferred::DEVICE`)

**The unit** (`iommu::device_unit() -> Unit`, replacing `iommu::drain`, `kernel/src/arch/riscv64/iommu.rs` about lines 772-797). In order,
each bounded:
1. `ksys::iodomain::drain_destructions` for at most 4 domains.
2. `settle_moves` for at most 64 vectors.
3. `settle_vectors` **without its retire wait loop** (`ksys/src/iodomain.rs` about lines 1431-1447: today it polls `e.irq` (`AIA`)
   until no route is dead, up to four fence bounds). The route work already says when a route's last identity is retired: `aia.rs:deliver`'s
   `t.vecs.retired(..)` (about line 1038) posts to the worker. The unit credits whatever `take_spent` gives when it runs, and polls nothing.

It is the `run` of the static item `DEVICE_UNIT` on the device queue. It returns `More` while `IoDomains::unfinished()` is true and it made
progress in this unit (the item goes back to the tail); otherwise `Done`. Work that waits on another hart's retire comes back with that hart's queue of
`DEVICE_UNIT`. `UNFINISHED` and `VECTORS_DUE` (`aia.rs` line 283) are deleted: the item's queued state replaces them (P17).

**The worker's environment takes no `OBJ0`.** Today the settle functions run `Kenv::irq` / `irq_iommu`, which open with
`user::with_caller_opt` (`OBJ0`).
- `ksys::iodomain::IrqCtx.objs` becomes `Option<&mut Kobjs>`, and `caller` stays an `Option`.
- A second `IoEnv` impl, `WorkEnv` (`iommu.rs`), has `irq` = `aia::with_irq` alone and `irq_iommu` = `aia::with_irq` + `LazyIommu`, with
  `objs: None`.
- `finish_destroy`, `drain_destructions`, `settle_destructions`, `settle_vectors`, `settle_moves`, `retarget` and `resettle` must not
  touch `c.objs` (by reading they do not: `domain_gone`, `revoke_end`, `take_spent`, `next_to_settle`, `retarget_begin` and `fenced` take
  no `Kobjs`). If one does, stop and write a decision item.
- Its job credits (`c.jobs`) are the atomic ledger's after `ledger-scale` (LGS3).

**Who queues `DEVICE_UNIT`** (`deferred::DEVICE.queue_and_kick(&DEVICE_UNIT)`, section 1.2: a wake at once with no lock held, else an owed kick):

| Site | Today | After |
|---|---|---|
| `wake.rs:bury`, arm `IoDomain` (line about 352) | `iommu::closed` (6.3 step 1 under `IOMMU`) | unchanged (step 1 stays at once: "begun"; its `AIA`/`IOMMU` takes are on `object_cleanup`, `exception 3, OD337`, ORG5), then queue |
| `wake.rs:bury`, arm vector `Interrupt` (about 371) | `iommu::vector_closed` (revoke steps 1-3), sets `VECTORS_DUE` | unchanged, then queue |
| `aia.rs:deliver`, the work loop's `opened` with `o.held` and `retired` (about lines 1013, 1038) | `VECTORS_DUE.store` | queue inside the `AIA` hold (legal from IRQ context); the kick is owed and made by `deliver_irq_wakes`'s `kick_owed` |
| `ksys::iodomain::iodomain_destroy` tail (about lines 984-998) | `settle_destructions(e); settle_vectors(e)` | deleted: queue. The call's own `finish_destroy` stays on the call (census 2.7 finding 3) |
| `iodomain_grant_vector` tail (about line 1264) | `settle_vectors(e)` | deleted: queue |
| `resettle` (about line 1469), in `grant_in` and `move_vector_here` | `settle_moves` on the call | queue |
| `iodomain_create` head (about line 528) | `drain_destructions(e)` | deleted. Instead, a create refused with `BadState` ("a live domain exists for the device") or `NoMemory` (store or soft-context ids full) while `IoDomains::unfinished()` waits for the device worker (section 1.4: `DEVICE.wait_completion` with the lift, no refusal while a destruction is in progress, no spin) and is made again; each round follows a completed item, and it stops when `unfinished()` is false (exception 2: short of room; also exception 4, owner answer 8) |
| `lifecycle.rs:teardown` (line 219) | `iommu::drain()` | deleted (the burials posted). `dying::Stage::Iommu` stays as the stage name, with its doc changed to "begun" |
| `calls.rs:cow_sync` (line 1534) | `iommu::drain()` | deleted |
| `thread.rs:hart_change` (line 843) | `iommu::settle_moves()` | unchanged: the administrative call's own work (exception 4, owner answer 2) |

**"Destruction begun" and the object's state.**
- *A domain by `iodomain_destroy`:* the call still does 6.3 steps 1 to 4 for its own domain (`finish_destroy`): fence, records, tables,
  soft-context id, the domain's own charge. The worker then retires its vectors' identities and credits them. When both are done, whoever
  finishes last (the call's `finish_destroy`, or the worker's `settle_vectors` taking the domain's last spent vector) raises a new level
  signal, **`TERMINATED` (bit 3) on the device-domain object**: "the destruction has completed: the device is quarantined, every mapping
  released, every vector's identity retired and every charge credited".
  - The store keeps the object's tag (`Domain.tag`, `set_tag`). The raise is one take of the object's `OBJ`, made with interrupts off
    through `wake::with_irq_view` (the view the tick and the external-interrupt path use; it delivers the wakes after), never under
    `IOMMU` and never with `OBJ0`.
  - `IoDomains::settled(d) -> Option<[u64; 2]>` returns the tag once both conditions hold, once.
  - The domain object's `destroyed` flag (F9) is "begun"; `TERMINATED` is "ended".
- *A domain by its last handle's close (or a teardown):* no object is left to show the state. Step 1 is done at the close; the rest is the
  worker's. The device may be claimed again at once: `iodomain_create` waits for the worker with the lift (above), so a re-claim never sees
  `BAD_STATE` for a destruction in progress. The job's charges come back when the worker ends the destruction.
- *A vector by its last handle's close:* revoke steps 1-3 at the close (the vector is dead: its file disabled, its entry invalid); the
  fence, the retire and the credit are the worker's.
- `debug_stat` gains (admin, owner answer 9):
  - 354: items queued to the device worker (newly queued only);
  - 355: items it ran;
  - 356: completion waits made by `iodomain_create`;
  - 357: 1 while the device queue is not empty or an item is running.

  The suite's leak and charge checks after a close wait for 357 to read 0, bounded, polling with `thread_yield`.

**What `SYSCALLS.md` must then say** (reference, changed with the code in this PR):
- `handle_close` (and `process_exit` / teardown): closing the last handle of a device domain begins its destruction (the device is
  quarantined at once) and returns. The kernel finishes it in the background: the mappings' holds dropped, the soft-context id and tables
  freed, the job credited. Until then the job's usage still counts it.
- Closing the last handle of a vector object revokes the vector at once (its interrupt file is disabled and its entry made invalid). Its
  identities are retired and its charge credited in the background.
- `iodomain_destroy`: returns when the device is quarantined and the domain's mappings are released. Its vectors' identities are retired and
  their charges credited in the background. `TERMINATED` rises on the domain object when all of it is done. A second destroy is OK and does
  nothing (unchanged).
- `iodomain_grant_vector`: a refused grant's identity and charge come back in the background.
- `debug_stat` 354 to 357.
- `INVARIANTS.md`: IO8 to IO10 unchanged. Add to the lock rules: "the device worker is the only path that completes a destruction or a
  revoke it did not begin, besides `iodomain_destroy`'s own".

The spec text this needs (IOMMU-SPEC 4.1 the new signal, 4.5 and 6.3 last paragraph, 10.3 step 2) is the IOMMU-SPEC amendment of 2026-12-08,
approved (OD335). 6.3 step 1 stays at once on the destroyer's path (OD337 (2)).

## 3. Two-step pairs

- **P15** (`settle_vectors`, `settle_moves`, `retarget`: cursor loops across holds). One consumer now (the worker), plus
  `iodomain_destroy`'s own `finish_destroy` (the device kind has no helper, 1.4). The `let _ =` tolerance (c) stays. The loop cursors (`from`, the 4096 bound) are
  per unit and restart each unit, so a list changed between units is rescanned, not assumed.
- **P17** (`drain` against `closed` and `vector_closed`, through `UNFINISHED` and `VECTORS_DUE`). Gone: the flags are deleted. The burial
  queues `DEVICE_UNIT` after its own step under the lock (the store's `Detaching` or `Revoking` state is written before the queue's `AcqRel`
  swap and `Release` push), and the worker reads the store under the lock. The every-call-tail `swap` is gone with them.
- **P10, P12, P14 (i)**: untouched here (ODV3, ODV4).

## 4. Locks

- New: none. The queues, the item states, the lift word, the completion lists and the pending set are atomics. `PerHart::kicks` is per hart.
  The lift's `set_priority` takes the worker's own `PI` node lock (one per thread, TTB2), as any base change does.
- Taken by the device worker: `AIA` (route changes it completes: exception 3, the controller's), `IOMMU` (exception 3: the unit's own work),
  the memory classes as `mem-locks` left them (refills only), and the objects' `OBJ` (one take per `TERMINATED` raise). No `OBJ0`.
- No lock is taken in IRQ context that was not taken there before: a queue is an atomic swap and push.

## 5. Allow-list rows

- **Removed (2):** `AIA call_tail_drain`, `IOMMU call_tail_drain`.
- **Unchanged:** `OBJ0 call_tail_drain` and the memory classes on `call_tail_drain` stay for `drain_dying` and `send_notices` (the memory
  epic's).
- **Added (moved takes, amendment (j), as #913 and #914 added `switch_reap` and `call_tail_drain`):** `AIA device_worker` (exception 3),
  `IOMMU device_worker` (exception 3). The memory classes the device work takes are refills (exception 1, the refill column) since `mem-locks`,
  and need no row; `VMOSTORE` is not reached (the worker's `Kenv` opens no memory session for the store). If the gate shows another covered class
  on `device_worker`, it was moved from `call_tail_drain` and keeps that row's label there (the PR names it).
- **The memory and teardown workers' paths** (`memory_worker`, `teardown_worker`) get their rows from the tickets that give them items (OMM1, OMM4,
  OLF3); this ticket starts the threads with no items, which take nothing.
- **Sites:** `IOMMU` loses `drain`'s `STATE.lock` (37 to 36). No new site of a covered class: the worker reaches the store only through the
  existing `e.iommu` / `irq` sites.
- Allow-list rows on `IODOMAIN_CREATE`, `IODOMAIN_DESTROY` and `IODOMAIN_GRANT_VECTOR` stay (their own takes). Their per-entry rates drop:
  the shared settle tails leave them (census 2.3).

## What the other tickets use from here (fix plan, 2026-12-08; review M2, M3, M8)

- **The item interface** (1.1, 1.2): ORG1 queues `DEVICE_UNIT` from `user::destroyed`'s device arms after step 1; OMM1 queues `PAGER_DEATHS`, OMM4
  `DRAIN_WORK` and `NOTICE_WORK` on `deferred::MEMORY`; OLF3 queues `ProcBody::teardown_work` on `deferred::TEARDOWN`; ODV2 queues `DEVICE_UNIT` after a
  `PendingSet::set`. Each from any context, with `queue_and_kick`.
- **The help contract** (1.4): OMM4's refused calls help the drain by units; `iodomain_create` waits with the lift; nobody else helps or waits.
- **`thread::wait_prepared`** (1.5): ORG3, ORG4, OMM1, OMM2. No other prepare-first sleep is added by the plan.
- **`kick_owed`**: this ticket calls it at every point listed in 1.2 that exists today (`hot::deliver` included); ORG4 adds the call in its new
  `call_end`.
- `lifecycle.rs:teardown` stops calling `iommu::drain` (this ticket).

## Acceptance, written first

- **Host, `klock/tests/workq.rs` (loom, shuttle and Miri).** Two producers queue three items (one of them twice, and one again from inside its own
  run) while the consumer takes and runs. Properties: every queue that returned true is followed by exactly one run that starts after it; a second queue
  of a queued item is a no-op; a batch runs in push order; Miri finds no use of an item after its run frees it (a heap item whose `run` frees it).
  Negative controls: clear `IDLE` after `run` instead of before (loom finds a lost re-queue); no once-only guard (the list corrupts under loom).
- **Host, `kcore/tests/deferred_model.rs` (loom and shuttle).** The worker's loop with a modelled prepare / look / sleep and the owed-kick word.
  Properties: the consumer never sleeps with a queued item; an owed kick is made at the next modelled `kick_owed` point. Negative controls: the consumer
  looks before it prepares (loom finds the lost wake); a kick owed but `kick_owed` not called at the modelled return (the worker sleeps for ever).
  The lift: two waiters and the worker's reset race; at quiescence the worker's priority is `max(8, highest waiting priority)`; negative control: the
  reset as a plain store (a lift is lost). The completion list: a waiter killed mid-wait leaves only after `woken`; Miri on the stack node.
  The help case of review M3: a helper while the worker is preempted mid-item: for a helpable kind the helper runs the next unit (progress); for the
  device kind it sleeps with the lift and is woken by the item's end. Negative control: the old `try` on `running` (the helper is refused).
  `PendingSet`: two setters and the taker; every index set is taken exactly once after its set, or is still set at the end.
- **Suite, `device_teardown_is_off_other_calls`** (new). Process A, on hart 1:
  - creates a domain, maps a page, grants a vector, then closes the vector, then the domain;
  - repeats 50 times.
  Meanwhile process B, pinned to hart 2, runs 2,000 `channel_write`/`channel_read` pairs and 500 `vmo_read`s.
  - Before and after: `debug_stat` 351 for (`AIA`, `IOMMU`) on B's paths (`CHANNEL_WRITE`, `CHANNEL_READ`, `VMO_READ`). All deltas
    zero.
  - After A ends: `debug_stat` 357 reaches 0 within 2 s, then the leak oracle and A's job usage are back to their baseline.
  - Until ORG1 the burial still runs on whichever call finds `CLEANUP_HINT`, but under ORG5's `object_cleanup` path, so B's call paths show
    no `AIA` or `IOMMU` take from it: the test holds from this PR.
- **Suite, `iodomain_destroy_terminates`** (new):
  - `iodomain_destroy` on a domain with two granted vectors returns OK;
  - `object_wait(domain, TERMINATED)` then returns within 1 s;
  - the job's interrupt count and pages are back to baseline after it;
  - a second `object_wait` returns at once (level).
  - A domain with no vectors has `TERMINATED` up when `iodomain_destroy` returns.
- **Suite, existing tests:** every test that reads a charge, the leak oracle or `debug_stat` 146 / 159 right after a close, destroy or
  refused grant is changed to wait for `debug_stat` 357 == 0 first (list them in the PR). `msi_revoke_stops_the_vector` and the IOMMU
  tests stay green.
- **Negative control:** a build feature `fault-deferred-on-tail` calls `iommu::device_unit()` from `cow_sync` as before. Under it,
  `device_teardown_is_off_other_calls` fails (takes on B's paths).
- **Kernel test** `census_call_tail_drain_has_its_own_path` (`smp_tests.rs` line 584): rewritten to `census_device_worker_has_its_own_path`.
  It queues `DEVICE_UNIT` and checks the takes land on `device_worker`, none on the test's path 200.
- **The census (epic gate):** `AIA` and `IOMMU` have no `call_tail_drain` row; `OBJ0` has no `device_worker` row.

**Review.** **Fable**, in this PR (new kernel threads, a lock-free queue with `unsafe`, the plan's sleep primitive and the lock paths of teardown).
**PR.** One PR into `epic/obj0-registry`. Size: 1,100 to 1,600 lines of diff.
