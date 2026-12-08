# Re-review of the fix plan's fix (`git diff d0707ad1 HEAD`, commit 281f689b), read-only

Tree: `/Users/c.wellock/rb-req`. I read the whole diff (39 files), ORG5 in full, the review note, OD337 and SCHED-SMP-SPEC amendments (e) to (l). I checked
the claims against `kernel/`, `kcore/`, `ksys/` and `LOCK-ALLOW.md`. Nothing was built or run. `work.py check` passes.

**Count: 0 blockers, 4 majors, 6 minors.** One further point is a judgement for the owner (section C (a)).

---

## A. Status of each review finding

| Finding | Status | Note |
|---|---|---|
| B1 | **Partly fixed** | ORG5 covers the four sources the review named. It misses two more of the same kind (major 1). |
| B2 | Fixed | (a) the pid now comes from `own_pid`. (b) and (c) `ready` reads the thread's own `killed` and its own interrupt flag; `INTERRUPT_FLAGS` is deleted by TTB3. (d) a model case is added. |
| M1 | Fixed | Every arm of `object_call` and of `process_table_call` has an owner. The 51 `SYSCALL_n` rows go in ORG4. LARGE `vmo_create` goes in OMM3. `OBJECT_GET_INFO` goes in OLF1. S14 and S15 go in ODV3 9a. The three wait rows go in ORG4. (I checked this against `trap.rs:2130-2250` and `ksys` `ipc_call`, `vmo_call`, `job_call`.) |
| M2 | Fixed | One item queue (`klock::workq`). Owed kicks are made at every no-lock point. OLF3 has its own kind. Each new path's rows are listed. |
| M3 | **Partly fixed** | The drain (help by units) and `iodomain_create` (a wait with a lift) are fixed. The pager waiters' cure depends on a 10 ms tick that does not exist (major 4). |
| M4 | Fixed | OMM1 is rewritten on ORG1's counter, with a per-job `pagers` list. |
| M5 | Fixed | By OD337 (2): ORG5 is the one owner of `AIA`/`IOMMU object_cleanup`. |
| M6 | Fixed | `thread-tables` now runs first. OMM3 uses `CallCx`. |
| M7 | **Partly fixed** | Each MLK ticket now names its rows. The closed lists in MLK1 and MLK4 miss takes that remain (major 3). |
| M8 | Fixed | One choice is still left to the engineer, IPF2's flag name, and it is harmless. |
| M9 | Fixed | TTB2 now publishes the edge, then walks to check it, and takes it back on a cycle. A test with three threads making a ring is added. |
| M10 | Fixed | ODL1 states the kernel page fault's locks. Its argument checks out against `trap.rs:866` (`bkl::violates(Class::Vmo)`), `vmofam.rs:500` and `kmem.rs:539`. |
| Minors 1-5, 7-9, 11 | Fixed | |
| Minor 6 | **Fixed, with a new defect** | See major 2. |
| Minor 10 | Fixed for P22 and the ptab walks | P35's argument is wrong (major 2). |

---

## B. Defects

### Major 1. B1 is only partly fixed: `copy_sync` and `suspend_blocks` still take `OBJ0` on the current call's path
**Tickets:** ORG5, ORG4 (row deletions), ODV1 1.5 (`wait_prepared` step 1), OMM3, OLF2.

**Evidence (verified in code).**
- **`copy_sync`.** `cow_sync` (`kernel/src/user/calls.rs:1524`) ends in `copy_sync()` (`:1544`). For each family the thread owes, `copy_sync` opens `copy_section` (`:1616`, `:1627`, `:1641`), which is `any_state`, so it takes `OBJ0` (`:1680`).
  - `cow_sync` runs at the tail of every full call (`trap.rs:1649`), at the tail of a hot call (`hot.rs:390`, `:440`), in `thread::block` (`thread.rs:1878`) and in the wait loops (`:2292`, `:2363`). It is also step 1 of ODV1's new `wait_prepared`.
  - A call owes a copy sync when it makes a page visible, or replaces one, in a VMO that other mappings reach (`kcore/src/cowsync.rs:1-8`, MM8). A user copy into a shared VMO can do that.
  - `LOCK-ALLOW.md` line 46 says so outright: "`copy_sync` is the thread's own copies and stays on the call's path".
  - `copy_section` goes only in OMM3.
- **`suspend_blocks`.** It is `with_state` (`kernel/src/user/lifecycle.rs:1037-1051`), so it takes `OBJ0`. It goes only in OLF2: TTB3's list of removed sites does not include it. It is step 1 of every `wait_prepared`, so a thread suspended while it waits takes `OBJ0` on `OBJECT_WAIT`, `PORT_WAIT_MANY` or `CHANNEL_CALL` as soon as it is woken.

**Consequence.**
- ORG4 deletes `OBJECT_WAIT`, `PORT_WAIT_MANY`, `CHANNEL_CALL`, `CHANNEL_READ`, `SOCKET_READ` and the other registry rows, and says "if the gate census shows one of the 81 still taking `OBJ0`, the PR is not done".
- The epic gate's suspend tests, and any boot whose user copies log copies (the `rt` rings are shared VMOs), will show these takes. That is the same dead end B1 described: rule (g) forbids both keeping the row and closing the PR.
- `census_noise()` does not catch it. Its victims only loop `thread_yield`, so it never puts incidental work on the measured calls' paths. It only proves that the generic wrappers work.

**Fix.**
- TTB3 already owns the suspend state under `THREAD`. Have it take `suspend_blocks`'s `with_state` out as well: raise SUSPENDED under the own `THREAD` and then the thread object's `OBJ`, which is legal. That makes it lock-free before ORG4.
- For `copy_sync`, either:
  - move `copy_section`'s conversion (a memory-only section over the caller's `AS` and the family) from OMM3 to a slice before ORG4; or
  - have ORG4 relabel the rows of calls that copy to user memory `to go: OMM3` instead of deleting them.
  - Do **not** move it to a census path of its own: it is the thread's own work (LOCK-ALLOW line 46).
- Add to `census_noise()`: a waiter in `object_wait` that is suspended and then woken, and a `channel_read` into a VMO mapped in two processes.

### Major 2. OLF4's new hart-offline order (the fix of minor 6) breaks "a refusal changes nothing" and makes the P35 argument false
**Ticket:** OLF4 section 5.

**Evidence (verified in code).**
- OLF4 now runs `begin_offline(v)` first and `aia::evacuate(v)` only if that succeeds.
- `evacuate_locked` can refuse with `NoMemory` "with nothing changed, when the other harts have too few free identities" (`kernel/src/arch/riscv64/aia.rs:810-816`).
- `begin_offline` (`kcore/src/sched_smp.rs:427-465`) commits at once: it lowers `online_count`, removes `v` from the `online` mask, calls `set_offline(true)` and stores `online[v] = false`. Nothing undoes it.
- The draining hart's idle step starts as soon as `!is_scheduler_online(hart())` (`kernel/src/thread.rs:740-758`): it evacuates threads and timers, runs `forget_hart`, and goes offline.

So:
1. A `NoMemory` from `evacuate` after `begin_offline` leaves the hart out of the scheduler while `hart_change` answers the error and stores `HART_ONLINE` (`thread.rs:832-835`). That is an inconsistent state, and the opposite of "a refusal changes nothing" (`thread.rs:827`).
2. OLF4's P35 text says "the idle step's work starts only after the routes are gone". It does not: it starts at `begin_offline`, before the evacuation.
3. IOMMU-SPEC 8.5, as the code quotes it, says the routes move **first**. The new order inverts that.

OLF4's new suite test only covers the pin race, not `NoMemory`.

**Fix.** Choose one:
- Keep today's order (evacuate, then `begin_offline`, both under `AIA`). If `begin_offline` refuses (a pin made since), move the routes back, or document that a refused offline may leave routes moved. Routes on any online hart are valid.
- Split `begin_offline` into a refusal step (made under `RQ[v]`, which sets a flag so that later pins are refused) and a commit made after the evacuation. A failed evacuation then clears the flag.

Either way, add `NoMemory` (identities exhausted) to the suite test.

### Major 3. The M7 fix's closed row lists leave out takes that remain: the idle loop's audit and trim, and `debug_stat`'s slot readers
**Tickets:** MLK1, MLK4, MLK0 (the epic's acceptance).

**Evidence (verified in code and in `LOCK-ALLOW.md`).**
- **`FRAME idle`.** MLK1 says `FRAME` is left only on `DEBUG_STAT`, `boot` and `other_kernel_thread`, and that every other `to go: MLK1` row leaves, `FRAME idle` (line 765) included. But the idle loop runs the frame-ledger audit in debug builds (`thread.rs:641-648`, `ledger::debug_audit_if_asked`, asked for by every 16th teardown). MLK1's own design has that audit take `FRAME` once after pausing the harts. The gate boots are debug builds (`cd kernel && cargo build`).
- **`KSTACK idle`.** MLK4 says `KSTACK` is left only on `boot` and `other_kernel_thread`, with every other take in the refill column. But the idle loop calls `kstack::trim` (`thread.rs:637`). That takes the slot lock (`KSTACK` 0) and `KPT` for a whole batch (`kstack.rs:530-545`: "unmapped under `KPT`"), outside any refill. MLK4's statement that `KPT` is taken "only when a slot is mapped anew, which happens only inside a refill" ignores the trim. The row `KSTACK idle` (line 642) is deleted.
- **`KSTACK DEBUG_STAT`.** The slot statistics `free_slots`, `refused`, `trimmed` and the formula readers take `slots()` (`kstack.rs:674-762`). MLK4 deletes the row (line 621) and does not make these readers atomic.

The first gate boot after MLK1 or MLK4 will fail, and rule (g) forbids adding the rows back.

**Fix.**
- MLK1 keeps `FRAME idle`, labelled with an OD for the debug audit (or exception 2: the idle loop's background work).
- MLK4 keeps `KSTACK idle` (exception 2, the trim) and `KSTACK DEBUG_STAT` (exception 4), or makes the readers atomics.
- Update MLK0's list to match.

### Major 4. OMM1's dead-pager waiter "answered within 10 ms whatever the worker's priority" relies on a tick that exists only for unsent requests
**Ticket:** OMM1 section 3 (the M3 fix for pager waiters) and its suite test `pager_death_runs_off_the_call_tail`.

**Evidence (verified in code).** `pager_wait` sets a 10 ms deadline only `if unsent`. Otherwise the deadline is `u64::MAX` (`kernel/src/user/waits.rs:738-746`). OMM1 says "`pager_wait`'s 10 ms retry tick also reads the end's PEER_CLOSED ... So a dead pager's waiter is answered within 10 ms of the death whatever the worker's priority". A waiter whose request was sent has no tick. With the test's priority-20 hog on every hart, the memory worker at priority 8 never runs `PAGER_DEATHS`, and the waiter sleeps for ever.

The test, and OMM4's M3 test, also need the waiting or creating thread to outrank the hog, or it does not run either. The tickets do not say so.

**Fix.** State the design. Either:
- every pager wait has a 10 ms deadline (a poll per waiting fault, which costs little); or
- a pager waiter lifts the memory worker with ODV1 1.3's lift while it waits, and `PAGER_DEATHS` gets the lift.

In both tests, set the waiter's or creator's priority above the hog's.

### Minor 1. ORG5's wrap sites leave `OBJ0`'s acquisition on the call's path
ORG5 wraps "`notify_held`, `cleanup_dead_held`". But the `OBJ0` take is made by `bkl::ensure(notify_held)` in `notify_with` (`wake.rs:255`) and by `bkl::ensure(cleanup_dead_held)` in `cleanup_dead` (`wake.rs:305`), before either body runs. A wrap inside the bodies leaves every call that finds `CLEANUP_HINT` set (`trap.rs:1965`, `:2139`, `:2203`, ...) taking `OBJ0` on its own path. ORG5's own acceptance would catch it on `THREAD_SUSPEND`, `THREAD_RESUME` and `THREAD_INTERRUPT`.

Fix: name the wrapped site as the `bkl::ensure(...)` call. Also, `notify_held` is at `wake.rs:277`, not `:257`.

### Minor 2. Teardown's direct `drain_dying()` is named by no ticket
`lifecycle.rs:493` calls `calls::drain_dying()` directly, outside `cow_sync`'s `call_tail_drain` wrap.
- MLK3 lists the dying queue's consumers as the call tails and the passes. Its generic rule ("a consumer on the wrong path: the PR moves it") would put this one under `call_tail_drain`.
- OMM4 then deletes `CALL_TAIL_DRAIN` and says the drain is `DRAIN_WORK` only.
- OLF3 says a covered class on `teardown_worker` means the PR is not done.

Fix: OMM4 replaces teardown's call with a queue of `DRAIN_WORK`, and MLK3 names the call.

### Minor 3. `CallCx` plumbing is ambiguous for the device and memory calls
- ODV2 and ODV3 have `device_domain_call` "build" a `CallCx` "as `trap::syscall` does". ORG4 makes one per system call in `trap::syscall`, taking the hart's `cold_ans`. A second one in the same call finds the answer gone.
- OMM3 says the memory calls "join `free_of_obj0` and run through `dispatch_view`". Those calls are routed by `syscall_special` to `process_call` or `direct_call` (`trap.rs:2132-2236`), not through `object_call`, and `dispatch_view` runs `ksys`'s `obj`, `ipc` and `vmo` entry points.

Fix: say that `device_domain_call` and `process_call` receive the call's `CallCx` as a parameter.

### Minor 4. ORG4's list of `process_table_call` arms leaves one out
`process_map`'s small path also reaches `process_table_call` (`calls.rs:982`). It is OMM3's, which comes before OLF1, so it has an owner. But ORG4's sentence "OLF1 ... the last: OLF1 deletes the section" relies on OMM3 converting that path, and OMM3 does not mention it.

### Minor 5. ODV1 1.2's reason is inaccurate
ODV1 1.2 says "a wake may not be made ... in IRQ context". `deliver_irq_wakes` makes wakes in IRQ context (`wake.rs:79-94`). The design still holds, because owed kicks are made there. Correct the sentence so that an engineer does not refuse the IRQ-context kick.

### Minor 6. `memory_wait` is presented as an application of amendment (j); it is a new rule
See C (a). Amendment (j) says each moved row "is labelled with its exception: 2 ... 3". `OBJ0 memory_wait` can carry neither; it is labelled `to go: OMM2`. Either record it as a `kind: decision` for the owner, or drop the path and relabel the affected call rows instead.

---

## C. The two calls the planner made

### (a) ORG5's `memory_wait` path
**This is not shared work, and it hides a call's own take.**
- The precedents of (j) move work done **for others** onto a path of its own:
  - `switch_reap` reaps another thread;
  - `call_tail_drain` completes other calls' closes.
- `LOCK-ALLOW.md` line 46 draws the line explicitly: "`copy_sync` is the thread's own copies and stays on the call's path".
- A pager wait or fence wait inside `channel_write` or `vmo_read` is that call waiting for the page its own copy needs. `fence_restart`'s sections (`take_need`/`put_need` on the thread's own need slot, its own kill check) are purely per-thread.
- (j) also requires an exception label (2 or 3), which these rows cannot have.

**Is it acceptable because the rows have an owner?** Only as a transitional label the owner approves.
- In its favour: the row is labelled `to go: OMM2`, OMM1 and OMM2 remove the takes, and no take is lost from the census. So nothing is hidden permanently.
- Against it: from ORG4 to OMM2, ORG4's claim that `channel_write`, `socket_read` and the other copying calls run without `OBJ0` is false, and the census no longer says which calls take it.
- So it is the planner's reinterpretation of an approved amendment, not an application of it.

Ask the owner (a `kind: decision`), or have ORG4 relabel the affected call rows `to go: OMM1`/`OMM2` instead of deleting them.

### (b) "Every `OBJ0` row and every `to go:` row has an owner ticket that removes or relabels it"
**Spot-checked 40+ rows. Every one has an owner.**
- **`OBJ0`** (163 rows `to go: OD326`), each mapped to a ticket's removal or relabel list:
  - registry 30 and `SYSCALL_n` 51: ORG4;
  - `THREAD_YIELD`, `INTERRUPT`, `SUSPEND`, `RESUME`: ORG5;
  - `device_interrupt`, `INTERRUPT_ACK`, `INTERRUPT_DELIVER_HERE`: ODV2;
  - `IODOMAIN_*` (6), `VMO_CREATE_DMA_IN`, `VMO_CREATE_PHYSICAL`, `INTERRUPT_CREATE`, `RESOURCE_DTB`: ODV3;
  - 25 memory rows plus `VMO_CREATE`: OMM3;
  - `call_tail_drain`: OMM4;
  - `page_fault_full`: OMM3 relabels it, OLF2 removes it;
  - `idle`: OMM4 relabels it, OLF4 removes it;
  - process rows plus `OBJECT_GET_INFO`: OLF1;
  - `return_tail`, `fp_trap`, `other_exception`, `THREAD_READ_STATE`, `THREAD_WRITE_STATE`: OLF2;
  - `PROCESS_EXIT`, `PROCESS_KILL`, `THREAD_EXIT`: OLF3;
  - `timer_interrupt`: OLF3 relabels it, ODL1 removes it;
  - 12 administrative rows: OLF4;
  - `FUTEX_*` (5): OLF2 and ORG4 relabel them, IPF3 removes them (it says so);
  - `boot`, `other_kernel_thread`, `DEBUG_STAT`: ODL1.
- **The four new paths:**
  - `fp_slow`: OLF2;
  - `thread_end`: OLF3;
  - `object_cleanup`: OLF4;
  - `memory_wait`: OMM2.
- **`AIA` (20) and `IOMMU` (22) `to go`:**
  - the 16 burial pairs: ORG5;
  - `call_tail_drain`: ODV1;
  - `INTERRUPT_ACK`, `OBJECT_WAIT`, `device_interrupt` (`AIA`): ODV2;
  - `IOMMU DEBUG_STAT`, `HART_SET_ONLINE`, `INTERRUPT_DELIVER_HERE`: ODV0 and ODV2 relabel them exception 4.
- **Other classes:** `FRAME` 71, `PALLOC` 65, `VMOSTORE` 64, `HEAP` 67, `KSTACK` 27, `ENTROPY` 3, `TT` 162 and `PI` 39 each go to their MLK or TTB ticket, and the counts match the tickets.

**The claim holds in the sense of ownership.** Three owners delete rows whose takes stay (major 3: `FRAME idle`, `KSTACK idle`, `KSTACK DEBUG_STAT`), and major 1 shows registry rows that ORG4 deletes while their takes remain.

---

## D. File:line claims added by the fix (19 checked, 18 correct)
Correct:
- `user/trap.rs:2258` (`bkl::section(dispatch)`), `:2545-2550` (the `wide_sections` arms and default arm), `:220` (`activate_current_slow`), `:1972` (`syscall`), `:2025` (`fence_restart`);
- `user/mod.rs:170-181` (`current_pid` is 0 after a switch);
- `wake.rs:342` (`bury`), `:398` (`run_deferred_teardowns`);
- `fp.rs:468-475`, `:680-686`;
- arch `trap.rs:642`, `:659`, `:758`, `:816` (`entry_save`), `:850` (`activate_current`), `:836`/`:855-900`, `:866` (`violates(Vmo)`);
- `selftest.rs:485`, `:506`; `vmofam.rs:500`; `kmem.rs:539`;
- `calls.rs:890` (`large_section_asking`), `:1404` (`process_table_call`'s `locked_state`);
- `census.rs:94`/`:104`; `thread.rs:826-827`; `sched_smp.rs:427`.

Wrong: ORG5's `wake.rs:257` for `notify_held` is `:277`.
