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
refs: [ORG0, ORG5, ODV1, TTB1, TTB3, OD326, OD276, OD275, OD337, PT2, SW1, DC1, L22, KSC2, KSC6, T206, LA3, LA6, LA7, SCHED-SMP-SPEC, docs/records/notes/2026-12-08-obj0-inventory-registry.md, docs/records/notes/2026-12-08-lock-census.md]
---

**What.** With ORG1-ORG3 the registry is reachable by `&Kobjs` with no `OBJ0`. This ticket makes the calls LA3 owns and the full path of the
hot calls run without `bkl::section`, and gives the waits, the kernel's own table (U1) and the debug calls' counters (U18, U19) their homes.

## 1. The registry and the call context

- `Kobjs` is kept for good like `OBJ_SHARED` (`kernel/src/user/mod.rs:77`): `user::objs() -> &'static Kobjs` (a leaked `Arc`, set once by
  `fresh_state`). `UserState::objs` is deleted; legacy sections use `s.objs()` = `ObjsCx { reg: user::objs(), ans: &mut s.ans }` (ORG1).
- **`CallCx`** (new, `kernel/src/user/call.rs`), made in `trap::syscall` (`kernel/src/user/trap.rs:1972`) for one system call, across its retries
  (`dispatch_call`, `fence_restart`, `retry_after_reclaim`, `room_restart`): the caller's `pid` from **`user::own_pid()`** (TTB1: the thread's own record
  through `PerHart::running_rec`, no lock and never 0 for a user thread; not `current_pid`, the hart's `cur_pid`, which is 0 after the thread was
  switched during the call, `mod.rs:170-181`, review B2), the caller's `AsCell` and `HtCell` and job from `proc_head(pid)` (below), the attention word's
  value at entry (`seen`, as `hot::Ctx`), the call's `Answer` (taken from the hart's `cold_ans`, fitted before any lock, ORG1 section 3), its `Dying` list
  (ORG1), `short: bool` (K25) and `room: RoomWait` (U5). `call_end(cx)` (new, `wake.rs`): end the bindings of `ans.gone`, pay the dying list to empty (no
  lock held, a window between slices; a `StepOut::dead_peer` is passed on as ORG1 says), deliver `ans`'s wakes, `deferred::kick_owed()` (ODV1 1.2), kick
  the collector if asked or if `PRESSURE.moved()`, run `epoch_safe_point` (LA3 O7, below), give the answer back. **This is the plan's one "caller with no
  `OBJ0`" (review M8)**, and **there is one `CallCx` per system call** (it owns the hart's `cold_ans` for the call): `trap::syscall` makes it and
  `dispatch_call` passes `&mut CallCx` to every route a call takes, `object_call` (and `dispatch_view`), `direct_call`, `syscall_special`'s
  `device_domain_call` and `process_call`, so no route makes a second one (re-review minor 3). ODV2 and ODV3 (the device calls, through
  `device_domain_call` and `dispatch_view`) and OMM3 (the memory calls, through `process_call` and `direct_call`, where `syscall_special` routes them)
  use the `CallCx` they are passed, adding fields to it where they need them (OMM3: the `AsCell` share of a target), and build no caller context of
  their own.
- **The thread's own copy sync with no `OBJ0`** (re-review major 1). `cow_sync`'s `copy_sync` (`kernel/src/user/calls.rs:1544`) runs at the tail of every
  full and hot call, in `thread::block` and in every wait loop (`wait_prepared`'s step 1), and its `copy_section` (`:1616`, `:1627`, `:1641`, defined at
  `:1680`) is `any_state`: an `OBJ0` take on whatever call owes a sync (a copy that made a page visible in a VMO other mappings reach, MM8). It is the
  thread's own work (LOCK-ALLOW's note: it "stays on the call's path"), so it is not moved to a census path; **this ticket converts it**, rather than
  relabelling every call that may owe a sync, because the conversion is small and the set of such calls is every call that writes user memory:
  `copy_section` becomes `mem_section`, a section over `ksys::MemCtx { spaces: AsLocks::none(), me: own_pid(), mem: Session::local(), machine }` with
  no `objs` and no `procs` (built here; OMM3 reuses it for the other memory-only sections, OMM3 section 2), and `ksys::walks::copy_next_in`,
  `walk_next_in` and `walk_end_in` take a `MemCtx` (their other callers, the range walks, build one from their `PCtx` until OMM3). What it reads is
  the thread's own owed list (per hart), the family under its `VMO` and the visited spaces under their `AS` (`visit_section`, already without an object
  lock). `copy_sync_point`'s `bkl::released` branch stays for callers that still hold `OBJ0`.
- **A process's end, readable with no lock** (moved here from OMM1 so that this ticket's exact kill check takes no lock; review B2, minor 4):
  `klock::aslock::AsCell` (`klock/src/aslock.rs:134`) gains the two words OLF1's table names, with OLF1's encoding, so the plan publishes a process's end
  once: `killed: AtomicU64` and `exit_code: AtomicU64` (0 none; else bit 63 set and the code in the low 32 bits; reset by `arm`, which reuses pooled
  cells). Written with `compare_exchange(0, ..)` (the first code wins, as `get_or_insert` does) **in the same sections that set the `Process` fields,
  before the attention bump**: `kernel/src/user/wake.rs:508` (`exit_code`), `:523` (`killed`), `kernel/src/user/lifecycle.rs:827`, `:833`
  (`exit_code`), `:850` (`killed`). Read with `Acquire`; `AsCell::ending() -> u32` is a derived read (bit 0: `killed != 0`, bit 1: `exit_code != 0`),
  used by OMM1 to OMM4. `Process::killed` and `exit_code` stay (LA6's) and agree with them; OLF1 makes the cell's words the only copy and deletes the
  `Process` fields. `lifecycle::killed_now() -> Option<i32>` becomes a read of the own cell's `killed` (the own record's binding, TTB1): no lock, so its
  callers' `bkl::section(killed_now)` wrappers go where this ticket touches them (`room_restart`, the waits) and in OMM3 (`fence_restart`).
- **Which calls run without `OBJ0`** (`free_of_obj0(n)`, a match by call number in `trap.rs`, the only routing change): **every number that is not a
  call** (the default arm of `wide_sections`, `trap.rs:2550`: it answers `BadSyscall` from `dispatch_view` with no section; the 51 `SYSCALL_n` rows leave),
  `handle_duplicate`,
  `handle_replace`, `handle_close`, `object_signals`, `object_wait`, `object_set_name`, `object_get_info` (topics other than PROCESS and THREAD),
  `timer_create`, `timer_set`, `timer_cancel`, `timer_take`, `socket_create`, `socket_write`, `socket_read`, `socket_shutdown`, `channel_create`,
  `channel_write`, `channel_read`, `channel_read_txid`, `channel_call`, `event_create`, `event_signal`, `port_create`, `port_bind`, `port_unbind`,
  `port_rearm`, `port_queue`, `port_wait_many`, `memory_pressure_create`, `vmo_create` (not LARGE), `debug_write`, `debug_stat` (the handle check and
  the registry's and collector's selectors). Each runs `dispatch_view(cx, n, a)`: the same `ksys` entry points (`obj_call`, `ledger_call`, `ipc_call`,
  `vmo_call`) over `ObjCtx`/`JobCtx`/`Ctx` whose `objs` is `&Kobjs` plus `&mut cx.ans` and `&mut cx.dying`, with `handles` from the header. Every
  other call keeps its section until the ticket named here takes it out (review M1; each ticket adds its calls to `free_of_obj0`, or, for a call
  `syscall_special` or `direct_call` routes, removes the section in its own function):
  - `object_call`'s `bkl::section` (`trap.rs:2258`) still serves: `interrupt_ack` and `interrupt_deliver_here` on a wired source (ODV2);
    `interrupt_create`, `resource_dtb`, `vmo_create_physical` (ODV3); `pager_create_vmo`, `job_set_nonpaged` (OMM3); `job_create`,
    `job_set_limits`, `system_set_placement` (OLF4, the last: **OLF4 deletes `object_call`'s section, `dispatch` and `dispatch_in`**).
  - `process_table_call`'s `locked_state` (`calls.rs:1404`): this ticket takes out `memory_pressure_create`, `object_set_name` and `object_get_info`'s
    other topics; OMM3 `resource_swap`, `process_sync_icache`, `vmo_create_child` and `process_map`'s small path (`calls.rs:982`,
    `Attempt::Small`); **OLF1** `process_self`, `process_clone_handles` and
    `object_get_info`'s PROCESS and THREAD topics, the last: OLF1 deletes the section.
  - Every other `process_call` arm (`calls.rs:18-70`) has its own section and is its area ticket's (OMM3, OLF1 to OLF4, TTB3).
  - `object_get_info`'s PROCESS and THREAD topics read the process body (`live_tids`, the ended threads' CPU total: LA6's state): those two topics keep
    one `bkl::section` for that read until the lifecycle epic. Q-b11 (owner answer 11): the CPU sum may be torn (P18 (c)); this ticket writes the
    sentence into `docs/reference/SYSCALLS.md`'s `object_get_info` entry ("a process's CPU time is the sum of its threads' at slightly different
    moments; each thread's own value is exact").
  - `vmo_create` LARGE (`syscall_special`, `large_section_asking`, `calls.rs:890`) keeps its section: OMM3's. `vmo_create_physical`: ODV3's.
- **K25 `short`** (LA3 O2, answered from the code: `note_short` is called only from `ipc::create_room` (`kcore/src/ipc.rs:1488`) and
  `Quota::objects_with` (`:1325`), both full-path; the hot creations (`kcore/src/ipc_hot.rs`) never call either, they fall back with `HotError::Full`
  and the full path starts again with `clear_short`): the flag becomes `Quota::short` (per call) copied to `cx.short`. `Registry::short`,
  `note_short`, `take_short`, `clear_short` are deleted. **P10**'s flag part closed (no sharing).
- **U5 `room_waits`** (`ksys/src/state.rs:134`): `room_decide` (`trap.rs:2432`) and `room_restart` (`:2393`) use `cx.room`; the decision lives as
  long as the call's retry loop, which is the only reader. The map and its `unregister_thread` removal go. `room_restart`'s
  `bkl::section(killed_now)` becomes the lock-free `killed_now()` (above): exact, no section.
- **U13 `next_call`**: a static `AtomicU64` (`fetch_add(1, Relaxed)`; call ids need only be unique). **U4 `UThread::call`** was deleted by TTB3
  (write-only; its owner for the deletion, since TTB3 moved the thread records first).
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

`wait_deadline_registered(ready, register, deadline)` becomes ODV1's `thread::wait_prepared(ready, register, deadline)` (ODV1 1.5: suspend stop and copy
sync outside the window; prepare first; `ready`; `register`; sleep), for a caller that holds no `OBJ0` (asserted). No second sleep primitive is built.

**`ready` reads the exact facts, with no lock and no heuristic** (review B2):
- the object's predicate (the caller's closure: an `OBJ` take, or an atomic);
- **killed**: the caller's own cell's `killed` word (above), exact;
- **interrupted** (only for a wait a `thread_interrupt` ends): the thread's own interrupt flag in its record (TTB3: an atomic reached through
  `running_rec`), exact; nothing machine-wide (`INTERRUPT_FLAGS` was deleted by TTB3);
- the deadline.

So a return of the wait is either the predicate, a kill, an interrupt or the deadline, and the caller acts on it at once; there is no "disturbed" return to
re-check. **The bound on retries**: the loop runs again only after a wake by id that found none of the four true (a spurious wake, or a predicate that
changed back), and each such round is caused by another thread's wake; nothing makes it run without one. The attention word (`seen`) is not read by the
wait. Where `cx.disturbed()` is still used (the hot path's choice to fall back to the full path, `hot.rs:133`), a disturbed result that the exact check answers with "nothing" stores the attention word read for that check in `cx.seen`, so the same bump never
disturbs the call twice; each further disturbance needs a new bump, which is a kill, stop, suspend or resume of the process made by another call.

A kill or an interrupt marks (the `killed` word, the flag), then bumps the attention word, then wakes by id (KSC2) after its locks; with the waiter prepared
first, that wake is never lost (SCHED-SMP-SPEC 3.7). **P13**: closed (b).

A caller that holds `OBJ0` (LA5's `pager_wait`, `fence::wait`, LA6's `lifecycle.rs` waits, through `wait_deadline_private`) calls
`wait_deadline_registered_held`, today's body renamed, unchanged; OMM1 and OMM2 move the memory waits to `wait_prepared`, the lifecycle epic its own, and
ODL2 deletes `_held` with `bkl`. This ticket converts `object_wait`, `port_block`, `call_reply` and `KernelEnd::wait_readable` (E7).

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

**Allow-list rows removed** (`OBJ0`, by path; each confirmed absent in the PR's gate census, with ORG5's `census_noise()` in the test's window):
`HANDLE_DUPLICATE`, `HANDLE_REPLACE`, `HANDLE_CLOSE` (its cleanup arms run under ORG5's `object_cleanup`), `OBJECT_SIGNALS`, `OBJECT_SET_NAME`,
`OBJECT_WAIT`, `TIMER_CANCEL`, `TIMER_TAKE`, `TIMER_CREATE`, `TIMER_SET`, `SOCKET_CREATE`, `SOCKET_SHUTDOWN`, `CHANNEL_CREATE`, `EVENT_CREATE`,
`EVENT_SIGNAL`, `PORT_CREATE`, `PORT_BIND`, `PORT_UNBIND`, `PORT_REARM`, `MEMORY_PRESSURE_CREATE`, `collector` (ORG3): **20 rows**, and the **51
`SYSCALL_n` rows** (71 in all). The exact kill and interrupt checks take no lock (section 3), `suspend_blocks` is lock-free since TTB3 and `copy_sync`
since this ticket, so the wait rows go here. Re-labelled, not removed (a take remains that belongs to another ticket's state):
- **The calls that copy to or from user memory**, `to go: OMM2` (re-review major 1, C (a)): `CHANNEL_WRITE`, `CHANNEL_READ`, `CHANNEL_READ_TXID`,
  `CHANNEL_CALL`, `SOCKET_WRITE`, `SOCKET_READ`, `PORT_QUEUE`, `PORT_WAIT_MANY`, `DEBUG_WRITE`, `OBJECT_SET_NAME` (10). Their own copy may touch a page
  a pager has not supplied or a walk's fence holds, and the call then waits for it in its own path (`pager_after_call` and `pager_wait`, OMM1;
  `fence_restart` and `fence::wait`, OMM2), under `OBJ0` until those tickets. That is the call's own wait, not shared work, so it stays on the call's
  path and the row stays until OMM2 (the later of the two) removes it. This ticket's suite test still asserts zero `OBJ0` on them with buffers that no
  pager or walk holds, so the call's own sections are checked here.
- `VMO_CREATE` -> `to go: OMM3` (LARGE), `OBJECT_GET_INFO` -> `to go: OLF1` (PROCESS and THREAD
topics), `DEBUG_STAT` -> `to go: ODL1` (other areas' selectors), `FUTEX_WAKE` -> `to go: IPF3` (the SHARED key), and each row of a call named in section 1's
list of remaining sections -> `to go:` the ticket named there. If the gate census shows one of the 71 still taking `OBJ0`, the PR is not done.

**Requirements from other epics (fix plan, 2026-12-08).** Collected from the planners' cross-epic notes; each is part of this ticket.
- **What later epics use from here** (state each as an interface in the PR): `CallCx`, `dispatch_view`, `free_of_obj0` and `call_end` (ODV2, ODV3, OMM3,
  OLF1 to OLF4 add their calls to it); the typed resolvers over `&dyn SlotCells<KObj>` and the `ipc_hot` creation pattern (OMM3 adds
  `pager_object_create` and `swap_object_create` beside `vmo_object_create`); the kernel table as `HtCell` 0 with an accessor that takes no `OBJ0`
  (OMM1's pager create and destroy, ODV3); `AsCell::killed`, `exit_code`, `ending()` and the lock-free `killed_now` (OMM1, OMM3, OMM4, OLF1); `notify`'s cleanup off `OBJ0`.
  `object_call`'s section stays for the arms listed in section 1, and OLF4 deletes it.
- **The wait protocol** (`wait_prepared`) must let `suspend_blocks` take the waiting thread's own `THREAD` and sleep there (OLF4), and is what `park_while_stopped` uses. `pager_wait` and `fence::wait` stay on `wait_deadline_registered_held` until the memory epic (OMM1, OMM2) moves them; the lifecycle epic moves `lifecycle.rs`'s callers; ODL2 deletes `_held` with `bkl`.
- **ORG3 relies on** the teardown dropping a process body (and its `HtCell`) only after the grace period it already waits for the address space (PT2). OLF3 keeps that order.

**Acceptance, written first.**
- Suite `registry_calls_take_no_global_lock` (`init/src/bin/suite.rs`, beside `lock_census_counts_by_path`): with `debug_stat` 351 read before and after,
  ORG5's `census_noise()` running on another hart meanwhile,
  100 rounds on two harts of `handle_duplicate`, `handle_replace`, `object_signals`, `object_set_name`, `object_get_info` (HANDLE_BASIC topic), a
  `port_bind`/`port_rearm`/`port_unbind` triple, `socket_create` with a close, `timer_create` / `timer_set` (CPU clock) / `timer_cancel` / `timer_take`,
  `memory_pressure_create`, an `object_wait` that blocks and is woken, a `channel_call` that falls back (a reply bigger than the hot limit), and
  `debug_stat` 325, an unassigned number (`SYSCALL_2`), and a `handle_close` of the last handle of a pager's channel end: the `OBJ0` cell of each of
  those paths does not rise. Fails today on every one. Negative control: one converted call routed back
  through `object_call`'s section (a feature `fault-registry-section`) fails it.
- The existing `lock_census_counts_by_path` asserts `handle_duplicate` takes `OBJ0` at least 50 times: change it to assert it takes none and that
  `handle_close`'s entries rise (its purpose, the tag at the right place, is kept; the negative control stays).
- Host, `kcore/tests/park_concurrency.rs` extended with the wait protocol (loom): a waiter prepares, reads an atomic predicate and registers, while a
  mutator sets it and wakes by id; no lost wake. Negative control: read before prepare (today's order without the lock). A second case (review B2 (d)):
  **another** thread's interrupt flag is set and the attention word bumped while the waiter waits for its predicate: the waiter sleeps (the model
  counts its loop rounds: at most one per wake by id). Negative control: `ready` returning true on a machine-wide interrupt count or a moved attention
  word with no refresh of `seen` (the model's round count passes its bound: the spin).
- Host: `ksys/tests` walk tests (the copy log's, `copy_next_in`, `walk_next_in`, `walk_end_in`) run over a `MemCtx` with no `objs` and no `procs`,
  with unchanged results.
- Host test `klock/tests/aslock.rs` (moved here from OMM1): `killed` and `exit_code` reset by `arm`; the first code wins; set-then-bump order (a
  reader that sees the new attention value sees the word; negative control: bump first, the model's `fault-attention-bump-first` pattern).
- Suite: the wait, `channel_call`, kill-during-wait, `thread_interrupt`, pager, exception and serial-bridge tests stay green; `wait-audit` debug boot green.
- `docs/reference/INVARIANTS.md` (lock order: `HT` instance 0; `CPUTIMERS` is ORG2's, approved in amendment (i)) and `SYSCALLS.md` (`object_get_info`'s
  sentence) changed in place, in this PR.

**Review.** **Fable**, in this PR. **PR.** One PR into `epic/obj0-registry`; the epic gate (smoke) after it.
