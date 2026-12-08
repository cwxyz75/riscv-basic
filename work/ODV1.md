---
id: ODV1
kind: slice
title: "obj0-devices 1: the deferred-work worker (a kernel thread per kind, lock-free doorbell); device teardown, vector settling and moves off every call tail"
area: kernel
horizon: long
complexity: H
change_risk: H
epic: obj0-registry
blocked_by: [MLK0]
refs: [ODV0, OD312, OD326, OD329, Q-TAILDRAIN, IOMMU-SPEC, SCHED-SMP-SPEC, T274, docs/records/notes/2026-12-08-obj0-inventory-devices.md, docs/records/notes/2026-12-08-lock-census.md]
---

**What.** Owner answer 1 to `Q-TAILDRAIN` (2026-12-08): deferred device-domain, teardown and notice work runs in a background kernel thread
(exception 2 of SCHED-SMP-SPEC amendment 2026-12-06 (e)), woken by the call that makes the work pending; the closing call returns without
waiting; "destroyed" means "begun" until the thread finishes, and the object's state shows it. Nothing runs on an unrelated call's tail.
This slice builds the mechanism once, for every epic that has such work, and moves the device work onto it. The memory epic moves
`calls::cow_sync`'s `drain_dying` and `send_notices` onto it and the registry epic moves `cleanup_dead`'s `bury` arms onto it, each as a
worker of its own (NOTES (e)).

Census (gate run 47982348379): `call_tail_drain` was entered 8,480 times; per entry `OBJ0` 0.95, `AIA` 0.93, `IOMMU` 1,487 (the fence
polls), `JOBS` 4.45, `VMOSTORE` 16.5, `FRAME` 1,714, `PALLOC` 227, `HEAP` 3.7.

## 1. The design: one worker thread per kind of work, machine-wide

**Decision: per machine, one kernel thread per kind** (device; later dying VMOs, pager notices, burials), not per hart. Why:
- The work is rare (0.05 percent of call entries reach the drain today) and comes in bursts tied to lifecycle events (a driver's exit, a
  domain's destroy, a hart going offline).
- The device work is serialised by the IOMMU unit anyway: one command queue, fences complete in order (IOMMU-SPEC 6). Per-hart workers would
  queue behind the same unit.
- Per-hart workers would need their pending work moved when a hart goes offline, and N sleeping threads; a worker per kind needs neither.
- One thread per kind, not one for all kinds: a device unit may spin on a fence for up to `IOMMU_FENCE_BOUND` (100 ms); it must not hold up
  a VMO drain or a burial behind it.
- **The queue is not a lock.** Producers never take a lock to post: they record the work in state the kind already owns (the store's
  `Detaching` domains and `Revoking` vectors, a pending set of indices) and then ring a per-kind doorbell, one atomic word that is written
  only on its 0 to 1 transition. The consumer is the kind's one thread, so there is no consumer contention. The interface (`post`) names no
  hart, so a later change to per-hart or more workers changes no caller.

**Pure half: `kcore/src/deferred.rs`** (`no_std`, `forbid(unsafe_code)`, host- and loom-tested):
- `Doorbell(AtomicBool)`.
  - `post(&self) -> bool`: `if self.0.load(Acquire) { return false }`, then `!self.0.swap(true, AcqRel)`. True means "newly rung: the
    caller kicks". The load first keeps the line clean while the bell is already rung.
  - `take(&self) -> bool`: the consumer's `swap(false, SeqCst)`.
  - `rung(&self) -> bool`: `load(SeqCst)`.
- `PendingSet { words: Box<[AtomicU64]> }`, sized once at boot (allocation-free after).
  - `set(&self, i) -> bool`: `fetch_or(bit, AcqRel)`; true if the bit was clear.
  - `take_from(&self, i) -> Option<usize>`: the next set index at or after `i`, cleared with `fetch_and(!bit, AcqRel)`. Only the kind's
    worker calls it.
  - ODV1 needs no `PendingSet`; ODV2 uses one for placement requests. It is built here because it is part of the interface.

**Kernel half: `kernel/src/deferred.rs`.**
- `pub struct Worker { kind: BootKthread, name, prio, bell: Doorbell, tid: AtomicU64, running: AtomicBool, unit: fn() -> Unit }`, where
  `enum Unit { Done, More }`. Each `Worker` is a `static`.
- `start(&'static self)`: at boot, through `thread::spawn_boot` (a new `BootKthread` variant per worker, so the window counts its slot,
  `kcore::kwindow`).
- `post(&self) -> bool`: lock-free. It may be called holding any lock, in IRQ context. It never wakes. True: the caller must `kick`.
- `kick(&self)`: `thread::wake(tid)`. Never with a lock held (K4, `thread::wake` asserts it).
- `post_and_kick(&self)`: for a caller that holds no lock.
- `post_owed(&self)`: for a caller inside a section. It posts and, if newly rung, sets this worker's bit in a new per-hart word
  `PerHart::kicks: AtomicU8`. The owed kicks are made where the hart already makes a section's collected wakes: `user::deliver_wakes`
  (after `bkl::unlock` lets the lock go) and `wake::deliver_irq_wakes` (IRQ context). `deferred::kick_owed()` is called at the end of both.
- `help(&self) -> Unit`: one unit run by a creating call short of room, at its own priority (exception 2's "a creating call that helps it
  only when short of room"; the pattern of `collector::help`). It sets `running` and clears it after; two runners of one kind are
  serialised by a `try` on `running`: the loser does not help and goes on to its refusal path.
- `idle(&self) -> bool`: `!bell.rung() && !running`.

**The thread's loop:**
```
loop {
    wait_lockfree(|| self.bell.rung(), u64::MAX)    // prepare first, then look (SCHED-SMP-SPEC 3.7)
    self.bell.take();                               // before the scan: work posted after this rings again
    self.running.store(true, Release)
    while (self.unit)() == Unit::More { irq::window(); }   // KW1: a preemption point between units
    self.running.store(false, Release)
    irq::window();
}
```
- `thread::wait_lockfree(ready, deadline)` is new. It is the body of `wait_deadline_futex_quiet` (prepare, look, sleep; no `OBJ0`) without
  that function's in-a-trap assumption. `wait_deadline_private` is not used: it takes `OBJ0` through `wait_deadline_registered`.
- The producer writes its work, then posts (`AcqRel`). The consumer takes the bell, then scans. So a post either lands before the take, and
  the scan sees its work, or after it, and the bell is rung again and the sleep's look sees it.
- The worker holds no lock across a unit boundary. Its priority is `DEFERRED_PRIO = 8`, the collector's: background, below a default user
  thread.

**Census.** Each worker thread is a background path of its own (`census.rs`: `path::DEVICE_WORKER`, printed `device_worker`, as the
collector has `collector`).

## 2. The device worker (`deferred::DEVICE`)

**The unit** (`iommu::device_unit() -> Unit`, replacing `iommu::drain`, `kernel/src/arch/riscv64/iommu.rs` about lines 772-797). In order,
each bounded:
1. `ksys::iodomain::drain_destructions` for at most 4 domains.
2. `settle_moves` for at most 64 vectors.
3. `settle_vectors` **without its retire wait loop** (`ksys/src/iodomain.rs` about lines 1431-1447: today it polls `e.irq` (`AIA`)
   until no route is dead, up to four fence bounds). The route work already says when a route's last identity is retired: `aia.rs:deliver`'s
   `t.vecs.retired(..)` (about line 1038) posts to the worker. The unit credits whatever `take_spent` gives when it runs, and polls nothing.

It returns `More` while `IoDomains::unfinished()` is true and it made progress in this unit; otherwise `Done`. Work that waits on another
hart's retire comes back with that hart's post. `UNFINISHED` and `VECTORS_DUE`
(`aia.rs` line 283) are deleted: the bell replaces them (P17).

**The worker's environment takes no `OBJ0`.** Today the settle functions run `Kenv::irq` / `irq_iommu`, which open with
`user::with_caller_opt` (`OBJ0`).
- `ksys::iodomain::IrqCtx.objs` becomes `Option<&mut Kobjs>`, and `caller` stays an `Option`.
- A second `IoEnv` impl, `WorkEnv` (`iommu.rs`), has `irq` = `aia::with_irq` alone and `irq_iommu` = `aia::with_irq` + `LazyIommu`, with
  `objs: None`.
- `finish_destroy`, `drain_destructions`, `settle_destructions`, `settle_vectors`, `settle_moves`, `retarget` and `resettle` must not
  touch `c.objs` (by reading they do not: `domain_gone`, `revoke_end`, `take_spent`, `next_to_settle`, `retarget_begin` and `fenced` take
  no `Kobjs`). If one does, stop and write a decision item.
- Its job credits (`c.jobs`) are the atomic ledger's after `ledger-scale` (LGS3).

**Who posts** (`deferred::DEVICE.post`, then a kick by the rule of section 1):

| Site | Today | After |
|---|---|---|
| `wake.rs:bury`, arm `IoDomain` (line about 352) | `iommu::closed` (6.3 step 1 under `IOMMU`) | unchanged (step 1 stays at once: "begun"), then `post_owed` |
| `wake.rs:bury`, arm vector `Interrupt` (about 371) | `iommu::vector_closed` (revoke steps 1-3), sets `VECTORS_DUE` | unchanged, then `post_owed` |
| `aia.rs:deliver`, the work loop's `opened` with `o.held` and `retired` (about lines 1013, 1038) | `VECTORS_DUE.store` | `post` inside the `AIA` hold; `kick` once after the loop, from IRQ context, with no lock held |
| `ksys::iodomain::iodomain_destroy` tail (about lines 984-998) | `settle_destructions(e); settle_vectors(e)` | deleted: `post_and_kick`. The call's own `finish_destroy` stays on the call (census 2.7 finding 3) |
| `iodomain_grant_vector` tail (about line 1264) | `settle_vectors(e)` | deleted: `post_and_kick` |
| `resettle` (about line 1469), in `grant_in` and `move_vector_here` | `settle_moves` on the call | `post_and_kick` |
| `iodomain_create` head (about line 528) | `drain_destructions(e)` | deleted. Instead, a create refused with `BadState` ("a live domain exists for the device") or `NoMemory` (store or soft-context ids full) while `IoDomains::unfinished()` runs `DEVICE.help()` and retries, at most until `unfinished()` is false (exception 2: short of room; also exception 4, owner answer 8) |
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
  worker's. The device may be claimed again at once: `iodomain_create` helps (above), so a re-claim never sees `BAD_STATE` for a
  destruction in progress. The job's charges come back when the worker ends the destruction.
- *A vector by its last handle's close:* revoke steps 1-3 at the close (the vector is dead: its file disabled, its entry invalid); the
  fence, the retire and the credit are the worker's.
- `debug_stat` gains (admin, owner answer 9):
  - 354: posts to the device worker;
  - 355: units it ran;
  - 356: units run by helpers;
  - 357: 1 while the device worker is not idle.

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
  revoke it did not begin, besides `iodomain_destroy`'s own and a creating call's help".

The spec text this needs (IOMMU-SPEC 4.1 the new signal, 4.5 and 6.3 last paragraph, 10.3 step 2) is an owner-approved amendment: NOTES
(b). **This slice does not merge before that amendment is approved.**

## 3. Two-step pairs

- **P15** (`settle_vectors`, `settle_moves`, `retarget`: cursor loops across holds). One consumer now (the worker), plus
  `iodomain_destroy`'s own `finish_destroy` and a helper. The `let _ =` tolerance (c) stays. The loop cursors (`from`, the 4096 bound) are
  per unit and restart each unit, so a list changed between units is rescanned, not assumed.
- **P17** (`drain` against `closed` and `vector_closed`, through `UNFINISHED` and `VECTORS_DUE`). Gone: the flags are deleted. The burial
  posts after its own step under the lock (the store's `Detaching` or `Revoking` state is written before the post, which is `AcqRel`), and
  the worker reads the store under the lock. The every-call-tail `swap` is gone with them.
- **P10, P12, P14 (i)**: untouched here (ODV3, ODV4).

## 4. Locks

- New: none. The doorbell and the pending set are atomics. `PerHart::kicks` is per hart.
- Taken by the device worker: `AIA` (route changes it completes: exception 3, the controller's), `IOMMU` (exception 3: the unit's own work),
  the memory classes as `mem-locks` left them (refills only), and the objects' `OBJ` (one take per `TERMINATED` raise). No `OBJ0`.
- No lock is taken in IRQ context that was not taken there before: the work loop's post is an atomic.

## 5. Allow-list rows

- **Removed (2):** `AIA call_tail_drain`, `IOMMU call_tail_drain`.
- **Unchanged:** `OBJ0 call_tail_drain` and the memory classes on `call_tail_drain` stay for `drain_dying` and `send_notices` (the memory
  epic's).
- **Added (moved takes, as #913 and #914 added `switch_reap` and `call_tail_drain`):** `AIA device_worker` (exception 3),
  `IOMMU device_worker` (exception 3), and a row for each memory class the gate run shows on `device_worker`, with the exception
  `mem-locks` gave that class.
- **Sites:** `IOMMU` loses `drain`'s `STATE.lock` (37 to 36). No new site of a covered class: the worker reaches the store only through the
  existing `e.iommu` / `irq` sites.
- Allow-list rows on `IODOMAIN_CREATE`, `IODOMAIN_DESTROY` and `IODOMAIN_GRANT_VECTOR` stay (their own takes). Their per-entry rates drop:
  the shared settle tails leave them (census 2.3).

## Requirements from other epics (fix plan, 2026-12-08)

Collected from the planners' cross-epic notes; each is part of this ticket.
- **The work-item interface** (OMM1, OMM4, OLF3, ORG1 depend on it): an item is a **static or intrusive node with an atomic "queued" flag**, embedded in the object or a static (OLF3's `ProcBody::teardown_work`, OMM4's `DRAIN_WORK` and `NOTICE_WORK`, OMM1's `PAGER_DEATHS`). Queuing takes no lock, allocates nothing, never fails, and is legal from any context with interrupts off and any lock held (OMM1 queues from under a channel's `OBJ`). A second queue of an item already queued is a no-op.
- **The census path**: the worker runs under a path of its own (`device_worker`, and one per kind the other epics add). A call refused for want of room that helps a pending drain first (OMM4, exception 2) enters the worker's path for the help (`census::enter_off`), so the allow-list needs no row on the call.
- **ORG1's burials**: ORG1 calls the device arms of `user::destroyed` (`iommu::closed`, `iommu::vector_closed`, the wired interrupt's release) in the closer's context with no lock held. ORG1 comes after this ticket in the same epic: it queues each arm to the device worker built here (step 1, the quarantine, stays at once). `lifecycle.rs:teardown` stops calling `iommu::drain`.

## Acceptance, written first

- **Host, `kcore/tests/deferred_model.rs` (loom and shuttle).** Two producers each write a work item (an atomic counter standing for the
  store) and `post`. The consumer runs the loop with a modelled prepare / look / sleep (a loom park flag that `kick` sets).
  - Property: every item written is seen by a scan that starts after its post, and the consumer never sleeps with an item unseen.
  - Negative control: the consumer looks before it prepares (the old look-then-sleep order). Loom must find the lost wake.
  - `PendingSet`: two setters and the taker. Every index set is taken exactly once after its set, or is still set at the end.
- **Suite, `device_teardown_is_off_other_calls`** (new). Process A, on hart 1:
  - creates a domain, maps a page, grants a vector, then closes the vector, then the domain;
  - repeats 50 times.
  Meanwhile process B, pinned to hart 2, runs 2,000 `channel_write`/`channel_read` pairs and 500 `vmo_read`s.
  - Before and after: `debug_stat` 351 for (`AIA`, `IOMMU`) on B's paths (`CHANNEL_WRITE`, `CHANNEL_READ`, `VMO_READ`). All deltas
    zero.
  - After A ends: `debug_stat` 357 reaches 0 within 2 s, then the leak oracle and A's job usage are back to their baseline.
  - Precondition: burials run off the calls' tails (the registry epic's burial worker; `CLEANUP_HINT` is machine-wide, so today B's next
    call may bury A's vector and take `AIA` and `IOMMU` itself). If ODV1 lands before that ticket (NOTES (e) 1), this test lands with that
    ticket, and ODV1's own checks are the kernel test below, `iodomain_destroy_terminates`, and `debug_stat` 353 for `call_tail_drain`
    showing no entry during a run where no VMO dies.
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
  It posts to the device worker and checks the takes land on `device_worker`, none on the test's path 200.
- **The census (epic gate):** `AIA` and `IOMMU` have no `call_tail_drain` row; `OBJ0` has no `device_worker` row.

**Review.** **Fable**, in this PR (a new kernel thread, a wait protocol and the lock paths of teardown). **PR.** One PR into
`epic/obj0-devices`. Size: 900 to 1,300 lines of diff.
