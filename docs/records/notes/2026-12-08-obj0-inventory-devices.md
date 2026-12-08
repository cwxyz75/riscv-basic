# OBJ0 inventory: devices (interrupts, `AIA`, `IOMMU`)

Written 2026-12-08 for LA4 (umbrella LA0, OD326). Documentation only, written by reading the code on `main` at 7945b689: no boot and no test was run. It
describes and proposes; it **chooses nothing**. The fix plan, with the owner, chooses; each ticket it writes then carries its locking design (OD326 (5)).
Sites are named `file:function`, never by line. Another engineer is renaming `irq::without` to `bkl::section` on the epic branch; this record says
`irq::without` throughout, as `main` has it.

Anything this reading could not settle is marked **open**, with the question. Nothing under `docs/specs/` was touched.

## 0. Scope, method and counts

**Calls (LA0's table, 12):** `interrupt_create`, `interrupt_ack`, `interrupt_deliver_here`, `iodomain_create`, `iodomain_map`, `iodomain_unmap`,
`iodomain_destroy`, `iodomain_fault_read`, `iodomain_grant_vector`, `vmo_create_dma_in`, `vmo_create_physical`, `resource_dtb`.
**Paths (the ticket's):** a device interrupt (`aia::deliver`), a kernel-owned source's handler (`fault_interrupt`, `command_interrupt`), an MSI vector's
notice (`iommu::vector_notice`), `interrupt_ack`; and the paths those create: the destruction of an interrupt object or a device domain
(`wake::bury`), the tail drain (`iommu::drain`), `hart_set_online`'s evacuation (an `AIA` writer; the call is LA6's), `debug_stat` 3 to 5, 140 to 163
(readers).

**The grep.** The entry points of LA0 (`bkl::lock`, `try_lock`, `ensure`, `in_trap`, `in_trap_uncharged`, `reacquire`, `irq::without`, `with_state`,
`any_state`, `locked_state`, `with_caller`, `with_caller_opt`; I added `with_objs`, which `with_state`s the registry) over the files in scope:

| File | Hits | Where they appear in section 1 |
|---|---|---|
| `kernel/src/arch/riscv64/aia.rs` | 3 | S1, S2, S3 |
| `kernel/src/arch/riscv64/iommu.rs` | 7 | S4 to S10 |
| `ksys/src/iodomain.rs` | 0 | (reaches `OBJ0` only through `IoEnv`'s four methods, S6 to S9) |
| `kcore/src/iodomain.rs`, `iovec.rs`, `msiid.rs`, `irqown.rs`, `aiatree.rs` | 0 | (pure crates; no lock) |
| `kernel/src/user/trap.rs`, the device calls' routing | 2 | S11, S12 |
| `kernel/src/user/wake.rs`, `bury`'s device arms and the cleanup section they run in | 3 | S13 to S15 |

So **15 `OBJ0` sites** are listed (S1 to S15), and all grep hits in the two device files and the two device arms of `wake.rs` appear among them. Three more
places take `AIA` or `IOMMU` from sections that belong to other inventories (X1 to X3); they are listed so that the fix plan sees every take of those two
locks. The `AIA` lock has **15 lexical takes inside `aia.rs`** (the `with_table` calls) and 4 more through `aia::with_irq` from `iommu.rs`; the `IOMMU` lock
(`STATE`) has **16 lexical takes** in `iommu.rs`. After LA1, `scripts/lock_census.py sites --list` should replace this grep; compare its list with S1 to S15.

**The state, counted:** 14 `OBJ0`-guarded or `OBJ0`-reached fields (F1 to F14), 5 fields of the route table (`AIA`, A1 to A5), 8 of the `IOMMU` state (I1 to I8),
and 10 groups of lock-free atomics and immutable statics already in place (2c), 37 in all (section 2). **The two-step pairs:** 17 (P1 to P17), one of them (P8) already closed and listed so that it is not reopened.

**What the code says about how often each path runs (it decides what is "hot" below).**

- **Only the RTC is a wired source a process may take on `virt`** (`kcore::aiatree`, IOMMU12; `interrupt_create` is called only by the suite). The drivers'
  interrupts (`blkd`, `netdrv`, `rngd`) are **MSI vectors** of their device domain (`devmgr` grants them with `iodomain_grant_vector`). So the per-interrupt
  path that matters in steady state is the vector's notice (S3) and a vector's `interrupt_ack`; the wired path (create, ack, `irq_fired`) is the suite's and
  the RTC's.
- **The drivers do not map per request.** `blkd` maps its rings and data buffer once at start (`blkd:main`'s setup, two `iodomain_map`); `netdrv` maps
  three pools once (`map_into_domain`) and unmaps them at teardown (`unmap_from_domain`); `rngd` maps two pages once. So `iodomain_map` and `iodomain_unmap`
  run **per driver (re)start, a lifecycle event**, not per DMA buffer or per request. They are, however, long calls: each is `1 + ceil(pages / RANGE_STEP)`
  `IOMMU` takes plus one take per poll of the fence (`wait`), bounded by the 100 ms fence bound, not by the page count.
- Every call and fault ends with `cow_sync` -> `iommu::drain`, which does an unconditional `VECTORS_DUE.swap(false, AcqRel)` (a write to one shared word on
  every call tail of every hart: see F-A8 and P17's note). Every `object_wait` does one atomic load (`aia::vectors_unplaced`).

## 1. The sections

"Takes" says what each section takes besides `OBJ0` (section 4 expands it). "Paths" lists the call, trap kind or thread that reaches it.

| # | Site | What it is | Paths | State read / written |
|---|---|---|---|---|
| S1 | `aia.rs:init` | `irq::without` around `install_here` + `aim_and_unmask` for each kernel source | boot, hart 0 only | reads `kernel_sources`; writes `Table.ids`, `Table.at` |
| S2 | `aia.rs:deliver_one` (arm `Act::Kernel`) | `bkl::in_trap_uncharged` around the kernel source's handler (`iommu.rs:fault_interrupt`, `command_interrupt`) | external-interrupt trap, any hart, per IOMMU fault or command-queue interrupt | the IOMMU state (S5), the `IoDomainObj.fault` word |
| S3 | `aia.rs:deliver_one` (arm `Act::Vector`) | `bkl::in_trap_uncharged` around `iommu.rs:vector_notice` | external-interrupt trap, any hart, **per MSI notice** | `Table.ids` and `Table.vecs` (read), `IrqObj.fired/claims`, the object's signal word |
| S4 | `iommu.rs:init` | `irq::without(route_of)`: are the two kernel sources routed | boot | `Table.at`, `Table.ids` (read) |
| S5 | `iommu.rs:fault_interrupt` | `with_objs` -> `iodomain_fault_added`, nested in S2's hold (reentrant) | as S2, once per fault record that has a tagged domain, up to 64 per interrupt | `IoDomainObj.fault`, the object's signal word |
| S6 | `iommu.rs:Kenv::obj` | `with_caller`: registry, the caller's handle table (`HT`), the caller's job | `iodomain_create` (2 sections), `iodomain_map` (1), `iodomain_unmap` (1), `vmo_create_dma_in` (2), | the caller's handle table, `IoDomainObj`, the VMO's object, job charges |
| S7 | `iommu.rs:Kenv::obj_iommu` | `with_caller` + a `LazyIommu` | `iodomain_create` (tag section), `iodomain_destroy` (1), `iodomain_fault_read` (1) | `IoDomainObj`, the store's domain record |
| S8 | `iommu.rs:Kenv::irq` | `with_caller_opt` + `aia::with_irq` (`AIA` held for the whole closure) | `iodomain_grant_vector` (cancel, `grant_here`, `resettle`), `settle_vectors`, `settle_moves`, `move_vector_here`, vector `interrupt_ack`, vector `interrupt_deliver_here`, `first_wait_vector`, the tail drain | `Table.ids`, `Table.vecs`, `IrqObj` of vectors |
| S9 | `iommu.rs:Kenv::irq_iommu` | `with_caller_opt` + `aia::with_irq` + a `LazyIommu` | `iodomain_grant_vector` (begin, `grant_written` per retry, `fenced`, `grant_attach`), `finish_destroy`, `settle_vectors`, `retarget` | as S8, plus the store's domain and vector records |
| S10 | `iommu.rs:vector_notice` | `with_objs` -> `aia::with_irq` -> `Vectors::notice`, nested in S3's hold | as S3 | as S3 |
| S11 | `user/trap.rs:object_call` | `irq::without(dispatch)`: **the one section of every call that is not hot or special**, here for `interrupt_create`, `interrupt_ack` and `interrupt_deliver_here` on a wired source, `resource_dtb`, `vmo_create_physical` | those five calls | see calls below |
| S12 | `user/trap.rs:retain_dtb` | `locked_state` | boot | `UserState.dtb_vmo` (write) |
| S13 | `user/wake.rs:cleanup_dead` | `bkl::ensure(cleanup_dead_held)`: the cleanup's one hold, whose `bury` arm for `IoDomain` calls `iommu::closed` (`IOMMU` under `OBJ0`) | last handle of a device domain (`handle_close` full path, `process_exit`/teardown, `iodomain_destroy`'s caller) | the store's domain (step 1 of 6.3) |
| S14 | `user/wake.rs:bury` (arm `Interrupt` with `vector`) | `any_state` -> `iommu::vector_closed` -> `aia::with_irq` + `IOMMU` | last handle of a vector object | `Table.vecs` (revoke begin), the store's vector slot |
| S15 | `user/wake.rs:bury` (arm `Interrupt`, wired) | `any_state` -> `irq_owners.release_unless_owned` + `aia::release` | last handle of a wired interrupt object | `UserState.irq_owners`, `Table.at`, `Table.ids`, APLIC mask |

Cross-references (sections owned by other inventories that take the two device locks; not counted among the 15):

| # | Site | Takes | Note |
|---|---|---|---|
| X1 | `thread.rs:hart_change` (call `hart_set_online`, LA6) | `irq::without` -> `aia::evacuate_locked` (`AIA`); then `iommu::settle_moves` with no lock | the only writer that moves every route of a hart at once |
| X2 | `user/trap.rs:debug_stat_value` (call `debug_stat`, LA3) | `aia::route_of` (selector 145), `iommu::vector_route` -> `aia::vector_route_of` (148); `thread.rs:debug_stat` selectors 3 to 5, 140 to 144, 146, 149, 162, 163 -> `aia::stat`, 147, 150 to 161 -> `iommu::stat` | readers, test and admin |
| X3 | `user/hot.rs` object wait (call `object_wait`, hot) | one atomic load of `UNPLACED`; `iommu::first_wait` only if a vector is unplaced and the object is an interrupt | no `OBJ0` unless a vector is unplaced; see P16 |

### The calls, in order of their sections

- **`interrupt_create`** (S11 only): `ipc::resource_of`, `payer_of`, `interrupt_create_check` (allowed source, `irq_owners.has`, the owner read, `jobs().admit`),
  then **`aia::take`** (one `AIA` hold: an identity on this hart, opened here, `at[irq]` set; it also ends a route the source still has), then
  `interrupt_object_create_in` (object and handle, `with_quota`), then `irq_owners.set`, then **`aia::enable`** (one `AIA` hold: aim and unmask). On a
  failure after `take`, `aia::release`. Three `AIA` holds at most, all under one `OBJ0` hold. Per lifecycle event.
- **`interrupt_ack`** wired (S11): `interrupt_of`, `ipc::interrupt_ack` (clears `fired` under the object's `OBJ`), then **`aia::reenable`** = `move_here` (one `AIA`
  hold) + `aim_and_unmask` (one `AIA` hold). **Per interrupt of a wired source.** Vector (S8, `interrupt_ack_vector`): one `Kenv::irq` section; the first time
  also `move_vector_here` (`placed`).
- **`interrupt_deliver_here`** wired (S11): `interrupt_of`, `aia::move_here` (one `AIA` hold). Vector (S8): `first_wait` marks it placed, then `move_vector_here`.
- **`resource_dtb`** (S11): `resource_of`, `payer_of`, `dtb_vmo` (copied out by `dispatch_in`), `jobs().admit`, `vmo_view_object` (VMO retain, object and handle).
  Rare (the device manager reads the tree once, and the net driver at start). No device lock.
- **`vmo_create_physical`** (S11, through `ksys_section` -> `vmo.rs`): `resource_of`, `payer_of`, `devwin::in_window` (the boot-built `windows`, read-only),
  `MAX_PHYSICAL_PAGES`, `admit`, `reserve_one`, `create_physical` (VMO store), `vmo_publish` (object and handle). `devmgr` calls it per BAR at claim;
  per lifecycle event. No device lock.
- **`iodomain_create`** (no section of its own; `iommu::call` runs with `bkl::holds()` false): `drain_destructions`; **S6** (resource, job, `admit`, `retain`);
  `IOMMU` (domain-of-device check); memory (`charge_create`, `charge_own`); `IOMMU` + `FRAME` (`create`); fence polls (`IOMMU`, one take per poll);
  **S6** (`iodomain_object_create_in`); **S7** (`set_tag`, `has_faults`, `iodomain_fault_added`). Lifecycle.
- **`iodomain_map`**: **S6** (`map_resolve`: `iodomain_of`, `dma_vmo`, window, `destroyed`, `charge_map`, `hold_for_io`); `mark` (memory, `MARK_STEP` frames per
  hold); `IOMMU` (`map_begin`); per step memory (`next_frames`) then `IOMMU` + `FRAME` (`map_step`); fence polls; memory (`charge.settle`). Lifecycle
  (driver start); see section 0 for what it costs in takes.
- **`iodomain_unmap`**: **S6** (`iodomain_of`); `IOMMU` (`unmap_begin`); per step `IOMMU` (`unmap_step`); fence polls; `IOMMU` (`complete`); memory (`release`).
  Lifecycle (driver teardown).
- **`iodomain_destroy`**: **S7** (`iodomain_of`, `iodomain_mark_destroyed`, `IOMMU` `destroy`: step 1 of 6.3 in the same hold as the object's mark); then with no
  `OBJ0`: `finish_destroy` (fence polls; **S9** `destroy_done` + `domain_gone`; `IOMMU` `destroy_complete`; memory; `IOMMU` `destroy_released`),
  `settle_destructions` (polls `unfinished`), `settle_vectors`. Lifecycle.
- **`iodomain_fault_read`**: **S7** once (`iodomain_of`, `IOMMU` `fault_read`, `let_go`, `iodomain_set_fault`). Per fault read (a driver's or `netsup`'s event).
- **`iodomain_grant_vector`**: **S9** (`iodomain_of`, `IOMMU` `vector_state`, `let_go`, `JOBS` `admit`/`charge_vector`, `grant_begin`), then `grant_in`:
  **S8/S9** per retry of `grant_written` (a `JOBS` prepay, `IOMMU`+`FRAME` `grant_write`, `JOBS` settle), fence polls, **S9** `fenced`, `resettle`,
  **S9** `grant_attach` (the object is created **inside** the `AIA` hold), `settle_vectors`. Lifecycle (driver start).
- **`vmo_create_dma_in`**: **S6** (`dma_resolve`), `dma_build` (`FRAME` only, with `relax` between steps), **S6** (`dma_publish`, `dma_handle`). Lifecycle.

## 2. The state

Frequency classes: **call**, **event** (an interrupt, a fault, a notice), **page** (per page of a mapping), **life** (a lifecycle event: create, destroy,
driver start), **admin**, **bg** (background), **boot**. "Mostly read" is as the code reads today.

### 2a. `OBJ0`-guarded or `OBJ0`-reached fields

| # | Field (type) | Owner | Readers (`file:function`, path, frequency) | Writers | Mostly read? |
|---|---|---|---|---|---|
| F1 | `UserState.irq_owners` (`Arc<IrqOwners>`: one `AtomicU32` per source, owner slot index + 1) | the source (an interrupt object) | `wake.rs:irq_fired` via `ipc::interrupt_fire_owner` (interrupt, per event, **no lock**); `trap.rs:interrupt_create_check` (create, life); `wake.rs:bury` (destroy, life) | `trap.rs:interrupt_create_call` (`set`, life, under `OBJ0`); `wake.rs:bury` (`release_unless_owned`, a CAS, life, under `OBJ0`) | yes, by the interrupt path |
| F2 | `UserState.dtb_vmo` (`Option<(u64,u64)>`) | none (the machine) | `trap.rs:dispatch_in` copies it out for `resource_dtb_call` (call, rare) | `trap.rs:retain_dtb` (boot, once) | immutable after boot |
| F3 | `IrqObj.irq` (u32) | the interrupt object | `ipc::interrupt_of`, `interrupt_owns` (create check, `bury`), `interrupt_fire_in` (event, under the object's `OBJ`) | `interrupt_object_create_in` (life) | yes |
| F4 | `IrqObj.fired` (bool) | the interrupt object | `interrupt_fired` (`Vectors::notice`, event), the signal word | `interrupt_fire_in` (event), `interrupt_ack` / `interrupt_vector_clear` (call), `interrupt_vector_fire` (event) | no: written per event |
| F5 | `IrqObj.claims` (u64) | the interrupt object | `interrupt_claims` (`Vectors::ack`, call), `interrupt_ack` (call) | `interrupt_fire_in`, `interrupt_vector_fire` (event) | no |
| F6 | `IrqObj.vector` (`Option<VectorRef{n,gen}>`) | the interrupt object | `interrupt_kind_of` (ack, deliver_here, `first_wait_vector`: call), `interrupt_vector`, `interrupt_fire_in` (event) | `vector_object_create_in` (life) | yes |
| F7 | the interrupt object's signal word (`INTERRUPT`) and its observers/bindings | the object | waits (`object_wait`, hot), ports | `interrupt_fire_in`, `interrupt_vector_fire`, `interrupt_ack` (the settle, under the object's `OBJ`, wakes after) | no |
| F8 | `IoDomainObj.domain` (u64), `.job` (`JobId`) | the device-domain object | `iodomain_of` (every domain call) | `iodomain_object_create_in` (life) | yes |
| F9 | `IoDomainObj.destroyed` (bool) | the device-domain object | `iodomain_of` -> `map_resolve`, `iodomain_unmap`, `iodomain_grant_vector`, `bury` indirectly | `iodomain_mark_destroyed` (life, S7) | yes |
| F10 | `IoDomainObj.fault` (bool) and the object's `DEVICE_FAULT` signal | the device-domain object | `iodomain_fault_read`'s reply; waits | `iodomain_fault_added` (event, S5, under `OBJ0`); `iodomain_set_fault` (call, S7); the tag section of `iodomain_create` (S7) | no |
| F11 | `UserState.procs[pid].handles` (`HT`) and `.job` | the process | `with_caller`, `with_caller_opt` (`own_pid()` then `procs.get_mut`): **every** device-domain call and vector ack (call) | handles inserted by the creating calls (life) | yes (the lookup) |
| F12 | the registry's object slots for `Interrupt` and `IoDomain` objects (`Kobjs`, each in its own `OBJ` cell) | the registry (LA3's) | all of the above | creation, destruction | LA3's |
| F13 | the jobs' ledger charges these calls make (`charge_create`, `charge_map`, `charge_vector`, `charge_own(Own::Io, ..)`, the `Quota`) | the job | the same sections (`JOBS`, deleted by OD313's end state) | the same | LA5/LA3's; named for completeness |
| F14 | `Kobjs.owed/dead` lists the cleanup drains (`has_dead`, `drain_dead`, `recycle`) that run `bury` | the registry | `cleanup_dead_held` (S13) | object destruction | LA3's |

### 2b. The route table, under `AIA` (`aia.rs:TABLE_LOCK`, class `AIA`, one instance, "never two")

`Table { ids: MsiIds, at: Vec<Option<Place>>, vecs: Vectors }` (`static mut TABLE`, reached only through `with_table`).

| # | Field | Owner | Readers | Writers | Frequency |
|---|---|---|---|---|---|
| A1 | `Table.ids` slots: `Vec<Slot>` per interrupt file, each `Free / Opening / Live / Moved / Retiring` with its `Route` (`Ipi / Kernel(s) / Wired(s) / Vector(n)`) | the interrupt file (a hart) and its route | `aia.rs:act` via `deliver_one` (**event**, every device interrupt); `Vectors::notice` (**event**); `Vectors::ack` (call); `aim_and_unmask`, `move_here` (call); the `deliver` work loop, one take **per identity 2..num_ids** (route change); `usable_file`/`leaving` (reads hart-state atomics inside the hold) | `install_here` (`aia::take`, wired ack via `move_locked`: life/call), `end_route` (`release`: life), `evacuate` (`evacuate_locked`: admin), `Vectors::grant_*`, `move_here`, `revoke_*`, `retired` (vector life), the `deliver` work loop's `opened` and `retired` (route change) | read per event, written per life/admin event |
| A2 | `Table.ids` per-file counters (`routes` per hart, `next` cursors) | the interrupt file | `alloc_any`, `free_on`, `free_total` (`debug_stat` 141) | with the slots | as A1 |
| A3 | `Table.at: Vec<Option<Place>>` per source (the identity the APLIC aims it at) | the source | `act` (the misroute flag, event); `aim_and_unmask` (call); `route_of` (boot, `debug_stat` 145); `move_here` | `install_here`, `end_route`, `move_locked`, `evacuate` (`Replaced`), the work loop (`opened`) | read per event, written per life |
| A4 | `Vectors.routes: Vec<VecRoute{gen, state, obj, domain, index, file, job, named, target, busy, placed}>` | the vector (its `obj`, its `domain`+`index`) | `notice` (**event**: state, obj, file), `ack` (call: state, obj, file, `placed`), `first_wait`, `grant_*`, `fenced`, `retarget_*`, `next_revoking`, `next_to_settle`, `vector_of`, `named` (`debug_stat` 148) | the grant, move, revoke and destruction steps, `placed` (call), `attach` (life) | read per event; written per life, plus `placed` once |
| A5 | `Vectors.cursor, strays, used, leaked, unplaced, spent, resettle` | the table | `counts`, `unplaced` (published to `UNPLACED` at the end of every section that changed it), `take_resettle`, `take_spent` | grant, revoke, move, `ack` (`strays`) | counters |

### 2c. Already without `AIA` (atomics and immutable statics; listed so that the plan does not move them again)

`FILE_OF_HART` (per-hart `AtomicUsize`), `HART_OF_FILE` and `WORK` (per-file atomics; `WORK` is set under the lock, read by `has_work` with no lock, swapped by
`deliver`), `UNPLACED` (published inside the lock, read by `vectors_unplaced` with none), `VECTORS_DUE` (`AtomicBool`: set by work-loop and `vector_closed`,
**swapped on every call tail** by `iommu::drain`), `INFO` and `KERNEL_SOURCES` (written once at boot), `PRESENT`, the delivery counters (`TAKEN`,
`TAKEN_OFF_BOOT`, `MISROUTED`, `NO_ROUTE`, `TOP_ID`, `MOVES`, `NOTICES`, `NOTICES_FIRED`), and `PerHart.claimed` (this hart's claimed-identity set, lock-free).

### 2d. The `IOMMU` state, under `iommu.rs:STATE` (class `IOMMU`, one instance)

`State { store: IoDomains, fq: FaultQueue, rate: RateLimit, lines: [Option<FaultRecord>; LINES_PER_SECOND] }`, plus the register page (`Mmio`), which is
touched only under the lock (and by `selftest`).

| # | Field | Owner | Readers / writers (`file:function`, frequency) |
|---|---|---|---|
| I1 | `IoDomains.slots` / `free` / `gscids`: the domain records (`Domain{device, job, state, gscid, iopt, msi, iova, live/pending/leaked mapping lists, tag, tables, io_pages, ring, ring_head/len, dropped, destroy_ticket, vectors, files}`) | the domain (an `IoDomain` object by `domain` id) | every `Kenv::iommu`/`obj_iommu`/`irq_iommu` closure in `ksys/src/iodomain.rs`; `fault_one` (**event**); `closed`, `vector_closed`, `drain` (life) |
| I2 | `IoDomains.ddt` (device directory), `cmdq` (command queue, tail and tickets), `quarantine`, `dir_dead`, `leaked*`, `abandons`, `releasing`, `revoking`, `prio_state`, `stats`, `window_*` | the IOMMU hardware | the same; every command and fence (`fence`, `Waiter::look`, `s.poll`: one take **per poll**) |
| I3 | `State.fq: FaultQueue` (head), `rate: RateLimit`, `lines` | the IOMMU's fault queue | `fault_one` (per record, up to 64 per interrupt), `fault_interrupt`'s print loop (per line), `command_interrupt` |
| I4 | the register page (`ipsr`, `cqcsr`, `ddtp`, queue pointers) | hardware | under the lock, as above |
| I5 | the store's per-domain **vector slots** (`VSlot`, `VState`) and file frames | the domain + index | `vector_state`, `vector_grant`, `vector_ticket`, `revoke_*` (life); `Vectors` (A4) is their other half, in `AIA` |
| I6 | `Domain.ring`, `ring_head`, `ring_len`, `dropped`, `tag` (the fault ring and the object's name) | the domain | `fault_one` -> `store.fault` (event); `fault_read` (call); `set_tag`, `has_faults` (life) |
| I7 | `Domain.state` (`Attached`, detaching, ...) | the domain | `map_begin`, `vector_grant`, `unmap_begin` (call); `destroy` (life) |
| I8 | `ON`, `UNFINISHED` (atomics), `FAULTS`, `DROPPED`, `OVERFLOWS`, `LAST_*`, `FENCE_TIMEOUTS` | none | `UNFINISHED` is written only under the lock, read by `drain` with none (every call tail) |

Two copies of one fact exist across the lock boundary and are the root of P11 and P12: "the domain is destroyed" is `IoDomainObj.destroyed` (F9, `OBJ`) and
`Domain.state` (I7, `IOMMU`); "a fault waits" is `IoDomainObj.fault` (F10, `OBJ`) and `ring_len` (I6, `IOMMU`); "the vector is live" is
`VecRoute.state` (A4, `AIA`) and `VState` (I5, `IOMMU`) and the object's `IrqObj.vector` (F6, `OBJ`).

## 3. The two-step pairs

Each pair names its two sections, the state, what goes wrong without `OBJ0` held across both, and the candidate fixes (a) both steps in one hold of the owner's
lock, (b) a generation or state word checked again at the second step, (c) the second step tolerates the change. "Without `OBJ0`" means: if the sections
no longer exclude one another through `OBJ0`.

**P1. `interrupt_create`: owner check, `take`, object, `irq_owners.set`, `enable`; against `bury`'s `release`.** Sections: S11's one hold, with
`interrupt_create_check` (`irq_owners.owner` + `interrupt_owns`), `aia::take` (`AIA` hold 1), object creation, `irq_owners.set`, `aia::enable` (`AIA` hold 2);
and S15 (`bury` of an older object of the same source). State: F1, A3, A1, the source's APLIC mask. Without `OBJ0`: (i) two creates of one source both pass
the owner check (the second `take` ends the first's route, `install_here` ends a route the source still has, and two objects name one source). (ii) The
older object's `bury` runs between `take` and `set`: `release_unless_owned` finds no live newer owner (the word is not set yet), clears the word, and
`aia::release` masks and **ends the route `take` just installed**; `enable` then finds no live route and returns, the new object is never signalled. The
`irq_owners` word protects only after `set`; `OBJ0` covers the window before it. Candidates: (a) one `AIA` hold from the check to the install, which still
leaves the object creation outside it; (b) make the word a claim: `compare_exchange(0 or the dead owner, CLAIM)` before `take`, so the second creator is refused
and `release_unless_owned` sees a claim and leaves the route (no new lock: F1 is already atomic); `enable` then names the route generation it expects. (c) does
not hold for (ii).

**P2. `interrupt_ack` (wired): `ipc::interrupt_ack` then `aia::reenable`.** Sections: the object's `OBJ` (clears `fired`, returns `irq`), then `move_here` (`AIA`
hold), then `aim_and_unmask` (`AIA` hold), all in S11's hold. State: F4, A3, A1, the APLIC mask. Without `OBJ0`: the handle may be closed and the object
destroyed (`bury` -> `release`) and a new object created for the source between the steps. (c) holds: `aim_and_unmask` re-reads `at[irq]` in its own hold
and returns when the route is not Live, so an ack after a destroy is a no-op; an ack after a re-create unmasks the new owner's source early, which can
cost a spurious `INTERRUPT` (an extra claim) and no more, since `deliver_one` masks it again before any fire. `move_here` re-reads the same way.

**P3. `interrupt_deliver_here` (wired): `interrupt_of` then `move_here`.** As P2: the object may go between the resolve and the move; the move places a route that
belongs to whoever owns the source now. (c): only the hart a source is delivered to changes.

**P4. The interrupt path: `act` then `disable` + `irq_fired`.** Sections: `aia.rs:deliver_one` (`AIA` hold 1: classify the identity, read `at[s]` for the
misroute flag), then with no lock `disable(s)` (MMIO), counters, `irq_fired(s)` (a lock-free read of F1, then the object's `OBJ`). Without `OBJ0` nothing changed
here (it already runs with none). What goes wrong if the route changes between: the identity cannot be freed meanwhile (only this hart retires its own
identities, and it is in the handler), so `s` is the identity's source; but the source may have been released and re-created, so `disable(s)` masks a new
route that an `aim_and_unmask` just unmasked and `irq_fired` fires the new owner for a message meant for the old. (c): the message is a level or an edge on the
source; the new owner gets a spurious `INTERRUPT` and its ack unmasks; the misroute counter (`debug_stat` 5) is only advisory. Listed because a lock-free
route table (section 5) must keep this tolerance.

**P5. A vector's notice: `act` (first), then `vector_notice`'s own lookup, then `interrupt_fired`, `file_notice`, `fire`.** Sections: `deliver_one`'s `AIA` hold 1
(classify as vector), then S3/S10: `OBJ0`, `AIA` hold 2 (`ids.slot(p)` and `by_n` again, `state == Live`), the object's `OBJ` (`interrupt_fired`), the file's
atomics (`file_notice`: `disable`, `take_pending`, maybe `enable`, `take_pending`), the object's `OBJ` (`fire`). Hold 2 re-reads what hold 1 saw, so hold 1 to 2 is
(b) already. The inner check-then-act (`fired` read, the file bits, then `fire`) is **open**: S10 holds `OBJ0` and `AIA` across all three, so a vector's `ack`
(which clears `fired`, takes strays, re-arms the file and may fire) cannot interleave; without them it can, on another hart. The question: does the file's
atomic protocol (`file_notice` / `file_arm`, `kcore::iovec`) alone give "at most one fire per pending bit and never a lost bit" against a concurrent `ack`, or
does `fired` need to be the same take as the file transition? The code argues it in comments (8.5) but I did not find a model test of the interleaving
without the big lock. Candidate (a): the object's `OBJ` held across the three steps (order allows `AIA` then `OBJ`; the file's atomics take no lock);
(b) a per-vector sequence word.

**P6. The `deliver` work loop, Opening arm: read the slot, `open_here`, then `opened`.** Sections: `with_table(slot)` (`AIA`), the CSR write with none, `with_table(opened)`
(`AIA`). Another hart's `evacuate_locked` can cancel the Opening identity (it becomes Retiring and `ask`s this hart again) between the two. (c), confirmed in
`kcore::msiid`: `opened` returns `None` unless the slot is still `Opening`, so the identity is left with its enable bit set and Retiring, and the retire arm of
the next work pass (`WORK` was set by `ask`) closes it. The loop takes the lock once per identity `2..=num_ids` (up to 2046 takes) on every pass; see section 5.

**P7. The `deliver` work loop, Retiring arm: read the slot, `close_here`, `deliver_one`, `retired`.** Four holds. Only this hart takes a Retiring identity to Free
(`retired`), so the slot cannot change under it other than Live -> Retiring from elsewhere, which is already past it. (c).

**P8. `aim_and_unmask`: already one hold.** The look, the aim and the unmask are one `AIA` section, on purpose (OSP7 review finding 4): a move, an `opened` or a
`release` on another hart between a split look and unmask would aim at a retired identity or unmask a source whose route ended. Listed as **closed**; a
lock-free route table must give this section the same property some other way (section 5, H2).

**P9. `hart_change` (X1): `offline_refused`, `evacuate_locked`, `begin_offline` under one `OBJ0` hold, against placements.** Sections: X1's hold (scheduler checks, then
`AIA` hold for `evacuate`), against `install_here` (S11 and vector grants), which checks `leaving(hart)` inside its own `AIA` hold. The comment in `hart_change`
says "under the object lock, so nothing places a route or pins a thread in between". For routes the `AIA` lock plus the `hart_state` compare-exchange that comes
before the hold already order a placement against the evacuation: a placement after the compare-exchange sees `leaving`; one before it is moved. The thread-pinning
half is the scheduler's (LA6). **Open (LA6):** that `begin_offline` and `offline_refused` need no more than the scheduler's own locks once routes are by `AIA`.

**P10. `iodomain_create`: `domain_of(device)`, then `store.create`.** Two `IOMMU` holds with the charge between. (c): `create` checks `by_device` again and returns
`BadState`, and the caller's charge is undone (`uncharge_create`).

**P11. The fault signal against the fault ring (the one pair that is not tolerable).** Sections: S2/S5 (`fault_one` under `IOMMU`: the record goes to the domain's
ring and the tag is returned; then `iodomain_fault_added` under `OBJ`: `fault = true`, `DEVICE_FAULT` asserted); S7 (`iodomain_fault_read`: `fault_read` under
`IOMMU` takes the oldest record and says `more`; `let_go`; `iodomain_set_fault(more)` under `OBJ`); and the tag section of `iodomain_create` (S7: `set_tag`,
`has_faults`, `let_go`, `iodomain_fault_added`). Fields: `Domain.ring/ring_len/tag` (I6) and `IoDomainObj.fault` plus the signal (F10): a count and the flag
whose invariant ("the flag is up iff the ring is not empty") depends on it. Without `OBJ0`: the reader's `fault_read` empties the ring (`more = false`); the
fault interrupt on another hart stores a record and raises `DEVICE_FAULT`; the reader's `set_fault(false)` then clears it. **A record waits with no signal**: a
driver blocked in `object_wait(DEVICE_FAULT)` is never woken. Today the interrupt handler and every call that reaches the second step run under `OBJ0` (the
comments in `iodomain_create` and `iodomain_fault_read` say so). Candidates: (a) one hold of one lock over ring and flag: the object's `OBJ` held across the
`IOMMU` step (the order `OBJ` then `IOMMU` is the declared one) for the readers; the interrupt side cannot take `OBJ` first because it learns the tag from
the ring (an inversion), unless the ring moves into the object or the tag lookup is separate from the store; (b) a sequence number on the ring (`ring_head +
ring_len` already move monotonically): the reader's `set_fault` re-reads the ring after clearing and re-asserts if a record arrived, and the interrupt side
always asserts (`assert = true` already: "whether or not it was up"); (c) not safe.

**P12. A domain call's object check against the store's step.** Sections: S6 (`iodomain_of` + `destroyed` + `charge_map` + `hold_for_io`) then `IOMMU` (`map_begin`,
`unmap_begin`, `vector_state`), the two copies F9 and I7 above. Without `OBJ0`: a destroy between them. (c), the code already does this: `map_begin` refuses a
domain that is not `Attached` (`BadState`), `undo_hold` unmarks and refunds, and `map_end` handles `Dropped` and `Leaked`; the only difference is the
error order of OD171 (a destroyed domain's `iodomain_unmap` is `BAD_STATE` before `INVALID_ARGS`), which depends on the object flag being read first.

**P13. `vmo_create_dma_in`: `dma_resolve`, `dma_build`, `dma_publish`.** Two S6 sections with the frames built between with `FRAME` only. The caller's process may
die between (`with_caller` returns `None`): (c), `r.unwrap_or` aborts the build; a failed `dma_handle` releases the VMO.

**P14. `iodomain_grant_vector`: `vector_state(dom, k) == Free`, then `grant_begin`; and `state(v) == Live`, then object, then `attach`.** Two sub-pairs. (i) The
Free check (`IOMMU`) and `grant_begin` (`AIA`) are different holds, so two grants of one index both pass; (c) holds: `grant_write` -> `vector_grant` ->
`grant_entry` refuses a non-Free slot (`BadState`), and the loser's `cancel` gives its identity and charge back (confirmed in `kcore::iodomain`). (ii) In
`grant_attach` the state check, the object creation (`vector_object_create_in`, with a `Quota` charge) and `attach` are one `AIA` hold under `OBJ0`, "so a
destruction cannot come between" (the code's words). Without `OBJ0` and without holding `AIA` across object creation, a revoke or the domain's destruction
between the check and `attach` leaves an object attached to a dead route. Candidates: (a) keep one hold (it puts the object creation, a `JOBS` charge and the
slot allocator under the single `AIA`: see section 4); (b) `attach` re-checks `VectorRef.gen` and `state == Live` after the object exists and, on a mismatch,
destroys the object it just made (the `gen` already exists for this).

**P15. `settle_vectors`, `settle_moves`, `retarget`: `next_revoking(from)` or `next_to_settle`, then `vector_of`, `wait_vector`, `revoke_end` / `retarget`.** Each a separate
`Kenv::irq` or `irq_iommu` hold with fences between. Another thread running its own drain may finish the same revoke in between: (c), the results are
`let _ =`. Listed because the loops' cursors (`from`, the 4096 bound) assume nothing else changes the list shape between holds.

**P16. `ack` marks a vector `placed` before the move; `first_wait`'s quick look.** `Vectors::ack` sets `placed` (A4) in one section; `move_vector_here` runs in later sections
and its failure is ignored (`let _ =`). So a move that fails (`NoMemory`, `Busy` past the bound) leaves the vector `placed` and never retried by a later wait or ack.
Not an `OBJ0` reliance, so no candidate. **Open:** is "placed once, a failed placement is not retried" the intent (IOMMU-SPEC 8.5)? `X3`'s quick look is one atomic
load of `UNPLACED`, correct in either case (P16 is why the quick look may miss a vector granted by a racing grant, as `UNPLACED`'s comment says).

**P17. `drain` and `closed`: `UNFINISHED` and `VECTORS_DUE`.** `closed` and `vector_closed` (S13, S14: step 1 under `IOMMU`) write the flags; `drain` (every call tail, no
lock) reads them. This is the existing lock-free hand-off: sound because the thread that closed a handle calls `drain` itself after the section, so it sees its own
write; another thread's `drain` that swaps `VECTORS_DUE` first takes the work and waits for it (`settle_destructions`). (c). Noted for its **cost**, not its
correctness: `VECTORS_DUE.swap(false, AcqRel)` is a read-modify-write on one shared word on **every call tail of every hart**, even when nothing is due; a
`load` first would write the line only when set.

## 4. Other locks under `OBJ0`

`OBJ0` is class 1. The order (`klock::Class`) is `OBJ0 < COLLECTOR < HT < AIA < OBJ < PORTQ < TIMERQ < AS < PROCS < FUTEX < VMO < VMOSTORE < JOBS < PI < TT < RQ <
KSTACK < IOMMU < SLOTGROW < FRAME < HEAP < PALLOC < ENTROPY < UART < SLOTLIST`. What each section takes inside it (nothing here is taken outside `OBJ0` unless said):

| Site | Inside `OBJ0` |
|---|---|
| S1, S4 | `AIA` (one hold per call of `install_here` / `aim_and_unmask` / `route_of`); boot only |
| S2 | `IOMMU` (one hold per fault record in `fault_one`; one in `command_interrupt`; one per printed line, taken and released per line), `OBJ` (`iodomain_fault_added`), **`UART`** (`writeln!` of the fault lines, after `IOMMU` is released but still inside the `OBJ0` hold) |
| S3, S10 | `AIA` (hold 2), then the object's `OBJ` (`interrupt_fired`, `fire`), `PORTQ` (the object's bindings' ports), the atomics of the vector's file. Before it, outside: `AIA` hold 1 (`act`) |
| S5 | `OBJ` |
| S6 | `HT` (the caller's, through `with_table_mut`), `OBJ` (each object looked up or made), memory locks through `Session::call` (`VMO` family, `VMOSTORE`, `JOBS`, `FRAME`, per `map_resolve`, `dma_resolve`, `dma_publish`), `AS` is not taken |
| S7 | `HT`, `OBJ`, then `IOMMU` -> `FRAME` through `LazyIommu` (taken at first reach, let go by `let_go` before an object step) |
| S8 | `HT`, **`AIA` for the whole closure**, `OBJ` (objects the closure touches: `interrupt_kind_of`, `first_wait`, `interrupt_vector_clear`, `fire`), `JOBS` (`lazy_jobs`, per charge or credit) |
| S9 | S8's plus `IOMMU` -> `FRAME` (`LazyIommu`), and in `grant_attach` object **creation** inside `AIA` (slot allocation: `SLOTLIST` / `SLOTGROW`, a `JOBS` charge, `HT` insert) |
| S11 (these five calls) | `HT` (`TableLocks::of_call_or_mine`: the caller's table), `OBJ` (resolve, create), `JOBS` (`admit`, `with_quota`), `AIA` (`take`, `enable`, `release`, `move_here`, `reenable`: up to three holds per call), for `vmo_create_physical` also `AS` (`Spaces::of_cell`, taken at each reach of memory) and `VMO`/`VMOSTORE`/`JOBS`/`FRAME` (`create_physical`, `reserve_one`, `vmo_publish`) |
| S12 | none |
| S13 | for the `IoDomain` arm: `IOMMU` (one hold in `iodomain_closed`, constant work), `JOBS` (`jobs().release`); the whole cleanup holds `OBJ0` across every arm's other locks (LA3's list) |
| S14 | `AIA` -> `IOMMU` (`vector_closed`: `with_irq` then `STATE.lock()`; the order allows it) |
| S15 | `OBJ` (the `owns` closure), the APLIC (`disable`, MMIO, no lock), `AIA` (one hold in `release`) |
| X1 | `AIA` (one hold, `evacuate`), `RQ` (the scheduler's) |

Two things the fix plan should see: **`AIA` is held across object creation, quota charges and slot allocation** in `grant_attach` (S9), and across the whole closure
of every `Kenv::irq` section (S8), so its hold time is the closure's, not the table's; and **the fault interrupt prints to the console inside `OBJ0`** (S2).

## 5. Candidate homes

(e): no lock with one instance, or a fixed handful, on a path a program's steady-state work reaches (system calls, faults, wakes, switches, timer and device
interrupts); the exceptions are per-hart cache refills, background threads, **a lock per hardware unit**, and administrative calls. The census rule of
`docs/prompts/lock-audit.md` (rule 3): a one-instance lock on a per-call, per-event or per-fault path goes back, "even when a spec exception seems to allow it". Read
that way, the **device interrupt path** (every MSI notice, every wired interrupt) must take no one-instance lock, `AIA` included, though `AIA` is a lock per hardware unit.
**Open (owner):** whether the unit exception is meant to stand for `AIA` on the interrupt path. The candidates below are written so that it need not.

### 5a. The route table (`AIA`)

**H1. The identity-to-route lookup (A1, A2, A3: read per interrupt).** The reader is always the hart that owns the file (an identity belongs to one hart; a vector's
Moved identity is the one exception, where two harts may notice one vector for a short time).
- *H1a. A per-file array of atomic words, one per identity*, each packing the state (`Free / Opening / Live / Moved / Retiring`), the route kind, and the source or the
  vector number and generation (an `AtomicU64`: state 3 bits, kind 2, value 32, gen 16 fits). `deliver_one` and `Vectors::notice` read one word with one
  `Acquire` load and **no lock**. Writers (`install_here`, `end_route`, `move_locked`, `evacuate`, the work loop, the grant, revoke and move steps) keep
  `TABLE_LOCK` as **the writers' lock only**: taken per `interrupt_create`, `interrupt_ack` that moves a route, `hart_set_online`, vector grant, revoke, move and destroy
  (life and admin, none per interrupt). The table's `free` and `routes` counters stay under it. The ticket names Linux's IMSIC, x86 and FreeBSD as kernels that read routes with no lock (from the ticket, not checked here against their sources). Closes P4's tolerance by definition; makes P6 and P7 single-owner-hart
  transitions (the owner hart moves `Opening -> Live` and `Retiring -> Free` by compare-exchange; the writer lock sets the others).
- *H1b. An epoch-read snapshot.* The repo's `klock::kdomain::pin` (epoch read section) already guards the slot table; the table could be published as an immutable
  array swapped by the writer. Heavier than H1a (an allocation or a copy per route change); keeps the data in `Table` unchanged. The per-hart copy variant: each
  hart's own row copied on its own change (the writer asks the hart, as `ask` does for open and retire).

**H2. `at[s]` and the aim-and-unmask section (A3, P8).** `aim_and_unmask` runs on every wired ack. The look, the aim and the unmask must still not interleave with `release`
or a move.
- *H2a. A per-source atomic word* (the route's `Place` and a state: Live, Ending), compare-exchanged: `release` sets Ending **before** it masks; `aim_and_unmask` reads the
  word, aims, unmasks, and re-reads it; on a change it masks again. A per-source lock is the alternative (one instance per source, a lock per hardware line). **Open:**
  whether re-read-and-mask is enough given MMIO ordering (the code uses `fence iorw, iorw` and a read-back in `aim`); only a design review of the ordering can say.
- *H2b. The per-source word is F1's word* (`irq_owners`), extended with the route state, so the interrupt path reads one word for owner and route. No new structure.

**H3. The vector routes (A4, A5).** Read per notice (`state`, `obj`, `file`), per ack, per first wait; written per grant, move, revoke, destroy.
- *H3a. A per-vector record behind the vector object's own `OBJ`* (the route is the object's: `IrqObj.vector` already names it). `notice` and `ack` then take only the
  object's `OBJ` (one instance per object, allowed) and the file's atomics. The table-wide parts (identity choice, `cursor`, `used`, `spent`) stay under the writers'
  lock. P5 closes by (a): the object's `OBJ` across `interrupt_fired`, `file_notice` and `fire`. P14 (ii) closes by taking the object's `OBJ` across `state`, creation and
  `attach`.
- *H3b. An atomic state word per route* (`state`, `gen`, `busy`, `placed`), the rest under the writers' lock. `placed` and `unplaced` (A5) become atomics and the
  `UNPLACED` publication goes away.

**H4. Writers' lock.** `AIA` as the writers' lock keeps its place in the order (after `HT`, before `OBJ`). Its takes are then: wired `interrupt_create` (2), wired `interrupt_ack`
**only when the source moves** (not on every ack: today `move_here` takes the lock on every ack, and returns early when the route is already on this hart), destroy, grant,
move, revoke, evacuation, the work loop. To shorten the hold in S8 and S9 the closures that do object work (grant, attach, ack) should hold the lock only around the table
steps; this is what P14 (ii) (b) buys.

**H5. The work loop (`WORK` flag per file, one take per identity).** Replace the scan `2..=num_ids` with a per-file list or bitmap of identities the writer marked (the writer
sets the bit in the same section that sets `Opening` or `Retiring`; the owner hart clears them). A per-hart list is the shape; it removes the up-to-2046 takes per pass
and closes P6 and P7 by single ownership. (`WORK` already is the doorbell.)

**H6. `VECTORS_DUE`, `UNPLACED`.** Keep as atomics. `drain`'s unconditional swap becomes a load-then-swap (P17's note).

### 5b. The `OBJ0`-reached object fields (F1 to F11)

| Field | Candidate home | Taken by, how often | Pairs closed or left |
|---|---|---|---|
| F1 `irq_owners` | stays an atomic word per source; extended into a claim (H2b) | create (life), `bury` (life), the interrupt path reads (event, no lock) | closes P1 (b); P4 keeps its tolerance |
| F2 `dtb_vmo` | a `static` set once at boot (`AtomicU64` pair or a once-cell), outside `UserState` | `resource_dtb` (rare), a read with no lock | none |
| F3 to F7 (`IrqObj`, signal) | the interrupt object's own `OBJ` (already the home of `interrupt_fire_in`; `interrupt_ack` and `interrupt_vector_clear` already use `obj_settled`) | per event, per ack: one instance per object | P2, P3 by (c); P5 by (a) |
| F8, F9 (`IoDomainObj.domain/job/destroyed`) | the object's `OBJ`; `destroyed` is also derivable from I7 | per domain call (life) | P12 by (c) |
| F10 (`fault`, `DEVICE_FAULT`) | the object's `OBJ` **plus** a ring sequence number in I6 (P11 (b)); or the ring moves into the object (P11 (a)) | per fault (event), per `fault_read` (call) | P11 |
| F11 (the caller's `HT`, `job`) | the process's `HT` (it is the `HT` class already; `with_caller` takes it after `OBJ0`) | per device-domain call (life) | none; the reason these calls took `OBJ0` at all is to reach `objs` and `procs`, which `ksys` could reach through the epoch-read view the hot paths use (`own_pid`, `proc_head`, `obj_shared`) |

### 5c. The `IOMMU` state

The fix plan must say, first, how it counts a device fault and a `iodomain_map` against (e). Facts: `map`/`unmap` take `IOMMU` per step and per fence poll but are called per driver
start and stop (life, so within exception 4's spirit if "administrative" includes a driver's lifecycle; **open**). The fault interrupt takes it per record, up to 64 per
interrupt (event; a fault is the error path of a correct program, but the interrupt is a device interrupt).

**H7. Per-domain lock for the domain's records (I1, I5, I6, I7).** One lock per `Domain` (an instance per domain, so none on a shared path): its mappings, `iova`, ring, tag,
vector slots, `state`. `map_begin`/`map_step`/`unmap_*`/`fault_read`/`grant`/`revoke` take it. The directory, the command queue and the register page stay under a
`IOMMU` lock **of the hardware unit** and are taken only to enqueue a command (`submit`) or to write a context. Closes P11 (a) if the object flag lives in the domain's
record or the domain's lock is taken across both; P12 (b) with a state word checked in the second step (it is already, as `Attached`).

**H8. The fence poll without the lock.** `wait` takes `IOMMU` once per poll. Completion can be read from the command-queue head register and a tail/ticket pair kept in
atomics (`Ticket` is a counter): the poll reads them with no lock; `IOMMU` is taken only to queue. This removes the per-poll takes (the dominant count of a map) and is
**independent** of H7.

**H9. The fault queue (I3).** One instance, one device. Options: (i) keep the lock as the fault unit's own (the fault interrupt is its only taker and the print loop its
second), moving the print loop (`lines`) to a per-hart buffer so no hart's fault print waits for another's; (ii) a single-consumer ring: only the hart the fault-queue source
is routed to ever drains it (the route is the kernel's, `Route::Kernel`, placed on one hart), so `fq` needs no lock against other consumers, only against `iodomain_fault_read`'s reads of
the domain's ring (H7's lock). **Open:** whether the fault source may move between harts (`evacuate` moves a `Kernel` route, `aia.rs:evacuate_locked`), which would make a
second consumer possible for a moment.

**H10. S2's console printing under `OBJ0`.** After `OBJ0` is gone from the handler (S2 now needs it for `iodomain_fault_added` only; with F10 under the object's `OBJ` it needs none)
the `UART` take stays and is the rate-limited one.

### 5d. Remaining takes of `OBJ0` after these candidates

S1, S4, S12 are boot and may stay on whatever replaces the lock. S2, S3, S5, S10 lose it (the object's `OBJ` and the writers' `AIA` replace it). S6 to S9 and S11 lose it
if the caller's table and the registry are reached the way the hot paths reach them. S13 to S15 are LA3's cleanup; their device arms need `AIA` (writers) and `IOMMU` only.

## 6. Open questions, collected

1. (P5) Does the file's atomic protocol (`file_notice`, `file_arm`) alone keep "at most one fire per pending bit, no lost bit" against a concurrent `ack` on another hart, or must `fired` and the file transition share a take? No model of that interleaving without the big lock was found.
2. (P9, LA6) What `hart_change` still needs `OBJ0` for once routes are ordered by `AIA` and `hart_state`; the thread-pin half is the scheduler's.
3. (P16) Is "a vector is placed once, a failed placement is not retried" the intent?
4. (H2a) Is re-read-and-mask enough to replace the one-hold `aim_and_unmask` (P8), given the MMIO ordering the code relies on (`aim`'s read-back and `fence iorw, iorw`)?
5. (5c) Does the owner count `iodomain_map` and `iodomain_unmap` (a driver's start and stop, long calls with a take per fence poll) as administrative calls? Does a device fault count as steady-state work?
6. (5) Does exception 3 (a lock per hardware unit) stand for `AIA` on the device-interrupt path, given rule 3 of `lock-audit.md`? The candidates in 5a need no answer, but the fix plan's choice between "writers' lock only" and "keep one lock, shorter" does.
7. (H9) May the IOMMU fault-queue source be evacuated to another hart while a handler runs? (`evacuate_locked` moves `Kernel` routes.)
