---
id: TTB3
kind: slice
title: "thread-tables 3: the user thread records (UserState::threads) into the thread table; a per-thread lock THREAD; the three global counts and mirrors deleted"
area: sched
horizon: long
complexity: H
change_risk: H
epic: thread-tables
blocked_by: [TTB1]
refs: [TTB0, TTB1, ORG5, OD326, OD315, OD335, OD337, LA6, LA7, EX1, EX2, KT9, KT13, K6, PK1, SCHED-SMP-SPEC, docs/records/notes/2026-12-08-obj0-inventory-lifecycle.md, docs/prompts/lock-audit.md]
---

**What.** OD326 (3) and D3 of 2026-12-07: `UserState::threads` (`FMap<Tid, UThread>`, `ksys/src/state.rs:160`, struct at line 33) leaves
`OBJ0`. Each user thread's part moves into the thread's record in TTB1's table, under a new per-thread lock or an atomic per field. The global
counts and their lock-free mirrors (`n_suspended`/`SUSPEND_STATES`, `n_interrupts`/`INTERRUPT_FLAGS`, `n_pending_regs`/`PENDING_REGS`,
`lifecycle.rs` statics) are deleted. LA6 sections 2.2, 5.2 and 5.8. What this slice does **not** do: the process side of registration
(`P.live_tids`, `P.stacks`: OLF1), the thread start (`U.starts`, `take_start`: OLF3), the FP records (OLF2), strict SUSPENDED (OLF4). Those stay under
`OBJ0` until the `obj0-lifecycle` epic.

**It runs before the `OBJ0` area epics** (OD337 (1)). `OBJ0` is still taken by most calls and by the paths that read `UThread` today; each of those
readers now finds the record by `ttab::get` under a pin and takes its `THREAD` inside its `OBJ0` section (`OBJ0` before `THREAD`: legal). This slice
therefore also builds, for the area epics after it, **the per-thread interrupt flag** (ORG4's wait, OMM1's pager waits, OMM2, OMM3 and ORG4's room
checks read it) and **moves the fence fields out of `UThread`** (OMM2 deletes them later).

**The new lock class `THREAD`** (SCHED-SMP-SPEC amendment 2026-12-08 (i), approved, OD335): one instance per user thread (the thread id is the
instance), embedded in its `ThreadRec`; **after `HT` and before `AIA`** in the order (`OBJ0`, `COLLECTOR`, `HT`, `PROC`, `THREAD`, `AIA`, `OBJ`; `PROC`
comes with OLF1). Never two (no operation acts on two threads' user state at once: `cover` and the walks take one, let go, take the next). **Not taken in
IRQ context**, with one exception that amendment (l) (OD337 (3)) allows and OLF2 uses: the FP and vector slow save of the interrupted thread's own record
at a timer or device interrupt from user mode. Under it a caller may take: the thread object's `OBJ` (raising or lowering SUSPENDED, `ksys::thread_suspend`, `thread_at_return`,
`suspend_blocks`), the job's ledger lock or atomics (LGS3), `RQ` (`is_blocked`), `HEAP` (a `FBox` freed), and nothing that is before it (`HT`:
see the exception room below). Taken by:

| Path | Mode | Takes per call or event |
|---|---|---|
| `thread_suspend`, `thread_resume` (A7) | the target's | 1 |
| `thread_read_state`, `thread_write_state` (A8) | the target's | 1 (the user buffer is copied before or after, with `THREAD` let go) |
| `park_while_stopped` (C7) | the thread's own | 2 or 3 per slow return that parks (raise, `parked` set, `parked` cleared) |
| `suspend_blocks` (C6) | the thread's own | 1, only when its own `stop_owed` flag is set |
| `apply_pending_regs` (F2) | the thread's own | 1, only when its own `regs_owed` flag is set |
| `raise_fault` (F3) | the thread's own | 1 |
| `exception_resume`, `act_on_resolution`, the channel calls' `cover` (A11) | the target's; one per covered thread | 1; n |
| `leave` (A16) | the thread's own | 1 |
| stall and dump reports (H2) | try-lock, skip on failure | diagnostics |

**The record's user part** (`ThreadRec::user: Option<FBox<UserPart>>`, made by the spawner, `None` for a kernel thread):

| `UThread` field | Becomes | Readers, writers |
|---|---|---|
| `pid` | plain, immutable | `pid_of` everywhere: an epoch lookup of the record, no lock |
| `obj` | under `THREAD` (it is not immutable: `ksys/src/exception.rs:719` clears it, a room install makes one for a thread that had none) | A7, F3, leave |
| `call` | **deleted** (this ticket is its one owner: review minor 3). It is write-only: `call_send` (`ksys/src/wait.rs:1012`) writes it and a debug assertion (`kernel/src/user/waits.rs:925`) is its only reader; the assertion goes with it. DC1's check is the donation graph's own call record (`pi_call_begin`/`pi_donate_for_call`), unchanged. ORG4 does not touch it |
| `sched_flags` | `AtomicU8`, `Relaxed` | `thread_set_sched` writes, `sched_of` reads |
| `suspend` (`kcore::suspend::Suspend`), `parked`, `exc_pending`, `initial_regs`, `pending_regs`, `exc_room` | under `THREAD` | as the table above |
| `interrupt` | **`AtomicBool` in the user part**, built here (OMM1 no longer builds `KThread::interrupt`): set with `store(true, Release)` by `thread_interrupt` and the channel-call paths, then a wake by id; taken by the thread with `swap(false, Acquire)`. API in `kernel/src/thread.rs`: `interrupt_pending_own()` and `take_interrupt_own()` (the own record through `running_rec`: no lookup, no lock), `set_interrupt(tid, on) -> bool` (another thread's record by `ttab::get` under a pin: no `TT`, no `THREAD`). Every use site of `UThread::interrupt` and of the count changes (`ksys/src/state.rs:643`, `:647`, `:752`, `:813` to `:828`; `ksys/src/wait.rs:979` to `:984`, `:1243` to `:1251`, which get a `&dyn Fn(Tid, bool) -> bool`; `kernel/src/user/mod.rs:697`, `:705`; `waits.rs:956`; `lifecycle.rs:871`, `:875`, `:880` to `:885`, `:928`; `calls.rs:2043`) | the waits' `interrupted_now`/`take_interrupt` read the **own** record; ORG4's wait `ready`, OMM1's pager waits and the quiet futex sleep read it |
| `cleaning` | under `THREAD` until OLF3 deletes it | `begin_cleaning`, `is_cleaning` |
| `fence`, `fence_woken`, `fence_prev`, `fence_next`, `fence_lent` | **moved out of the record, unchanged, into `UserState::fence_links: FMap<Tid, FenceLink>`, still under `OBJ0`**: `ksys/src/fence.rs` links sleepers through other threads' entries (`fence_prev`/`fence_next`, `fence.rs:68-146`), which under `THREAD` would need two thread locks at once. The entry is made by `register_thread` (inside its `OBJ0` section, so a fence join allocates nothing, as today) and removed by `leave`. `ksys::fence`'s functions take `&mut FMap<Tid, FenceLink>` in place of the thread map. OMM2 deletes the map (the sleepers become nodes on their own stacks in the family) | `ksys::fence` under `OBJ0`, until OMM2 |

Two flags are added, written under `THREAD` with `Release` whenever the field they mirror changes, and read with no lock **by the thread itself only**
(through `PerHart::running_rec`, TTB1): `stop_owed` (`suspend.is_some()`) and `regs_owed` (`pending_regs.is_some()`). They replace the global mirrors:
- `SUSPEND_STATES` readers (`suspend_blocks`'s fast check, `futex_wait_quiet`, `quiet_sleep`'s `ready`, `park_while_stopped`) read the own `stop_owed`;
- `PENDING_REGS` (read by `activate_quick` first, `user/trap.rs:199`, so today **one pending write sends every thread's return the slow way**) is
  replaced by the own `regs_owed`;
- `INTERRUPT_FLAGS`'s readers (the quiet futex sleep's `ready`, and `hot.rs:133`'s fall-back test) read the own `interrupt`. `thread_interrupt` stores the flag, then wakes the
  thread (`wake_id`, after the store): the sleeper prepared before it looked (PK1), so it either sees the flag or is woken. **P17 is closed**: there
  is no count to reorder.
The counts `U.n_suspended`, `U.n_interrupts`, `U.n_pending_regs`, `sync_suspends`, `sync_interrupts` and the three statics are deleted.

**Insert and remove.** `ksys::thread_registered_by_spawner` / `UserState::register_thread` (`state.rs:770`) stop inserting into `threads`: the spawner
builds the `UserPart` (with `initial_regs`, a SUSPENDED spawn's `Suspend`, and the `exc_room` it installed) **before** `thread::spawn_prepared`, which
hands it to TTB1's insert; the record is in the table complete before the thread can run (the user half of P6). `unregister_thread` becomes the
thread's own `leave`: under its own `THREAD` it marks the part `ended` (a flag in the part), takes `pending_regs`, `initial_regs` and `exc_room` out,
lets `THREAD` go, and releases the room (`room_release` takes the kernel table's `HT` and objects' `OBJ`, which are before `THREAD`: so it runs after).
The part is freed with the record at the reap (TTB1). `thread_target` (every thread call) stops reading `P.live_tids`: it looks the record up under the
epoch and answers BAD_STATE when it is gone, a kernel thread, of another process than the handle's, or `ended`. Walks of every thread
(`cap_priorities` in `job_set_sched`, `report_stall`, `stall_threads`) walk the table's shards under a pin.

**The exception room against the order.** `room_make`, `cover` and `room_install` build a room with the kernel table's `HT` and the objects' `OBJ`; they
now build it with `THREAD` not held and install it under `THREAD` (an `Option` swap); a room that lost the race to another install (two covers) is
released after. `room_release` likewise runs after `THREAD` is let go.

**Two-step pairs (LA6).**
- **P17** closed (above).
- **P15** (`thread_resume` and a parked thread): the parked thread's `ready` (C7) re-reads its own `stop_owed` before it sleeps; the resume clears the
  suspend under `THREAD`, stores `stop_owed` false, lets go, then wakes it: (c) as today, with the flag in place of the count.
- **P16** (`thread_write_state`): (a). The user buffer is copied into a kernel buffer first (under the caller's `AS`, nothing of the target
  held; NO_MEMORY changes nothing), then under the target's `THREAD`: check stopped and parked, write `initial_regs` or `pending_regs`, set
  `regs_owed`. `thread_resume` and the thread's own unpark take the same lock, so the thread cannot run between the check and the write. FP and
  vector writes keep `OBJ0` for `FP.*` until OLF2; they are made inside the same `THREAD` hold (`OBJ0` before `THREAD`: legal).
- **P18** (`park_while_stopped`): the suspend and `parked` reads and writes are under the own `THREAD`; the attention word is still read first
  (K6), so a mark landing after the first read moves the word and the slow return runs again: (b) as today.
- **P26** (a fault: deliver, then stop): (a) by reordering. `raise_fault` takes its own `THREAD`, sets the stop (`stop_thread`) and `exc_pending`,
  takes the room's slot, lets go, and only then sends the message. A handler's `exception_resume` therefore always finds the stop.
- **P27** (two resolvers): the exception object's `resolved` is decided under its `OBJ` (test and set in one hold); the winner then takes the
  thread's `THREAD` for `release_thread` and `room_refill` with the `OBJ` let go. The loser answers BAD_STATE as today.
- **P14** is unchanged here (SUSPENDED may rise for a thread a futex wake woke between `is_blocked` and the raise, as today): OLF4 makes it strict.
- **P7** (a thread's end): the record side is the thread's own; the process side (`live_tids`, `exit_code`) stays under `OBJ0` until OLF1.

**Allow-list.** The calls' own `OBJ0` takes (A6 and A7) go; handle lookups take no lock since OD276. Their three rows, `THREAD_INTERRUPT`,
`THREAD_SUSPEND`, `THREAD_RESUME`, are **relabelled `to go: ORG5`, not removed**: until ORG5 the slow return, the FP slow save and a killed thread's end
still run on whatever call path is current (review B1), and a gate boot with a kill or a pending register write could show them. ORG5 removes them. The Sites count of `OBJ0` falls by the lines removed: A6, A7 (2), `quiet_sleep`'s
`bkl::lock` (B6), `apply_pending_regs`'s `any_state` (F2), and the `with_state` lines of `take_interrupt`, `interrupted_now`, `suspended_now` and
**`suspend_blocks`** (C6; `kernel/src/user/lifecycle.rs:1037-1051`); the PR states the number.

**`suspend_blocks` with no `OBJ0`** (re-review major 1: it is step 1 of every wait, `wait_prepared` included, so a thread suspended while it waits
would take `OBJ0` on `OBJECT_WAIT`, `PORT_WAIT_MANY` or `CHANNEL_CALL` when woken). It reads the own `stop_owed` (no lock); only when it is set, it
takes the own `THREAD`, records "stopped in its call" (`ksys::thread_blocks`' state change, rewritten over the user part), reads the thread object
(`obj`, under `THREAD`) and raises SUSPENDED in one take of that object's `OBJ` (`THREAD` before `OBJ`: legal), through `wake::with_irq_view`'s view so
the observers' wakes are delivered after the take, with `THREAD` let go first; then it sleeps as today. No `with_state`. OLF4 later makes the rule
strict (who raises SUSPENDED); this ticket keeps today's rule, only off `OBJ0`.

**Acceptance, written first.**
- Host: `kcore/tests/suspend_model.rs` extended: the per-thread `stop_owed` flag equals `suspend.is_some()` after every step, against the model.
- Host (loom): `kcore/tests/thread_flags_concurrency.rs`: `thread_interrupt` (store, then wake) against a sleeper that prepares, reads its flag
  and sleeps: the interrupt is never lost. Negative control: the wake before the store.
- Suite `a_pending_register_write_slows_only_its_own_thread`: while one parked thread has a pending write, 1,000 returns of a thread of another
  process stay quiet (`debug_stat` 344 does not move for them). Fails today (`PENDING_REGS` sends them slow).
- Suite `an_interrupt_reaches_a_quiet_futex_sleeper_on_another_hart`: the sleeper returns INTERRUPTED within the test's deadline.
- Suite `a_suspended_waiter_takes_no_global_lock`: 200 rounds of a thread blocked in `object_wait` (and in `port_wait_many`), suspended, its object
  signalled, then resumed: SUSPENDED is observed each round, and `debug_stat`'s count of `OBJ0` takes made inside `suspend_blocks` (a test-build
  counter, the next free selector; the calls' own sections still take `OBJ0` until ORG4, so the census cell cannot tell) stays 0. Fails today.
- Suite `thread_calls_take_no_global_lock`: 200 rounds of `thread_suspend`, `thread_resume` and `thread_interrupt` on a thread of another process
  take zero `OBJ0` (census cells, `debug_stat` 351 to 353). Fails today (one each). It runs nothing else in its window (ORG5 adds its noise).
- Host: `ksys/tests/fence_lend.rs` (the fence's existing tests) runs over the `fence_links` map with no change of result.
- The suspend, exception, `thread_state`, kill and fault suites stay green.

**Review.** **Fable**, in this PR. **PR.** One PR into `epic/thread-tables`.

(blocks: TTB2)
