---
id: ODV3
kind: slice
title: "obj0-devices 3: the device calls with no global lock: the caller view, objects made the hot way, the source's owner word as a claim, a grant's object made outside AIA, the DMA backstop as one reservation"
area: kernel
horizon: long
complexity: H
change_risk: H
epic: obj0-devices
blocked_by: [ODV2]
refs: [ODV0, ODV2, ORG4, ORG5, OD316, OD326, OD329, OD337, IOMMU-SPEC, SYSCALLS, docs/records/notes/2026-12-08-obj0-inventory-devices.md, docs/records/notes/2026-12-08-obj0-inventory-memory.md]
---

**What.** The device calls stop taking `OBJ0`: `iodomain_create`, `iodomain_map`, `iodomain_unmap`, `iodomain_destroy`,
`iodomain_fault_read`, `iodomain_grant_vector`, `vmo_create_dma_in` (S6 to S9, `Kenv::obj`, `obj_iommu`, `irq`, `irq_iommu` in
`kernel/src/arch/riscv64/iommu.rs` about lines 527-655), and `interrupt_create`, `resource_dtb` and `vmo_create_physical` (S11:
`trap.rs:object_call`'s `bkl::section(dispatch)`, through `wide_sections`, about line 2540). And the destroyer's arms of a vector and a wired interrupt
(LA4 S14, S15: `bury`'s `any_state`, now `user::destroyed`'s sections under ORG5's `object_cleanup` path): section 9a.

Fields: F1 (the source's owner word), F2 (`dtb_vmo`), F8 and F9 (`IoDomainObj.domain`, `.job`, `.destroyed`), F11 (the caller's table and
job). F3 to F7 and F10 are ODV2's.

Two-step pairs: P1, P12, P13, P14. Also the DMA backstop pair of the memory inventory (LA5 P12, census 5.1's answer to LA5 O5: "it goes to the
fix plan's device epic as a two-step pair to add"), here **P18**.

**Uses from the registry epic** (on `main` before this epic starts): ORG4's `CallCx`, `dispatch_view` and `free_of_obj0` (the caller with no `OBJ0`;
its `room` is the creating call's room path a hot creation's `HotError::Full` falls back to, `hot.rs:create_hot` → `Out::Fallback`), ORG2's creation
from the slot cache, ORG4's kernel-table accessor.

**Owner answers used:** 8 (`vmo_create_dma_in`, `iodomain_create` are administrative), 3 (`iodomain_map` / `unmap` are steady state).

## 1. The caller view replaces `with_caller` (F11)

`ksys::iodomain::IoObj { objs: &mut Kobjs, handles: &HandleTable, job, mem }` becomes:

```
IoObj { v: &mut View<'_, KObj>, ht: &HtCell, job: JobId, mem: &mut dyn MemAccess<M>, room: Option<&mut CreateRoom> }
```
- It is built from ORG4's `CallCx` (review M8: the plan's one caller with no `OBJ0`): `own_pid` → `proc_head` (the call's epoch pin) → its `HtCell` and
  job; a `View` of `obj_shared()`; the call's answer and dying list, delivered by `call_end`. `device_domain_call` receives the call's one `CallCx` from `dispatch_call` as a parameter (ORG4); no `with_caller_view` is written.
- A lookup takes no lock (`ipc::resolve_entry`, OD276).
- An insert takes the caller's `HT`, through the cell, after every `OBJ` of the section is let go (`HT` is never taken under `OBJ`). This is
  the hot creations' sequence in `kcore::ipc_hot::create_one`.
- `IrqCtx` gets the same view in place of `objs` + `caller`.
- `Kenv::obj`, `obj_iommu`, `irq`, `irq_iommu` keep their shapes and take no `OBJ0`, no `HT` around `AIA`, and no `JOBS` (the ledger is
  atomic after `ledger-scale`).

**The `kcore::ipc` functions these calls use get `View` versions** in a new module `kcore/src/ipc_dev.rs` (one implementation: the
`&mut Kobjs` entry points call them through `Registry::view`, as `ipc_hot` does):
- `iodomain_of`, `iodomain_mark_destroyed`, `iodomain_fault_read_done` (ODV2), `iodomain_fault_added`;
- `interrupt_of`, `interrupt_kind_of`, `interrupt_ack` (wired);
- `resource_of`, `job_of`, `payer_of`;
- each one take of the object's `OBJ`.

**Objects are made the hot way.** New creators in `kcore::ipc_hot` beside `event_create`, each a `create_one`:
- `iodomain_create` (the body `IoDomainObj { domain, job, fault: false, fault_seq: 0, destroyed: false }`, its job retained);
- `interrupt_create` (`IrqObj { irq, vector: None, .. }`);
- `vector_create` (`IrqObj { irq: 0, vector: Some(v), .. }`).

The DMA VMO, the physical VMO and the device tree's view use the existing `vmo_object_create`. A `HotError::Full` is answered by ORG4's room path
(`CallCx::room`, `room_decide`, `room_restart`), never by a section under `OBJ0`.

The three calls of S11 (`interrupt_create`, `resource_dtb`, `vmo_create_physical`) leave `object_call`'s list (`trap.rs` about line 2381) and
`wide_sections` (about line 2540): they join ORG4's `free_of_obj0` and run through `dispatch_view` with the call's `CallCx`, no section.

## 2. `interrupt_create`: the owner word is a claim (P1, F1)

`kcore::irqown::IrqOwners` (the whole file is 82 lines):
- `CLAIM = u32::MAX` (no slot index reaches it: the registry's capacity is far below 2^32).
- `claim(&self, irq, cells, owns) -> Result<(), Status>`:
  - read the word;
  - if it names a live object that `owns` says is an interrupt object of `irq`, or it is `CLAIM`: `BAD_STATE`;
  - else compare-and-swap from what was read to `CLAIM`;
  - on a lost race, `BAD_STATE` (another creator won).
- `set(irq, obj)`: compare-and-swap `CLAIM` to `obj.index() + 1`. It cannot fail: only the claimer writes over `CLAIM`.
- `unclaim(irq)`: compare-and-swap `CLAIM` to 0.
- `release_unless_owned`: a word that is `CLAIM` counts as owned, so it returns false and the burial leaves the route alone.

**`interrupt_create`** (`trap.rs:interrupt_create_call`, about line 2815, and `interrupt_create_check`, about line 2850), in order:
1. resource and payer (view);
2. the source allowed;
3. `claim`;
4. `admit`;
5. `aia::take` (`AIA`, `IRQSRC(irq)`: ends a route the source still has, as today);
6. `ipc_hot::interrupt_create`;
7. `set`;
8. `aia::enable` (`IRQSRC(irq)`).

A failure after step 3 runs `aia::release(irq)` if step 5 was done, then `unclaim`.

Why it holds:
- Two creators: one `claim` wins.
- An older object's burial between steps 3 and 7: it sees `CLAIM` and does not release the route `take` installed (P1 (ii)).
- A burial before step 3: it cleared the word, or found it 0, and released under `AIA`. Then `take`, under `AIA` too, installs after it.

## 3. `iodomain_grant_vector`: the object is made outside `AIA` (P14)

- **P14 (i)** (the Free check under `IOMMU`, then `grant_begin` under `AIA`): (c) kept. `grant_write` → `vector_grant` refuses a slot that is
  not Free, and the loser's `grant_cancel` gives its identity back (to the worker since ODV1).
- **P14 (ii)** (`grant_attach`, `ksys/src/iodomain.rs` about line 1359: today the state check, the object's creation with its quota charge
  and `HT` insert, and `attach` are one `AIA` hold): fix (b).
  1. With no `AIA`: `ipc_hot::vector_create(v)` makes the object and the caller's handle.
  2. One `AIA` hold: `Vectors::attach(v, obj)` checks `state == Live` and `gen == v.gen`. If they hold, it writes the route words (`obj`,
     `place` = (gen, 0), then `head` Live), `UNPLACED += 1`, `file_arm`. If the arm took a bit, the object fires: `OBJ` under `AIA`, which
     the order allows.
  3. If `attach` refused (a revoke or the domain's destruction came between): close the new handle. The call answers `BAD_STATE`, as
     today. The object's burial calls `revoke_begin`, which does nothing here: `Vectors::revoke` (`kcore/src/iovec.rs` about line 771)
     filters on `r.obj.is_some() == closing` and on the route's `gen`, and this route never had the object.
  4. If step 1 fails (a full table, the quota, or `Full` that the room path could not cure): `revoke_orphan` under `AIA` + `IOMMU`, as
     `grant_attach` does today. The worker completes the revoke (ODV1).
- A thread of the caller that guesses the new handle before step 2 finds the route's `obj` is not its object: an ack is `BAD_STATE`, and a
  wait just waits. Nothing is fired twice.
- A close of the new handle by such a thread before step 2: `attach` still finds the route Live and attaches a dead object. The burial ran
  before `obj` was set, so `revoke` found `obj` None and did nothing. To close this, `attach` checks, in its `AIA` hold, that the object is
  still live: one `OBJ` take of `with_obj(obj)`, which the order allows under `AIA`. If it is not, `attach` does `revoke_orphan`'s steps
  itself.
- `AIA` is then held only over table steps; no `HT` and no creation under it (H4).

## 4. Domain object fields (F8, F9) and P12, P13

- F8 (`domain`, `job`): set at creation, never changed. Read in the same `OBJ` take as F9 (`ipc_dev::iodomain_of`).
- F9 (`destroyed`): `iodomain_mark_destroyed` is one `OBJ` take. `iodomain_destroy` marks the object, lets `OBJ` go, then begins the store's
  destruction (`IOMMU`, and `IODOM` after ODV4). It is no longer one section with the store step.
- **P12** (object check, then the store's step): (c), as LA4 says the code already does.
  - `map_begin` and `unmap_begin` refuse a domain that is not `Attached` (`BadState`); `undo_hold` unmarks and refunds; `map_end` handles
    `Dropped` and `Leaked`.
  - The error order of OD171 (a destroyed domain's `iodomain_unmap` is `BAD_STATE` before `INVALID_ARGS`) holds because the object flag is
    still read first.
  - A destroy that comes between the flag's read and the store's step is OD170's case: OK, the destruction took the record.
- **P13** (`vmo_create_dma_in`: resolve, build, publish): (c). The caller's process may end between; `CallCx`'s caller is then killed (its
  `killed` word, ORG4), the build is undone (`dma_abort`) and nothing is published.
- **P10** is ODV4's (unchanged here).

## 5. F2: the device tree's VMO

`UserState.dtb_vmo` (written once by `trap.rs:retain_dtb`, line 2793, under `locked_state`) becomes `user::DTB: OnceWords` (two
`AtomicU64`s and a `ready` flag), stored once at boot before user mode. `resource_dtb` reads it with no lock: `resource_of` and `payer_of`
over the view, `admit`, then `vmo_object_create` of a view of that VMO (the VMO's retain is its family's, as today).

## 6. `vmo_create_physical`

It leaves `ksys_section` and runs with:
- `resource_of` and `payer_of` over the view;
- `devwin::in_window` (boot-built, read-only);
- `MAX_PHYSICAL_PAGES`, `admit`;
- the VMO store's `reserve_one` and `create_physical` under the new family's own lock (`VMO`);
- `vmo_object_create`.

No `AS`: a physical VMO maps nothing at creation, so `Spaces::of_cell` is not taken (today it is, through `ksys_section`'s memory session).

## 7. P18: the DMA backstop (LA5 P12; census 5.1, LA5 O5)

**Today.** `vmofam.rs:Session::open_cell` (lines 593-604) sets each family's share of the machine's DMA backstop. The share is
`DMA_CAP - (DMA_TOTAL - this family's)`, on the comment "only calls, which the object lock serializes, make DMA pages, so the others cannot
grow meanwhile". `Vmos::dma_begin` (`kcore/src/aspace.rs` about line 2977) checks `pages <= dma_total_cap - dma_pages`.
`DMA_TOTAL` is updated at each section's end (`vmofam.rs` lines 733-739). Without `OBJ0`, two families' `dma_begin`s in parallel each see
the other's pages as not yet taken, and together pass the cap.

**Fix: one reservation, checked and taken in a single compare-and-swap.**
- New trait `kcore::aspace::DmaBudget { fn reserve(&self, pages) -> bool; fn release(&self, pages); }`. The kernel's impl is `DMA_TOTAL`:
  `reserve` is `fetch_update(AcqRel, Acquire, |t| (t + pages <= cap).then(t + pages))`; `release` is `fetch_sub`.
- `dma_begin` takes `&dyn DmaBudget`:
  - `pages > cap` → `OutOfRange` (INVALID_ARGS);
  - `!reserve(pages)` → `NoMemory`;
  - a failed charge → `release(pages)`.
- Every place that lowers `dma_pages` calls `release` for the same count:
  - `dma_abort` (aspace.rs line 3054);
  - the free of a dying DMA VMO's frames (lines 5375 and 5530, reached from `drain_dying`).
- `publish` stops writing `DMA_TOTAL` (vmofam.rs lines 735-739; `cell.dma` stays, for the per-family figure).
- `set_dma_share`, `dma_total_cap` and the share logic in `open_cell` and `kcore::vmofam` (lines 553-687) are deleted. `dma_backstop`
  stays, as the cap.
- `vmo_create_dma_in` is administrative (owner answer 8), so one shared atomic word written per call is fine. It is not a lock.
- The backstop is exact (the spirit of owner answer 7).

## 8. Locks

- No new class.
- After this slice the device calls take:
  - the caller's `HT` (inserts);
  - objects' `OBJ`;
  - `AIA` (table steps of grants, moves, destructions, `interrupt_create`);
  - `IRQSRC` (`interrupt_create`);
  - `IOMMU` (+ `FRAME` refills);
  - the VMO family's `VMO`;
  - and, through a `Full` creation, whatever the registry's room path takes.
- No `OBJ0`, no `JOBS`.
- The fence waits are unchanged here (one `IOMMU` take per poll until ODV4).

## 9a. The destroyer's arms of a vector and a wired interrupt (LA4 S14, S15; review M1)

`user::destroyed`'s `Interrupt` arms (ORG1; the inventory's `bury` arms) open an `any_state` section today (S14: around `iommu::vector_closed`; S15:
around `irq_owners.release_unless_owned` and `aia::release`). With this ticket neither reaches `UserState`:
- **S14** (vector): `iommu::vector_closed` runs with no `OBJ0` (its `Kenv` takes no `with_caller_opt`, section 1): `AIA`, then `IOMMU` (the order
  allows it), revoke steps 1-3 at once (the quarantine, OD337 (2)), then ODV1's `DEVICE_UNIT` queued (ORG1).
- **S15** (wired): `irq_owners` is the static `kcore::irqown::IrqOwners` (F1, section 2); `release_unless_owned` reads the owner word with no lock and
  the `owns` closure takes the object's `OBJ`; `aia::release` takes `AIA` then `IRQSRC(irq)`. No `OBJ0`.
- `IoDomain`'s arm (`iommu::closed`, S13) already takes no `OBJ0` after section 1.
So the device arms of `object_cleanup` take no `OBJ0`; the exception arm (OLF4) and the process arm (OLF3) are the others' to take out.

## 9. Allow-list rows

- **Removed (10):** `OBJ0` on `IODOMAIN_CREATE`, `IODOMAIN_MAP`, `IODOMAIN_UNMAP`, `IODOMAIN_DESTROY`, `IODOMAIN_FAULT_READ`,
  `IODOMAIN_GRANT_VECTOR`, `VMO_CREATE_DMA_IN`, `VMO_CREATE_PHYSICAL`, `INTERRUPT_CREATE`, `RESOURCE_DTB`.
- The burials' takes are on ORG5's `object_cleanup` path and `notify` has no cleanup (ORG1), so nothing else lands on these paths; a gate take on
  one of the 10 means this PR is not done.
- `TT` on these paths (the dispatcher's four per call, census 2.2) went with TTB1, before this epic.
- **The destroyer's arms (9a):** no row on a call path (they are on `object_cleanup`); `OBJ0 object_cleanup` keeps its label `to go: OLF4` (the
  exception arm is the last); `AIA`/`IOMMU object_cleanup` keep `exception 3, OD337` (ORG5 owns them).
- **Sites:** `OBJ0` loses `with_caller` and `with_caller_opt` in `iommu.rs`, and the S11 section's share. Count in the PR.

## Requirements from other epics (fix plan, 2026-12-08)

Collected from the planners' cross-epic notes; each is part of this ticket.
- **The DMA backstop (P18)** is this ticket's: `kcore/src/aspace.rs` `dma_begin`/`dma_abort` and `kernel/src/vmofam.rs` `open_cell`/`publish`. The memory epic does not touch them.
- Uses ORG2's creation path, ORG4's `CallCx`, room path and kernel-table accessor; all on `main` before this epic starts (ODV0 is blocked by ORG0).
- Its suite tests run ORG5's `census_noise()` in their window.

## Acceptance, written first

- **Host, `kcore/tests/irqown_claim.rs` (loom).** Two creators (claim, take, set, enable; `take` and `release` model `AIA` as a mutex over
  a route cell) against the burial of an older dead owner (`release_unless_owned`, then `release`).
  - Properties: at most one creator succeeds; the winner's route is live at the end; no route is ended by an older object's burial after a
    claim.
  - Negative control: today's code (no claim, `set` after `take`). Loom finds the route ended under the new owner (P1 (ii)).
- **Host, `kcore/tests/dma_budget.rs` (loom).** Two families' `dma_begin` of `cap/2 + 1` pages each, in parallel: exactly one succeeds, and
  the reservation never exceeds the cap.
  - Negative control: the old share computation from a snapshot of `DMA_TOTAL`. Loom finds both succeeding.
- **Host, `ksys/tests/iodomain_calls.rs`:** the existing call tests run over a `View`-based `IoEnv` model (the test env gains it).
  `a_granted_vector_fires_once_per_pending_bit_and_acknowledges` stays green. A new test: a revoke between `vector_create` and `attach`
  answers `BAD_STATE`, the handle is closed, and nothing leaks (the model's object count and charges at baseline).
- **Suite, `device_calls_take_no_global_lock`** (new): 20 rounds of `iodomain_create`, a map of 4 pages, an unmap, a grant, an ack, a fault
  read, a destroy and a wait for `TERMINATED`; `vmo_create_dma_in`, `vmo_create_physical`, `resource_dtb`, `interrupt_create` on the RTC
  and its close.
  - `debug_stat` 351 for `OBJ0` on each of the ten paths: delta 0.
  - `JOBS` has no row by then (`ledger-scale`).
- **Suite, `device_destroyers_take_no_global_lock`** (9a): 50 rounds of closing the last handle of a granted vector and of a wired interrupt object
  (the RTC's); the `OBJ0` cell of `object_cleanup` rises by none of them (a round with an exception channel closed in between is the control: it
  still rises until OLF4).
- **Suite, existing:** the IOMMU and interrupt tests (`iodomain_*`, `interrupt_object_fires_and_masks`, `msi_*`, the OD171 error-order
  test, the DMA backstop test) stay green.
- **Negative control:** a build feature `fault-dma-share-snapshot` restores the share logic. The host loom test above is its check (the
  suite cannot race two families deterministically).

**Review.** **Fable**, in this PR (handle resolution and object creation off the global lock, the claim protocol). **PR.** One PR into
`epic/obj0-devices`. Size: 1,200 to 1,700 lines of diff.
