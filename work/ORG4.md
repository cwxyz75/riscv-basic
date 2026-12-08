---
id: ORG4
kind: slice
title: "obj0-registry 4: the registry's calls and the hot calls' fall-backs without OBJ0: the call context, the caller's process by its header, the wait protocol prepare-first with no lock, the kernel's own table an HtCell, the debug calls' counters"
area: kernel
horizon: long
complexity: H
change_risk: H
epic: obj0-registry
blocked_by: [ORG3]
refs: [ORG0, OD326, OD276, OD275, PT2, SW1, DC1, L22, KSC2, KSC6, T206, LA3, LA6, LA7, SCHED-SMP-SPEC, docs/records/notes/2026-12-08-obj0-inventory-registry.md, docs/records/notes/2026-12-08-lock-census.md]
---

**What.** With ORG1-ORG3 the registry is reachable by `&Kobjs` with no `OBJ0`. This ticket makes the calls LA3 owns and the full path of the
hot calls run without `bkl::section`, and gives the waits, the kernel's own table (U1) and the debug calls' counters (U18, U19) their homes.

## 1. The registry and the call context

- `Kobjs` is kept for good like `OBJ_SHARED` (`kernel/src/user/mod.rs:77`): `user::objs() -> &'static Kobjs` (a leaked `Arc`, set once by
  `fresh_state`). `UserState::objs` is deleted; legacy sections use `s.objs()` = `ObjsCx { reg: user::objs(), ans: &mut s.ans }` (ORG1).
- **`CallCx`** (new, `kernel/src/user/call.rs`), made in `trap::syscall` (`kernel/src/user/trap.rs:1972`) for one system call, across its retries
  (`dispatch_call`, `fence_restart`, `retry_after_reclaim`, `room_restart`): the caller's `pid` (`user::current_pid`, the hart's `cur_pid` atomic,
  `mod.rs:174`), the attention word's value at entry (`seen`, as `hot::Ctx`), the call's `Answer` (taken from the hart's `cold_ans`, fitted before any
  lock, ORG1 section 3), its `Dying` list (ORG1), `short: bool` (K25) and `room: RoomWait` (U5). `call_end(cx)` (new, `wake.rs`): end the bindings
  of `ans.gone`, pay the dying list to empty (no lock held, a window between slices), deliver `ans`'s wakes, kick the collector if asked or if
  `PRESSURE.moved()`, run `epoch_safe_point` (LA3 O7, below), give the answer back.
- **The caller's process** (pair P19): inside one epoch pin, `proc_head(pid)` (`mod.rs:116`) gives the job, the `AsCell` and the `HtCell`
  (`klock/src/ptab.rs:487`). **P19 is held by the caller being one of the process's threads** (`ProcHead::handles`' contract, `ptab.rs:556`: a process is
  torn down only after its last thread ended), not by `OBJ0`. The table's `HT` is taken from that cell (`HtCell::lock`) for the calls that change it,
  as `TableLocks::of_call_or_mine` decides today; a lookup takes none (OD276).
- **Which calls run without `OBJ0`** (`free_of_obj0(n)`, a match by call number in `trap.rs`, the only routing change): `handle_duplicate`,
  `handle_replace`, `handle_close`, `object_signals`, `object_wait`, `object_set_name`, `object_get_info` (topics other than PROCESS and THREAD),
  `timer_create`, `timer_set`, `timer_cancel`, `timer_take`, `socket_create`, `socket_write`, `socket_read`, `socket_shutdown`, `channel_create`,
  `channel_write`, `channel_read`, `channel_read_txid`, `channel_call`, `event_create`, `event_signal`, `port_create`, `port_bind`, `port_unbind`,
  `port_rearm`, `port_queue`, `port_wait_many`, `memory_pressure_create`, `vmo_create` (not LARGE), `debug_write`, `debug_stat` (the handle check and
  the registry's and collector's selectors). Each runs `dispatch_view(cx, n, a)`: the same `ksys` entry points (`obj_call`, `ledger_call`, `ipc_call`,
  `vmo_call`) over `ObjCtx`/`JobCtx`/`Ctx` whose `objs` is `&Kobjs` plus `&mut cx.ans` and `&mut cx.dying`, with `handles` from the header. Every
  other call keeps `object_call`'s `bkl::section` (other epics move them).
  - `object_get_info`'s PROCESS and THREAD topics read the process body (`live_tids`, the ended threads' CPU total: LA6's state): those two topics keep
    one `bkl::section` for that read until the lifecycle epic. Q-b11 (owner answer 11): the CPU sum may be torn (P18 (c)); this ticket writes the
    sentence into `docs/reference/SYSCALLS.md`'s `object_get_info` entry ("a process's CPU time is the sum of its threads' at slightly different
    moments; each thread's own value is exact").
  - `vmo_create` LARGE and physical keep their LA5/LA6 sections.
- **K25 `short`** (LA3 O2, answered from the code: `note_short` is called only from `ipc::create_room` (`kcore/src/ipc.rs:1488`) and
  `Quota::objects_with` (`:1325`), both full-path; the hot creations (`kcore/src/ipc_hot.rs`) never call either, they fall back with `HotError::Full`
  and the full path starts again with `clear_short`): the flag becomes `Quota::short` (per call) copied to `cx.short`. `Registry::short`,
  `note_short`, `take_short`, `clear_short` are deleted. **P10**'s flag part closed (no sharing).
- **U5 `room_waits`** (`ksys/src/state.rs:134`): `room_decide` (`trap.rs:2432`) and `room_restart` (`:2393`) use `cx.room`; the decision lives as
  long as the call's retry loop, which is the only reader. The map and its `unregister_thread` removal go. `room_restart`'s `killed_now` becomes
  `cx.disturbed()` (attention word moved or `INTERRUPT_FLAGS != 0`), and only then LA6's exact `killed_now` (a section, a disturbed call only).
- **U13 `next_call`**: a static `AtomicU64` (`fetch_add(1, Relaxed)`; call ids need only be unique). **U4 `UThread::call`** is written by
  `call_send` (`ksys/src/wait.rs:1012`) and read only by a debug assertion (`kernel/src/user/waits.rs:925`): delete the field and the assertion; DC1's
  check is the PI graph's own call record (`pi_call_begin`/`pi_donate_for_call`), unchanged.
- **O7, answered from the code:** `epoch_safe_point` (`mod.rs:205`) reads no registry field: it calls `kdomain::reclaim_slots`, whose slot sink is
  `obj_shared().cells().give_free` (the hart's slot cache). It is a per-hart step; it runs in `call_end`, outside any pin, interrupts off.

## 2. Sites A1-A8, B1-B4

- A1 `dispatch`/`dispatch_in` (`trap.rs:2457`, `:2492`): the converted calls as above; `triggers` (ORG3: atomics) and `room_decide` run in the call, no
  section. A2 `object_call`'s notify list (`:2277`): the settle block and the release loops become `call_end`; `reap_closed_job_channels` is ORG1's
  counter-gated scan (U7 is the job tree's, LGS3). A3 as above. A4 `finish_read` (`:510`): `deferred_abort` and `commit_deferred` take the caller's
  `HT` and the end's `OBJ` through the header, no section (P24 held by the end's held state). A5 `process_table_call` (`calls.rs:1394`): the three LA3
  calls through the header; the other calls of that table (LA5's, LA6's) unchanged. A6 `debug_stat_call` and friends (`trap.rs:692-1241`): the handle
  check `debug_of` with a lock-free lookup; selectors 320-334, 345, 351-353 (registry, collector, census) read atomics, no section; every other selector
  keeps its owner's section (allowed: owner answer 9 makes `debug_stat` administrative; the `OBJ0` part goes with the owning epics and the last epic).
  **P26**: selector 327 (`collector_stat`, test kernels) sets the cap by a compare-and-swap loop on `Shared::cap` that refuses a value below
  `live + promised` read in the loop (a); the other check-then-read selectors are tolerated (c).
  A7 `debug_write` (`:3032-3061`): the check lock-free; `tally_verdicts` adds to two static `AtomicU32` (U18 `pass`, U19 `fail`; `Relaxed`, read by G3 at
  the end of the suite); P25 closed. A8 `settle_handle_table` (`lifecycle.rs:899`): the header's `HtCell`, the growth settled under its `HT`.
- B1 `finish_full` (`hot.rs:365`): `Answer::gone` and `Answer::release` go to `call_end` (ORG1); no section. B2-B4 (`waits.rs`): `signals_now`,
  `register_wait_kind`, `port_obj_of`, `touch_port_obj`, `port_block`, `port_may_wait`, `in_process*` for these calls run on the header and the view;
  `admit_caller` is ORG2's lock-free admission; `call_reply`'s `ready` and take use the header, `HT`, `AS` (`AsLocks` from the header's cell); P20 held
  by `HT`.

## 3. The wait protocol (site B5, `kernel/src/thread.rs:2350`; pair P13; shared with LA6 B7b)

`wait_deadline_registered(ready, register, deadline)` becomes, for a caller that holds no `OBJ0` (asserted):

1. Outside the window, interrupts on: `suspend_blocks()` and `cow_sync()` (LA6's and LA5's; each one atomic load when nothing is pending, and may block or
   take its owner's locks here, never inside the window).
2. `irq::off`: `sched().prepare_block_on(hart())` **first**.
3. `ready()`; if true: `cancel_block_on`, return true. Then the deadline: if passed, `cancel_block_on`, return false.
4. `register()` (one take of the object's `OBJ`, which re-checks the predicate under the list's lock): `Met` cancels and loops (the `MET_RUN` back-off to
   a 1 ms poll stays); `Poll` sleeps at most 1 ms; `Yes` sleeps to the deadline.
5. `sleep_until_on(hart(), until)`; `reschedule()` if it says so (no `OBJ0` to let go). Loop from 1.

**The closures' contract** (stated in the function's doc comment): they run with interrupts off and the thread prepared; they take no `OBJ0`, reach no
switch point (no `bkl::section`, no `irq::window`, no sleep) and may take per-instance locks (`OBJ`, `PORTQ`, `HT`, `AS`) and allocate (the call map's
entry: on failure `Registered::Poll`). **The thread's own flags** are not read under a lock: `ready` returns true when `cx.disturbed()` (the
process's attention word moved since the call's entry, or `INTERRUPT_FLAGS != 0`: `hot.rs:133`'s test); the caller then makes the exact check
(`killed_now`, `interrupted_now`, LA6's, `lifecycle.rs:936`, `:870`) after the wait returns, outside the window. A kill or an interrupt marks, then bumps
the word or the flag count, then wakes by id (KSC2; `sync_interrupts`, `lifecycle.rs:1020`, stores before the section's wakes): with the thread prepared
first, that wake is never lost (SCHED-SMP-SPEC 3.7). **P13**: closed (b).

A caller that holds `OBJ0` (LA5's `pager_wait`, `fence::wait`, LA6's `lifecycle.rs` waits, through `wait_deadline_private`) calls
`wait_deadline_registered_held`, today's body renamed, unchanged; the memory and lifecycle epics move those callers to the new function and delete it.
This ticket converts `object_wait`, `port_block`, `call_reply` and `KernelEnd::wait_readable` (E7).

## 4. The kernel's own table (U1; sites E1-E15; LA3 O8)

- `UserState::ktable` becomes an **`HtCell` of instance 0** of class `HT` (pid 0 is never a process: `current_pid` reads 0 as none, `mod.rs:180`),
  kept for good like `OBJ_SHARED` (`user::ktable()`). **O8, answered:** the kernel's table needs the epoch-published slot cells the `HtCell` brings,
  because its handles are **looked up with no lock** on steady-state paths: a pager's request writes (`ksys/src/pager.rs:447`, `:533`, `:859`: per page a
  pager must supply), `channel_peer_closed` checks, exception deliveries. Inserts, removes and replaces take `HT` 0: pager create and death, the
  exception rooms' refills (exceptions are administrative, owner answer 2), job and process exception channels (administrative), kernel-launched
  processes' bootstrap ends and object holds (`loader.rs:155`, `:230`; teardown `lifecycle.rs:382-393`, only for a process the kernel started), boot, the
  serial bridge, the timer probes. A user process's own create, start and exit take no `HT` 0 (their `kernel_end` and kernel hold are `None`).
- Two tables at once (a handle moved between the kernel's and a process's, e.g. `pager_user_end`, `ksys/src/pager.rs:109`): `HT` 0 first, then the
  process's (ascending id: the order's rule for two `HT`s). Never `HT` 0 under `OBJ`.
- E1-E15 (`kernel/src/user/kobjects.rs`): each runs over `user::objs()`, `user::ktable()` and a call answer of its own (a kernel thread's
  `Answer`, fitted), with `HT` 0 for inserts and removes; E7 `wait_readable` uses section 3's protocol. The collector's roots read `HT` 0 (ORG3).
- `ksys` functions that take `ktable: &mut HandleTable` take the `HtCell` and lock it for their insert/remove (as process tables are taken).

## 5. Group G, not done here

G1-G12 and the boot self-tests (`smp_tests.rs`, `user_tests.rs`, `selftest.rs`, `sched_tests.rs`) keep `locked_state`/`with_state` over the remaining
`UserState`; their registry reads go through `user::objs()`. Listed for the last epic in ORG0.

**Locks.** No new class. `HT` gains instance 0 (the kernel's table; per-instance class, two at once ascending, not on the allow-list). The wait protocol
takes per-instance locks inside `irq::off` as the hot waits already do. Nothing new in IRQ context.

**Allow-list rows removed** (`OBJ0`, by path; each confirmed absent in the PR's gate census): `HANDLE_DUPLICATE`, `HANDLE_REPLACE`, `OBJECT_SIGNALS`,
`OBJECT_SET_NAME`, `TIMER_CANCEL`, `TIMER_TAKE`, `TIMER_CREATE`, `TIMER_SET`, `SOCKET_CREATE`, `SOCKET_WRITE`, `SOCKET_READ`, `SOCKET_SHUTDOWN`,
`CHANNEL_CREATE`, `CHANNEL_WRITE`, `CHANNEL_READ`, `CHANNEL_READ_TXID`, `EVENT_CREATE`, `EVENT_SIGNAL`, `PORT_CREATE`, `PORT_BIND`, `PORT_UNBIND`,
`PORT_REARM`, `PORT_QUEUE`, `MEMORY_PRESSURE_CREATE`, `DEBUG_WRITE`, `collector` (ORG3): **26 rows**. Re-labelled, not removed (a take remains that
belongs to another epic's state): `HANDLE_CLOSE` (the cleanup arms of an exception, pager, interrupt or domain's last close: `to go: devices` /
`memory` / `lifecycle` epic by arm), `OBJECT_WAIT`, `PORT_WAIT_MANY`, `CHANNEL_CALL` (a disturbed wait's exact check: `to go: lifecycle`),
`OBJECT_GET_INFO` (PROCESS and THREAD topics: `to go: lifecycle`), `VMO_CREATE` (LARGE: `to go: lifecycle`), `DEBUG_STAT` (other areas' selectors: `to go:
last epic`). If the gate census shows one of the 26 still taking `OBJ0`, the PR is not done.

**Requirements from other epics (fix plan, 2026-12-08).** Collected from the planners' cross-epic notes; each is part of this ticket.
- **What later epics use from here** (state each as an interface in the PR): the typed resolvers over `&dyn SlotCells<KObj>` and the `ipc_hot` creation pattern (OMM3 adds `pager_object_create` and `swap_object_create` beside `vmo_object_create`); the kernel table as `HtCell` 0 with an accessor that takes no `OBJ0` (OMM1's pager create and destroy, ODV3); `notify`'s cleanup off `OBJ0`; `object_call`'s one `OBJ0` section gone (OLF4's `job_create`, `job_set_limits` and `system_set_placement` rows need it).
- **The wait protocol** (`wait_deadline_registered`) must let `suspend_blocks` take the waiting thread's own `THREAD` and sleep there (OLF4), and is what `park_while_stopped` uses. `pager_wait` and `fence::wait` stay on `wait_deadline_registered_held` until the memory epic (OMM1, OMM2) moves them; the lifecycle epic moves `lifecycle.rs`'s callers; ODL2 deletes `_held` with `bkl`.
- **ORG3 relies on** the teardown dropping a process body (and its `HtCell`) only after the grace period it already waits for the address space (PT2). OLF3 keeps that order.

**Acceptance, written first.**
- Suite `registry_calls_take_no_global_lock` (`init/src/bin/suite.rs`, beside `lock_census_counts_by_path`): with `debug_stat` 351 read before and after,
  100 rounds on two harts of `handle_duplicate`, `handle_replace`, `object_signals`, `object_set_name`, `object_get_info` (HANDLE_BASIC topic), a
  `port_bind`/`port_rearm`/`port_unbind` triple, `socket_create` with a close, `timer_create` / `timer_set` (CPU clock) / `timer_cancel` / `timer_take`,
  `memory_pressure_create`, an `object_wait` that blocks and is woken, a `channel_call` that falls back (a reply bigger than the hot limit), and
  `debug_stat` 325: the `OBJ0` cell of each of those paths does not rise. Fails today on every one. Negative control: one converted call routed back
  through `object_call`'s section (a feature `fault-registry-section`) fails it.
- The existing `lock_census_counts_by_path` asserts `handle_duplicate` takes `OBJ0` at least 50 times: change it to assert it takes none and that
  `handle_close`'s entries rise (its purpose, the tag at the right place, is kept; the negative control stays).
- Host, `kcore/tests/park_concurrency.rs` extended with the wait protocol (loom): a waiter prepares, reads an atomic predicate and registers, while a
  mutator sets it and wakes by id; no lost wake. Negative control: read before prepare (today's order without the lock).
- Suite: the wait, `channel_call`, kill-during-wait, `thread_interrupt`, pager, exception and serial-bridge tests stay green; `wait-audit` debug boot green.
- `docs/reference/INVARIANTS.md` (lock order: `HT` instance 0, `CPUTIMERS` once approved) and `SYSCALLS.md` (`object_get_info`'s sentence) changed in
  place, in this PR.

**Review.** **Fable**, in this PR. **PR.** One PR into `epic/obj0-registry`; the epic gate (smoke) after it.
