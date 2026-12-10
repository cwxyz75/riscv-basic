---
id: ODV2
kind: slice
title: "obj0-devices 2: the interrupt path with no global lock: route words read lock-free, a lock per source, vector notice and acknowledgement in one object take, placement by the worker with retry"
area: kernel
horizon: long
complexity: H
change_risk: H
epic: obj0-devices
blocked_by: []
refs: [ODV0, ODV1, ORG4, ORG5, OD325, OD326, OD329, OD335, OD337, IOMMU-SPEC, SCHED-SMP-SPEC, INVARIANTS D5, docs/records/notes/2026-12-08-obj0-inventory-devices.md, docs/prompts/lock-audit.md]
---

**What.** LA4 sections 5a and 5b for the per-event and per-call paths: `device_interrupt` (`AIA` 3.16 per interrupt, `OBJ0` 1.44),
`interrupt_ack` (`AIA` 1.75, `OBJ0` 1.41), `object_wait` (`AIA` 0.039, the first wait's placement) and `interrupt_deliver_here`. After it:
- The route table is read with no lock.
- `AIA` is taken only to change a route (and by the administrative calls).
- A wired or kernel-owned source's aim-and-unmask is under a lock of that source.
- A vector's notice and acknowledgement are each one take of the interrupt object's own `OBJ`.
- No `OBJ0` on these paths.
- Inventory sites S2, S3, S5 and S10 and the interrupt calls' share of S8 and S11 go. Fields F1 and F3 to F7 move to the paths below,
  and F10 changes (the fault signal).

**Owner answers used:** 3 (a device fault may take the IOMMU unit's lock), 4 (a vector whose placement failed is retried), 9 (`debug_stat` is
administrative).

## 1. Route words: the identities, the sources, the vectors (state `A1` to `A5`)

`kcore::msiid::MsiIds.slots: Vec<Slot>` and `aia.rs:Table.at`, and the hot fields of `kcore::iovec::VecRoute`, become arrays of atomic
words. They are allocated once at boot (`aia::discover`), never freed, never grown, and published as `&'static` (a `static ROUTE_WORDS`
once-cell in `aia.rs`). Writers keep `AIA` (`TABLE_LOCK`) and write with `Release`. Readers load with `Acquire` and take no lock. The
writer-side structures (`MsiIds`'s `cursor`, `free`, `routes`; `Vectors`'s `cursor`, `used`, `leaked`, `spent`, `resettle` and each
route's `domain`, `index`, `job`, `named`, `target`, `busy`) stay in `Table` under `AIA`.

- **Identity word**, one per (file, identity): `kcore::msiid::IdWord(u64)`, encode and decode pure.
  - Layout: bits 0-2 state (Free, Opening, Live, Moved, Retiring); bit 3 `moved`; bits 4-5 route kind (Ipi, Kernel, Wired, Vector);
    bits 8-31 value (the source, or the vector route number `n`: sources are at most 1023 on the APLIC, routes below 2^24); bit 59 link
    present; bits 32-58 the link place (hart 16 bits, identity 11 bits: `from`, `to`).
  - `MsiIds` writes every transition (`alloc`, `alloc_any`, `move_to`, `opened`, `drained`, `end`, `retired`, `evacuate`) as one `store`
    of the whole word. No reader ever needs two words of one identity to agree.
- **Source word**, one per source (wired or kernel-owned): `at[s]` becomes an `AtomicU64`: bit 32 present, bits 0-26 the Live place.
  - It is written only by a writer that holds `AIA` **and** the source's lock (below).
  - Invariant (to `INVARIANTS.md`): under `IRQSRC(s)`, `at[s]` names a Live identity of route `Wired(s)` or `Kernel(s)` whenever it is set.
- **Vector route words**, per route `n` (`kcore::iovec::RouteWords`):
  - `head` (gen 32 bits, state 8, `busy` 1);
  - `obj` (the interrupt object's slot index + 1, as `irqown` stores it; 0 none);
  - `file` (the interrupt file's physical address);
  - `place` (gen 32, `placed` 1, `want` file 16).
  - `obj` and `file` are written before `head` turns Live (`attach`) and are not rewritten while that generation lives. A new grant bumps
    `gen` in `head` before it writes them.
  - A reader loads `head`, then `obj` and `file`, then `head` again. It uses them only if the two `head` loads are equal and Live.
  - `Vectors.unplaced` becomes the atomic `aia::UNPLACED` itself: incremented by `attach`, decremented by the `placed` compare-and-swap.
    Its end-of-section publication in `with_table` (`aia.rs` lines 110-127) is deleted. `Vectors.strays` becomes the atomic
    `aia::STRAYS` (`debug_stat` 147).

## 2. A lock per source: `IRQSRC` (P8)

**New class `IRQSRC`.**
- One instance per wired or kernel-owned source: an array of `klock::Spin<()>` sized at boot to the controller's sources + 1, as
  `IrqOwners` is (`kcore::irqown`).
- Place in the order: **after `AIA`, before `OBJ`**. Writers take `AIA` then the source's lock. A taker holds no `OBJ`, and nothing takes
  `AIA` under it.
- IRQ context: **yes** (the kernel-source path, interrupts off, as every spin lock).
- Never two: `evacuate` takes each source's lock in turn, never nested.
- Not a single-instance lock: one per hardware line.

**What it serialises.** The look at `at[s]`, the aim and the unmask (`aim_and_unmask`) against `release` (mask, then end), a move's aim
(`move_locked`, the work loop's `opened`) and `install_here`'s end of an old route. That is P8's one-hold property, which `AIA` gave by being
held across the three.

**Why not re-read-and-mask (LA4 Q4, answered from the code).** It is not enough:
- `aim_and_unmask` without a lock, re-reading `at[s]` after its unmask, races a **move**. `move_locked` and the work loop's `opened` aim the
  source at a new identity and keep its mask as it was (`aia.rs:deliver`: `o.retiring.is_none().then_some(s)`, a moved route is not
  unmasked).
  - A reader that re-reads, sees a change and masks has masked an acknowledged source. A level line then stays masked with nobody to unmask
    it.
  - A reader that aims at a stale identity (read before a move, aimed after it) sends the next message to an identity that may be retired
    and reused. In MSI delivery mode the APLIC forwards a level source's message once and pends it again only on `setipnum` (the module
    comment, `aia.rs` lines 20-22), so that message is lost.
- A per-source lock makes the look, the aim and the unmask one section against every writer of that source, with no ordering argument over
  MMIO.

**Who takes `IRQSRC(s)`, and how often:**
- `aim_and_unmask(s)`: once per wired `interrupt_ack`, once per kernel-source handler run, once per `interrupt_create`'s `enable`.
- `release(s)`: once per burial of a wired interrupt object.
- `install_here`: `interrupt_create`.
- `move_locked`: a synchronous `interrupt_deliver_here`.
- The work loop's `opened` for a `Wired` or `Kernel` route (`route_work`, below).
- `evacuate`'s `Replaced` arm: once per source it re-places.
- The device worker's source move (section 4).

## 3. The interrupt path (`aia.rs:deliver`, `deliver_one`; `iommu.rs:vector_notice`, `fault_interrupt`)

- **`act` reads the identity word with no lock** (`aia.rs` line 888, called from `deliver_one`, line 928, which takes `with_table` today:
  the 3.16 per interrupt). `Act::Wired`'s misroute flag reads the source word. P4's tolerance is unchanged: a source released and made again
  between the read and `irq_fired` costs a spurious `INTERRUPT`, and `debug_stat` 5 stays advisory.
- **`Act::Kernel`:**
  - `disable(s)`, then the handler with **no** `bkl::in_trap_uncharged` (line 951), then `repend`, then `aim_and_unmask` under `IRQSRC(s)`.
  - `fault_interrupt` (`iommu.rs` line 426): `fault_one` under `IOMMU` per record (owner answer 3; ODV4 changes the inner locks). Then
    DEVICE_FAULT is raised through `wake::with_irq_view` (`ipc::iodomain_fault_added` over the view: one take of the domain object's `OBJ`),
    not `with_objs`.
  - `command_interrupt`: unchanged (`IOMMU` only).
  - The console lines stay printed after `IOMMU` is let go (H10).
  - **LA4 Q7, answered from the code:** the fault-queue source cannot have two handlers running at once. `deliver_one` masks it before the
    handler and only the handler's own `aim_and_unmask` unmasks it. A move of a kernel route (`evacuate`'s `Moved`, completed by `opened`)
    keeps the mask, and the APLIC keeps an edge that arrives while masked. So one consumer of the fault queue at a time, though successive
    runs may be on different harts.
- **`Act::Vector(n)`:** `iommu::vector_notice(p, n)`, with no `bkl::in_trap_uncharged` (line 967).
  - Read the route words (section 1). If they are not Live and consistent: no fire.
  - Else, in `wake::with_irq_view`, one take of the object's `OBJ`: new `ipc::interrupt_vector_notice(v, obj, VectorRef{n, gen}, file_op)`.
    - It checks that the object is a live interrupt object whose `vector == Some(VectorRef{n, gen})`. The object is the authority, as
      `irqown`'s comment says of wired owners.
    - If `fired`: nothing (a stale notice).
    - Else `file_op` = `iovec::file_notice(mem, file)`. If it took the bit: `claims += 1`, `fired = true`, assert `INTERRUPT`. All in the one
      take.
  - The file's memory is valid for the whole take: it is freed only after every identity of the route is retired, and this identity is
    retired by this hart's work loop, which runs after the claims on the same hart (`deliver`).
- **The route work** (`deliver`'s second half, lines 999-1046), on the identity's own hart:
  - The scan over identities `2..=num_ids` with a take per identity (H5) is replaced by a per-file `kcore::deferred::PendingSet` of
    identities to open or retire (`aia::WORK_IDS`, one set per file).
  - Every writer transition to Opening or Retiring on file `f` does `WORK_IDS[f].set(id)` inside its `AIA` hold, before `ask(f)`.
  - The hart takes the set's indices. For each it reads the identity word with no lock and does the CSR step (`open_here` or `close_here`
    and `deliver_one`). Then one `AIA` hold does `opened` or `retired`. For a `Wired` or `Kernel` route's `opened`, `IRQSRC(s)` is taken
    inside it (to set `at[s]` and aim).
  - These takes are **route changes**. They are counted on a census sub-path of their own, **`route_work`** (`census::enter_off`, as
    `CALL_TAIL_DRAIN` is), not on `device_interrupt`.
  - P6 and P7 keep their tolerance (c): `opened` returns `None` unless the slot is still Opening (`kcore::msiid`), and only the owner hart
    retires.

## 4. The calls: `interrupt_ack`, `interrupt_deliver_here`, `object_wait`

Where each runs today: a wired source's `interrupt_ack` and `interrupt_deliver_here` reach `object_call`'s `bkl::section` (S11, `trap.rs:2258`,
`wide_sections`' arms at `:2545`); a vector's reach `device_domain_call` and its `Kenv::irq` sections (S8, `with_caller_opt` = `OBJ0`); `object_wait` is
a direct call that ORG4 already runs with no section, so only its first wait's `AIA` take (`iommu::first_wait`) is this ticket's. After this ticket
they run on **ORG4's caller with no `OBJ0`** (review M8: one design, ORG4's, not a second one here): the wired arms join ORG4's `free_of_obj0` and run
through `dispatch_view` with the call's `CallCx`; the vector arms use the call's one `CallCx`, which `dispatch_call` passes to `device_domain_call` as a parameter (ORG4: one per call; no second one is made).
- The caller is `CallCx`'s: `own_pid()`, `proc_head(pid, &pin)` (its `HtCell` and job), in the call's epoch read section.
- A handle is resolved with `ipc::resolve_entry(ht, h, rights)`, as `hot.rs:object_wait_hot` does (line 919).
- The object step runs over a `kcore::observe::View` of `obj_shared()` with `CallCx`'s answer; the wakes are delivered and the owed kicks made by
  ORG4's `call_end`.
- No pin is held across a wait or a fence.

**`interrupt_ack`, vector** (`ksys::iodomain::interrupt_ack_vector`, line 1534):
- Read the route words for the object's `VectorRef` (Live, same `gen`, `obj` is this object). Else `BAD_STATE`, as today.
- Then one take of the object's `OBJ`, new `ipc::interrupt_vector_ack(v, obj, VectorRef, file_op)`:
  - `BAD_STATE` unless `fired`;
  - `fired = false`;
  - `file_op` = `STRAYS += file_strays(file)`, then `ack_arm(file)`. If that took a bit: `fired = true`, `claims += 1`, assert
    `INTERRUPT` (fire again at once);
  - return the claims.
- Then, with no lock, the placement request (below) if the `place` word says not placed.
- No `AIA`, no `IOMMU`.
- Note: an ack racing a domain's `iodomain_destroy` step 1 may set the enable bit of a file whose domain is being destroyed. That is today's
  behaviour too (today the ack's `AIA` section can come after step 1). It is harmless: the entry is invalid and the device quarantined from
  that fence on, and the file is freed after it.

**`interrupt_ack`, wired** (`trap.rs:interrupt_ack_call`, line 2952):
- `ipc::interrupt_ack` (the object's `OBJ`), then `aia::aim_and_unmask(irq)` under `IRQSRC(irq)`. **No `move_here`** on the call.
- If `at[irq]`'s hart is not the calling hart's file, a **source move request**:
  - `aia::SRC_WANT[irq].store(this_file)`, `aia::SRC_MOVES.set(irq)` (a `PendingSet` over sources), `deferred::DEVICE.queue_and_kick(&DEVICE_UNIT)`.
  - The device worker moves it (section 5).
  - The source follows the acknowledging hart as before, a little later: the next message may still arrive on the old hart.
  - `SYSCALLS.md`'s `interrupt_ack` text says so.

**`object_wait`, first wait** (`iommu::first_wait`, line 729, called from `trap.rs` line 2222 and `hot.rs` line 936):
- The quick look stays: one load of `aia::UNPLACED`, and `is_interrupt` over the view.
- Then, over the view, the object's `VectorRef` (the object's `OBJ`, one take), the route words, and a compare-and-swap of `place` from
  (gen, `placed` 0) to (gen, `placed` 1, `want` = this file).
- On success: `UNPLACED -= 1`, `aia::PLACE_PENDING.set(n)` (a `PendingSet` over routes), `deferred::DEVICE.queue_and_kick(&DEVICE_UNIT)`
  (ODV1 1.1, 1.2).
- No `AIA`. No `OBJ0`: `first_wait_vector`'s `Kenv::irq` goes.

**`interrupt_deliver_here`** (both kinds) **stays synchronous**: the call returns OK only when the route is on the calling hart (IOMMU-SPEC
8.5). It is labelled administrative (exception 4) in the allow-list since OD328, and this slice keeps that label. It runs over the caller
view (no `OBJ0`), then `aia::move_here` (`AIA` + `IRQSRC`) for a wired source, or `move_vector_here` (`AIA`, `IOMMU`, the fence) for a
vector, as today.

## 5. Placement by the device worker, with retry (owner answer 4; P16)

`iommu::device_unit` (ODV1) gains two steps, each bounded at 64 per unit:
- **Vector placements.** For each `n` taken from `PLACE_PENDING`: read `place` (gen, `want` f). Then the new `move_to(v, f)`: like
  `kcore::iovec::Vectors::move_here`, but with an identity on file `f`, asked of its hart as `grant_begin` does for a hart other than the
  calling one. Then `retarget`, the fence (`wait_vector`) and `fenced`, as `move_vector_here` does.
  - On `NoMemory` (no identity on `f`), `Busy` past the bound, or a fence that timed out: compare-and-swap `place` back to `placed` 0 and
    `UNPLACED += 1`. The next `object_wait` or `interrupt_ack` on the vector (which follows its next fire) asks again.
  - On `Dead`: nothing.
  - "Retried at its next `interrupt_deliver_here` or the next time it fires": a fire runs in IRQ context on the vector's current hart and
    cannot know the waiter's hart. So the retry is asked by the call that follows the fire. `interrupt_deliver_here` always moves.
- **Source moves.** For each `s` taken from `SRC_MOVES`: under `AIA`, then `IRQSRC(s)`: if `at[s]` is Live, on a hart other than
  `SRC_WANT[s]`, that hart's file is `usable` and has a free identity: `ids.move_to(at, f)` (Opening on `f`, `from` = the old place),
  `WORK_IDS[f].set(id)`, `ask(f)`. File `f`'s route work opens it and aims the source (the evacuation's path).
  - Otherwise nothing: the next acknowledgement from another hart asks again.

## 6. P11: the fault signal against the fault ring (field F10)

LA4 P11, fix (b), a sequence number:
- `kcore::iodomain`: the domain's ring gains `added: u64`, the count of records ever added.
  - `FaultOutcome` gains `seq` (the `added` after this record).
  - `fault_read` returns `seen` (the `added` at the read, with the record and `more`).
  - `has_faults` becomes `fault_seq(d) -> u64`.
- `kcore::ipc::IoDomainObj` gains `fault_seq: u64`.
  - `iodomain_fault_added(obj, seq)`: `fault_seq = max(fault_seq, seq)`, `fault = true`, assert DEVICE_FAULT.
  - New `iodomain_fault_read_done(obj, more, seen)`: if `more`, `fault = true` (no assert). Else, if `fault_seq <= seen`, `fault = false`;
    else unchanged.
  - Both are one take of the object's `OBJ`.
- **Why it holds** without one hold over ring and flag:
  - A record added after the reader's look has `seq > seen`. If its raise ran before the reader's clear, the clear is refused. If it ran
    after, it sets the flag again.
  - What a reader may see: DEVICE_FAULT up with an empty ring, for the moment between those two. `iodomain_fault_read` then answers
    `SHOULD_WAIT` and clears it.
  - `SYSCALLS.md` says so.
- The callers:
  - `fault_interrupt` (above);
  - `iodomain_fault_read` (`ksys/src/iodomain.rs` line 1007), which still runs in its `obj_iommu` section until ODV3, now calling
    `iodomain_fault_read_done`;
  - `iodomain_create`'s tag section: `set_tag`, then `fault_seq`, then `iodomain_fault_added(obj, seq)` if `seq > 0`.

## 7. P9: `hart_set_online` (LA4 Q2, answered from the code)

The routes need no `OBJ0`:
- `hart_change` (`thread.rs` line 810) compare-exchanges `hart_state` to DRAINING first.
- Every placement (`install_here`, `alloc_any` in `grant_begin`, `move_here`, the worker's moves) checks `leaving` / `usable` inside its own
  `AIA` hold.
  - A placement whose hold comes after the evacuation's sees DRAINING: the lock's release and acquire order the state store before it.
  - A placement whose hold came before is moved by the evacuation.
- What still needs `OBJ0` there is the scheduler's half (`offline_refused`, `begin_offline`: thread pins), which is the lifecycle epic's
  (OLF4).

This slice renames `aia::evacuate_locked` to **`aia::evacuate`**, whose doc now says "the caller holds `AIA`" (in place of "the caller holds the object
lock"; it asserts it), and takes `IRQSRC(s)` in its `Replaced` arm. `hart_change` keeps calling it inside its `bkl::section` until OLF4 replaces that
section with a hold of `AIA` (OLF4 calls it `aia::evacuate`, with `AIA` held, between its `offline_reserve` and `offline_commit`; a NoMemory from it changes nothing, as
today).

## 8. Two-step pairs touched

| Pair | Fix |
|---|---|
| P2 | (c), as LA4 says: `aim_and_unmask` re-reads `at[s]` under `IRQSRC(s)`. An ack after a destroy is a no-op; after a re-create it can unmask the new owner's source early (a spurious `INTERRUPT`) |
| P3 | (c): the synchronous move re-reads under `AIA` |
| P4 | tolerance kept (section 3) |
| P5 | (a): one `OBJ` take over check, file step and fire (`interrupt_vector_notice`), and over clear, strays, arm and fire (`interrupt_vector_ack`). **LA4 Q1, answered:** the file protocol alone keeps "no lost bit, at most one fire per bit" but not D5. Two interleavings leave the enable bit **set while the object is fired**: (i) an ack's clear, then a notice that takes the bit and fires, then the ack's arm; (ii) two notices of a Moved vector, one firing and the other re-arming. A message then sends a needless notice, against IOMMU-SPEC 8.5 "while fired, a message sets pending and sends nothing". The loom model below shows it |
| P6, P7 | (c) kept; the scan is replaced by `WORK_IDS` |
| P8 | `IRQSRC` (section 2) |
| P9 | section 7 |
| P11 | (b), section 6 |
| P16 | owner answer 4, section 5 |

## 9. Locks, summed up

- New class: `IRQSRC` (section 2).
- `AIA`: taken only by route changes (`route_work`, the device worker, `interrupt_create`, `interrupt_deliver_here`, burials,
  `hart_set_online`, grants, revokes, destructions) and by `debug_stat` 141, 145, 146, 148, 149 (administrative). It is no longer held while
  an object is created (ODV3 finishes that for `grant_attach`) or while a vector fires.
- `OBJ`: a notice takes one (two before); a vector ack takes one (three before).
- `IOMMU` on `device_interrupt`: the fault handler only (exception 3, owner answer 3).

## 10. Allow-list rows

- **Removed:**
  - `AIA device_interrupt`, `AIA INTERRUPT_ACK`, `AIA OBJECT_WAIT`;
  - `IOMMU INTERRUPT_ACK`, `IOMMU OBJECT_WAIT`;
  - `OBJ0 device_interrupt`, `OBJ0 INTERRUPT_ACK`, `OBJ0 INTERRUPT_DELIVER_HERE`;
  - `OBJ0 OBJECT_WAIT` (ORG4 left it `to go: ODV2`: the first wait's `iommu::first_wait` takes `OBJ0` through `Kenv::irq`; ORG0's acceptance wanted it gone).

  That is 9. The burials' `AIA` and `IOMMU` takes are on ORG5's `object_cleanup` path (`exception 3, OD337`) and `notify` has no cleanup since ORG1,
  so nothing else lands on these paths; a gate take on one of the 8 means this PR is not done.
- **Added:** `AIA route_work` (exception 3: a route change's second half on the identity's hart). The take moved from `device_interrupt`.
- **Relabelled:**
  - `IOMMU INTERRUPT_DELIVER_HERE`: `to go: OD326` to `exception 4` (OD328's label for the call);
  - `IOMMU HART_SET_ONLINE` and `IOMMU DEBUG_STAT`: to `exception 4` (owner answers 2 and 9).
- **Sites:** `AIA` loses the take sites in `act`'s caller, `vector_notice`, `first_wait_vector`, the ack and the old scan. The PR lowers
  the number to the count `lock_census.py sites --list` gives.

## Requirements from other epics (fix plan, 2026-12-08)

Collected from the planners' cross-epic notes; each is part of this ticket.
- **`aia::evacuate`** (renamed from `evacuate_locked` here) is called with `AIA` held by `thread.rs:hart_change` (OLF4). After this ticket
  `hart_change`'s `bkl::section` covers only the scheduler half (`offline_refused`, `begin_offline`); routes need no `OBJ0` (LA4 Q2).
- **Suite tests** of this ticket that assert "no global lock" run ORG5's `census_noise()` in their window.

## Acceptance, written first

- **Host, `kcore/tests/iovec_notice_loom.rs` (loom and shuttle; the model that answers LA4 Q1).**
  - State: the file's enable bit E and pending bit P (`AtomicBool`s through the `Mrif` operations of a `PhysMem64` model); the object's
    `fired` and `claims` under a loom `Mutex` standing for `OBJ`.
  - Threads:
    - a "device" that sets P twice, each time spawning a notice if E was set;
    - two notice threads (a Moved vector's two identities);
    - one ack thread that acks whenever it sees `fired`, up to twice.
  - Properties at every quiescent point:
    - (1) `fired ⇒ !E` (D5);
    - (2) claims equal the number of P bits taken by a notice or an ack, and no P set is lost: at the end P is clear, or E is clear and
      `fired` is true;
    - (3) no two fires for one P bit.
  - The model uses `interrupt_vector_notice` and `interrupt_vector_ack` (one `Mutex` take each).
  - **Negative control:** the split variant (check, file step and fire in three takes, as the code would be with `OBJ0` simply removed).
    Loom must find property (1) broken. That is the answer to Q1, kept as a test.
- **Host, `kcore/tests/msiid_words.rs`:** every `Slot` round-trips through `IdWord`. A shuttle test runs one writer through random
  transitions (under a lock) and two lock-free readers. Every word a reader sees decodes to a slot the writer actually wrote (no torn state).
- **Host, `kcore/tests/iodomain_fault_seq.rs` (loom):** interrupt side (add, then raise with `seq`) against reader side (read, then
  `read_done`). Property: whenever the ring is not empty at quiescence, `fault` is true. Negative control: today's `set_fault(more)` without
  `seen`. Loom finds a record waiting with no signal.
- **Suite, `interrupt_path_takes_no_global_lock`** (new; the vector device of `msi_granted_vector_is_delivered`). A thread pinned to the
  vector's hart:
  - waits, acks, waits;
  - 1,000 fires and acks.
  - Read `debug_stat` 351 before and after for (`OBJ0`, `AIA`, `IOMMU`) on `device_interrupt`, `INTERRUPT_ACK` and `OBJECT_WAIT`.
    All deltas 0.
  - `debug_stat` 162 and 163 (notices, notices that fired) are consistent with 1,000 fires.
  - A wired twin on the RTC (`interrupt_object_fires_and_masks`'s source): 200 fires and acks from the source's hart. `AIA` delta 0 on both
    paths.
- **Suite, `vector_placement_retries`** (new):
  - Fill hart 2's file to its last identity (grants on a second domain placed there).
  - First `object_wait` from a thread pinned to hart 2 on a new vector: the placement fails; `debug_stat` 148 shows the old place.
  - Free one identity on hart 2, fire, and ack from hart 2. Within 1 s `debug_stat` 148 names hart 2.
- **Suite, existing:** `interrupt_object_fires_and_masks` with `fault-aia-no-unmask` and `fault-aia-no-repend`;
  `msi_granted_vector_is_delivered`; `pci_virtio_blk_interrupts_through_msix` with `fault-vector-no-unmask` and `fault-vector-no-repend`;
  the hart offline and online tests. All stay green.
- **Negative control (census):** a build feature `fault-aia-read-locked` puts `with_table` back around `act`. Under it,
  `interrupt_path_takes_no_global_lock` fails.
- **Smoke: this is the epic's riskiest slice; the one hand-started smoke runs after it** (ODV0).

**Review.** **Fable**, in this PR (the interrupt path, a new lock class, IRQ-context locking). **PR.** One PR into `epic/obj0-devices`.
Size: 1,500 to 2,000 lines of diff.
