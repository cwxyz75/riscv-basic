---
id: ODV4
kind: slice
title: "obj0-devices 4: the IOMMU unit's lock only to submit and for faults: a lock per device domain, fence waits that take no lock"
area: kernel
horizon: long
complexity: H
change_risk: H
epic: obj0-devices
blocked_by: [ODV3]
refs: [ODV0, ODV1, ODV2, ODV3, OD166, OD168, OD170, OD326, OD329, T274, IOMMU-SPEC, SCHED-SMP-SPEC, docs/records/notes/2026-12-08-obj0-inventory-devices.md]
---

**What.** Owner answer 3: `iodomain_map` and `iodomain_unmap` are steady state (design for per-request mapping as Linux NVMe does). The
IOMMU lock is per unit (exception 3), but a fence poll must not take it per poll. A device fault is rare and may take the unit's lock.

Today one lock, `IOMMU` (`iommu.rs:STATE`, line 190), covers:
- every domain's records (inventory I1, I5 to I7);
- the unit (I2 to I4);
- every poll of every fence: `ksys/src/iodomain.rs:wait`, line 328, takes it once per look (`e.iommu(|s, ..| w.look(..))`). The census
  counts 1,487 takes per drain entry, nearly all of them polls.

Per-request mapping from several drivers would serialise on it for every leaf write and every poll.

After this slice:
- a domain's records are under a lock of that domain, **`IODOM`**;
- the unit's lock is taken only to submit commands, to write the device directory, to allocate a soft-context id or a domain slot, for the
  fault queue, and by `debug_stat`;
- a fence is waited for with **no lock**.

LA4 H7, H8 and H9 (i).

## 1. Fence waits with no lock (H8)

The ticket is a count of commands pushed (`iommucore::cmdq::CmdQueue::ticket` = `pushed`). The IOMMU's `cqh` register is a ring index.
Today `refresh` turns the index into a count (`retired`) under the lock (`kcore/src/iodomain.rs` line 1541, `cmdq.rs:completed`).

**Lock-free version:**
- The unit publishes `pushed` in an atomic `iommu::PUSHED: AtomicU64`. It is stored (`Release`, only when it changed) each time the unit's
  lock is let go after a submit (`Kenv::locked`, `LazyIommu::let_go`), so after the `cqt` write.
- A waiter:
  1. loads `PUSHED` (`Acquire`);
  2. then, after a `fence r, i` (ordering the load before the device read), reads `cqh` (MMIO, no side effect);
  3. computes `retired_seen = pushed - ((pushed as u32).wrapping_sub(head) & (entries - 1))`, a new pure
     `iommucore::cmdq::retired_seen(pushed, head, entries)`.
  - It is done when `retired_seen >= ticket`.
  - If not done, it reads `cqcsr` (MMIO) and stops with `Failed` if `Cqcsr::failed()`. A head at or above `entries` is `Failed` too, as
    `completed` refuses it.
- **Why it is safe** (it may under-count, never over-count):
  - The kernel's `tail` equals `pushed mod entries` (both start at 0 and move together in `push`; `CmdQueue` gains a debug assertion), and
    at most `entries - 1` commands are outstanding.
  - With `pushed` read first, a head that has not passed the snapshot's tail gives exactly the commands retired.
  - A head that has run past the snapshot's tail (commands queued after the load completed meanwhile) gives `retired - entries` or less: an
    under-count, so "not yet", and the next look is fresh.
  - The reverse order (head first) can over-count and is wrong. The negative control below keeps it out.
- The unit's own `refresh` under its lock stays exact, so a step that checks "done" under the lock (`destroy_done`, `free_dir_dead`)
  never disagrees with a waiter that saw "done" first: the head only moves forward.
- IOMMU-SPEC 6.4 ("the wait is a poll of the command queue's head, bounded by `IOMMU_FENCE_BOUND`") is unchanged in substance. The bound,
  the leak-and-count rule on expiry and the requeue of an unqueued fence stay.

**The waits:**
- `ksys::iodomain::wait` (line 328) loops on a new `IoEnv::fence_seen(ticket) -> Fence` (no lock).
- An `Unqueued` ticket (the queue was full) is queued again under the unit's lock (`Waiter::look`'s requeue), but only after `PUSHED` or
  `cqh` moved since the last try (room can only appear when the IOMMU consumed something). So a full queue costs one take per command the
  IOMMU retires, not one per poll.
- `Waiter::Vector` reads its ticket under the domain's lock once at the start (`wait_vector`) and again only on `Unqueued`.
- The kernel's own `iommu.rs:fence` (line 337) is the same.

**The other polling loops that take a lock per look** (`wait_until`, `ksys/src/iodomain.rs` line 1206) get a lock-free readiness look
first, from ODV2's route words. They take their lock only when the look says the step can go on:
- `grant_written` (line 1321: until the grant's identity is open): the target identity's word is Live.
- `retarget` (line 1479: until the move's identity is open): the target identity's word is Live.
- `move_vector_here` (line 1451: until no other move is in flight): the route's `head.busy` is clear.

**T274** (the fence waited for by its completion interrupt, sleeping) stays a tidy item; the closing PR of this epic updates its text (ODV0).

## 2. A lock per device domain: `IODOM` (H7)

**New class `IODOM`.**
- One instance per device domain (its slot index in the store).
- Place in the order: **after `KSTACK`, before `IOMMU`**:
  - a domain's steps take table frames and submit commands while they hold it (`IODOM` → `IOMMU`, `FRAME` / `PALLOC` refills);
  - a vector's grant, move and revoke take it under `AIA` (`AIA` → `IODOM`);
  - nothing takes `OBJ`, `AIA`, an `AS` lock or `VMO` under it.
- IRQ context: **yes** (the fault interrupt stores a record in the domain's ring).
- Never two: no step touches two domains.

**The split of `kcore::iodomain::IoDomains`** (`kcore/src/iodomain.rs`, struct at line 751, `Domain` at line 493):
- **`IoUnit`** (under `IOMMU`, one instance per IOMMU unit). It holds:
  - `ddt`, `cmdq`, `quarantine`, `gscids`, `dir_dead` and its ticket;
  - the leaked domains' list, `abandons`;
  - the window counters;
  - a new `by_device` (device id → `DomainId`, a sorted `Vec` with room reserved at create, an administrative call);
  - the slot directory's free list;
  - the seed of the treap priority generator, which each new domain gets its own generator from.
- **`DomainCell`**, one per slot: `{ gen: AtomicU32, dom: klock::Spin<Option<FBox<Domain>>> }` (class `IODOM`, instance = slot index).
  - The cells live in a two-level directory: chunks of 64 cells, each chunk's pointer an `AtomicPtr` stored with `Release` by
    `iodomain_create` under the unit's lock, never freed. This is the shape of `klock::htdir` for handle tables.
  - A `DomainId` (slot, gen) finds its cell with no lock. The `gen` is checked again under `IODOM`.
- **`Domain`** keeps all its fields (`state`, `iopt`, `msi`, `iova`, the `live` / `pending` / `leaked` lists, `tag`, `tables`, `io_pages`,
  `leaks`, the fault ring with ODV2's `added`, `destroy_ticket`, `vectors`, `files`) and gains `prio_state`.
- **Counters** that `debug_stat` 156 and 158 to 161 sum over domains become unit-level atomics, added to by the domain's steps. The
  `releasing` and `revoking` counts and `unfinished()` become atomics.
- **`next_detaching`** (line 2929, a scan today) becomes a `kcore::deferred::PendingSet` of detaching slots, set by destroy step 1 and taken
  by the device worker.

**Each path, after:**

| Path | Takes, in order | How often |
|---|---|---|
| `iodomain_map` (`map_begin`, `map_step`, `map_end`) | `IODOM(d)` per step (state check, `iova`, leaves, table frames); on the last step `IOMMU` inside it to submit the invalidation and the fence; the fence with no lock; `IODOM(d)` to complete | `IODOM` 2 + ceil(pages / `RANGE_STEP`); **`IOMMU` 1 per map** |
| `iodomain_unmap` | `IODOM(d)` per step, `IOMMU` inside the last to submit; the fence with no lock; `IODOM(d)` to complete | `IOMMU` 1 per unmap |
| destroy step 1 (`iodomain_destroy`, a burial) | `IODOM(d)`: state `Detaching`, every vector's file enable cleared; `IOMMU` inside it: the quarantine context, the invalidations, the fence; `DETACHING.set(slot)` | `IOMMU` 1 |
| `finish_destroy` (the call's own, the worker) | the fence with no lock; `AIA` then `IODOM(d)` (`destroy_done`, `domain_gone`); `IODOM(d)` per release step; `IOMMU` once to free the soft-context id, unlink the slot and remove `by_device` | `IOMMU` 1 |
| `iodomain_create` | `IOMMU`: reserve the device in `by_device`, a soft-context id, a slot (a chunk published if needed), the domain's priority seed; then `IODOM(slot)`: the domain built (its root and MSI table frames were allocated before any lock); then `IOMMU`: the directory context and its fence | `IOMMU` 2 (administrative, owner answer 8) |
| a grant, move or revoke of a vector | `AIA` → `IODOM(d)` (vector slot, file frame, MSI entry) → `IOMMU` inside (submit) | `IOMMU` 1 per entry change |
| `iodomain_fault_read` | `IODOM(d)` only | no `IOMMU` |
| the fault interrupt (`fault_one`) | `IOMMU`: one record from the fault queue, its device's `DomainId` from `by_device`, counters and the rate limit; released; `IODOM(d)`: the record into the ring if `gen` matches and the state is `Attached`, else dropped and counted (`debug_stat` 151); `added` and `tag` read; released; then ODV2's raise under `OBJ` | per record (rare, owner answer 3) |
| `command_interrupt` | `IOMMU` | per command-queue interrupt |
| `debug_stat` 147, 150 to 161 | atomics; `IOMMU` only for the directory's frame count | administrative |

## 3. Two-step pairs

- **P10** (`iodomain_create`: device check, then create). The first unit hold now **reserves** the device in `by_device`, so a second
  create for it is refused at that hold, and the later holds cannot lose it. On failure the reservation is removed (and the slot and the
  soft-context id freed) in one unit hold. (c) becomes (a) for the device.
- **P12** (object flag, then the store's step). Unchanged (c): `map_begin` under `IODOM` refuses a domain that is not `Attached`.
- **P19 (new: the fault's two holds).** `IOMMU` gives the record's `DomainId`, then `IODOM` stores it. A destruction, or a slot reused by a
  new domain, can come between. Fix (b): the `DomainId`'s `gen` and the state (`Attached`) are checked again under `IODOM`; if either has
  changed, the record is dropped and counted, as a record for a device with no live domain is today (IOMMU-SPEC 7.4).
- **P11** keeps ODV2's sequence fix. The ring and `added` are now under `IODOM`.
- **P14 (i)**: the Free check of a vector slot and `grant_begin` are still two holds. (c) is unchanged: `vector_grant` under `IODOM` refuses
  a slot that is not Free.

## 4. Locks, summed up

- New class: `IODOM` (section 2).
- `IOMMU`: per command submission, per fault record, per create and destroy's unit steps, `command_interrupt`, `selftest`, the directory's
  frame count. It is never taken per poll or per page.
- In IRQ context: `IOMMU` (as before) and `IODOM` (new; interrupts off, as every spin lock).
- No single-instance lock is added.

## 5. Allow-list rows

- **No row leaves or is added.** `IOMMU` on `IODOMAIN_*` stays (exception 3, owner answer 3), and `IOMMU` on `device_interrupt` stays
  (exception 3: the fault handler). The destroyer's step 1 (a burial: the quarantine) keeps its rows `AIA object_cleanup` and `IOMMU object_cleanup`
  (`exception 3, OD337`, ORG5 their owner); with `IODOM` it takes the domain's `IODOM` and then `IOMMU` once, as the table above says.
- Their rates fall:
  - `IODOMAIN_MAP` from `1 + steps + polls` per entry to 1;
  - `device_worker` (ODV1) by the polls, which were nearly all of the 12.6 million `call_tail_drain` takes.
- **Sites:** the `IOMMU` entry points' count changes with the split (`self.get`, `.iommu`, `.obj_iommu`, `.frame` in `LOCK-ALLOW.md`'s
  Sites table). The PR sets it to what `lock_census.py sites --list` gives, and the count may not rise above today's 37 (ODV1 made it 36).
  `IODOM` is per instance and is not in the table.

## Acceptance, written first

- **Host, `iommucore/tests/cmdq_seen.rs` (property and loom).** A model queue of 4 to 256 entries. A submitter pushes runs of 1 to 16
  commands, the model IOMMU consumes, and a waiter computes `retired_seen` with the loads in the specified order at random interleavings.
  - Property: `retired_seen <= retired` always, and equality once the IOMMU is idle and no submit is running.
  - **Negative control:** the head read before `pushed`. The test finds `retired_seen > retired`.
- **Host, `ksys/tests/iodomain_calls.rs`.** The model `IoEnv` counts the unit closures (`iommu`) and the `fence_seen` calls, with a model
  IOMMU that completes a fence only after 50 looks.
  - A map of 64 pages takes the unit lock exactly once.
  - An unmap: once.
  - `fence_seen` is called about 50 times with no lock.
  - Negative control: the old `wait` (a look under `iommu`): 50 takes.
- **Host, `kcore/tests/iodomain_cells.rs` (loom).** A map's steps (`IODOM`, then `IOMMU` to submit) against a destroy's step 1 (`IODOM`,
  then `IOMMU`) and a fault record's two holds (`IOMMU`, then `IODOM`), on one domain.
  - Properties: no record lands in a `Detaching` domain's ring; a map that loses to the destroy ends `BadState` or `Dropped` (OD170); the
    lock order is never inverted.
  - The existing `kcore` iodomain model tests run unchanged over the split API.
- **Suite, `iommu_unit_lock_per_submission`** (new). 200 maps of 64 pages and 200 unmaps by one driver-like process, while a second
  process on another hart does the same on its own domain.
  - `debug_stat` 351 (`IOMMU`, `IODOMAIN_MAP`) delta ≤ 200, and (`IOMMU`, `IODOMAIN_UNMAP`) ≤ 200.
  - Both domains' mappings correct: a DMA test read through each, the test device of `iodomain_map`'s existing suite tests.
- **Suite, existing:** every IOMMU test (`iodomain_*`, the fence-timeout negative builds `fault-iommu-skip-inval` and the rest, the fault
  ring tests, `pci_virtio_blk_interrupts_through_msix`) stays green. The leak oracles pass.
- **Kernel self-test** `iommu::selftest` is unchanged (it owns the unit lock for its own commands).

**Review.** **Fable**, in this PR (a lock split, a new class, lock-free fence completion). **PR.** One PR into `epic/obj0-devices`.
Size: 1,500 to 2,200 lines of diff, most of it the store's split in `kcore/src/iodomain.rs`.
