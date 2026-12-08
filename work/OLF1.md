---
id: OLF1
kind: slice
title: "obj0-lifecycle 1: the process record off OBJ0: state word and marks in the address-space cell, the body under a per-process lock PROC, the table written under per-shard PROCS locks, exact backstops with per-hart stock, atomic ASIDs"
area: kernel
horizon: long
complexity: H
change_risk: H
epic: obj0-lifecycle
blocked_by: [OMM0]
refs: [OLF0, ORG3, ORG4, OD326, OD313, OD316, OD276, OD335, OD337, LA6, LA7, CNT1, KT9, K6, J2, SCHED-SMP-SPEC, docs/records/notes/2026-12-08-obj0-inventory-lifecycle.md, docs/records/notes/2026-12-08-lock-census.md, docs/prompts/lock-audit.md]
---

**What.** LA6 sections 2.1 (`procs`, `backstops`, `as_pool`, `asids`), 2.3 (every `Process` field) and 5.1, 5.3; rows A1 to A5, A12, A16 (the
process side), D3, D4 (the marks), H1, H2 (the process side). Owner answers 6 (a class for the process record's body) and 7 (exact backstops).
Where the process is torn down and the deferred teardowns are OLF3; the first run is OLF3; the trap paths and the ASID refresh at a return are OLF2.

**1. What moves where.**

| `Process` field (`ksys/src/proc.rs:294`) | New home | Written | Read |
|---|---|---|---|
| `state` | `AsCell::state: AtomicU8`, `Created 0, Starting 1, Running 2, Ending 3, Dead 4`; moves only by compare-and-swap | 2 | with no lock (`Acquire`) |
| `killed` | `AsCell::killed: AtomicU64` (0 none; else bit 63 and the code), **built by ORG4** and written beside the field since then; this ticket makes it the only copy: `Process::killed` is deleted | `mark_whole_exit`, `request_kill_held`: `compare_exchange(0, ..)`, the first code wins (P8's `get_or_insert`), **before** `raise_attention`'s bump | `killed_now` (lock-free since ORG4), `park_while_stopped`, `take_start`, `start_ready`, `spawn_valid`, `exception::alive`: no lock, through the thread's binding (`b.aspace`) or the epoch header |
| `stopped` | `AsCell::stopped: AtomicBool` | `stop_target` before the bump (`Release`) | `stopped_now`, `park_while_stopped` (`Acquire`) |
| `exit_code` | `AsCell::exit_code: AtomicU64` (0 none; else bit 63 and the code), **built by ORG4**; `Process::exit_code` is deleted here | `leave_record` (under `PROC`, at `Running -> Ending`), a Created process's kill (2) | as `killed`. `AsCell::ending()` stays the derived read ORG4 made (bit 0 from `killed`, bit 1 from `exit_code`): the plan publishes a process's end once (review minor 4) |
| `tag` | `AsCell::tag: AtomicU64` (`gen << 16 | asid`) | `process_create` (alloc), `install_token_of`'s refresh: compare-and-swap from the stale value (a loser uses the winner's tag; its ASID is wasted for the generation, harmless) | quick and slow returns |
| `live_tids`, `stacks`, `stack_hint`, `exc_channel`, `kernel_end`, `vmos` | `ProcBody` under **`PROC`** | spawn, leave, the exception channels, teardown | the same, under `PROC` |
| `threads_alive` (`live_tids.len()`) | also `AsCell::threads: AtomicU32`, stored under `PROC` with every change | spawn, leave | `finish` (no lock) |
| `job`, `obj`, `clock`, `detached`, `aspace`, `handles` | immutable from `install` (the body is private until the table insert publishes it) | `make_record`, `install` | plain, under the epoch section or a share of the `AsCell` |
| `entry`, `arg`, `libsys` | written once by `started()` under `PROC`, before `state` goes `Starting -> Running` (`Release`); plain fields after | `process_start` | after an `Acquire` load that sees `Running` |
| `start_sp` | **deleted** (tidy, census 5.1, LA6 Q2: written in `ksys/src/thread.rs`, the loader and `create.rs`, read nowhere) | | |

`UserState::line` is **deleted** in the same tidy (read once by `teardown_objects`, written nowhere; the `line.push` in `trap.rs` is a local).

**2. The state word** (closes P3, P5, P10, P11, P31):
- `process_start` (P3): under the target's `HT` (which `process_clone_handles` holds across its own check and install, so the two serialise
  there: P31) check the table holds only the bootstrap handle, then `state: Created -> Starting`, then let `HT` go. Any later failure
  (`start_lib`, the thread's stack, the backstop) puts `Starting -> Created` back. The commit takes the target's `PROC`, writes `entry`, `arg`,
  `libsys`, inserts the first thread into `live_tids`, and moves `Starting -> Running`. **A kill that lands while `Starting`** finds the
  compare-and-swap `Created -> Dead` failing and sets `killed` instead (2 below); the commit reads `killed` under `PROC` and, if set, moves
  `Starting -> Dead`, queues the teardown (OLF3) and answers BAD_STATE (the kill won). Today's `start_in` re-resolve (`tpid != rec.tpid`) stays.
- `thread_spawn` (P5): under the target's `PROC`: refuse BAD_STATE unless `state == Running` and `killed == 0`; insert into `live_tids`,
  `stacks`, `threads += 1`.
- A thread's end (P5, P7): under its process's `PROC`: remove from `live_tids`, `threads -= 1`; if it is now 0, `exit_code` is set and
  `Running -> Ending` in the same hold. A spawn after that is refused (it needs `Running`), so `finish` (P10), which waits for `threads == 0`
  with no lock, then tears down a process no spawn can enter.
- `request_kill_held` (P11): `Created -> Dead` by compare-and-swap with `exit_code` set first: the killer queues the teardown (OLF3); otherwise
  (`Starting`, `Running`) `killed` is set and the attention word bumped (P8 and P21 as today: the mark before the bump, `Release`; the reader loads
  the word first, K6). Two killers: the second compare-and-swap fails and the second mark finds `killed` set (c, as today).
- `teardown_take`: under `PROC`, `Ending -> Dead` (or `Starting -> Dead`, or a Created kill's `Dead`); only then the table remove (4).

**3. The new class `PROC`** (owner answer 6; its place approved in SCHED-SMP-SPEC amendment 2026-12-08 (i), OD335): one instance per process (the pid), embedded in `ProcBody`; **after
`HT`, before `THREAD`** (TTB3), so before `AIA`, `OBJ` and everything after. Never two. Not taken in IRQ context. Under it a holder may take
`THREAD` (a covered thread's room install, OLF4), `OBJ` (the process or thread object's signal), the job ledger, `PROCS`, `Tt` and `RQ` (a spawn's
insert), `HEAP`. It is never held across a switch point (it is a spin lock). The body is reached under an epoch section (the header's pointer) and
freed only by the header's retire (4), so a `PROC` hold inside the section never outlives the body; the holder checks `state != Dead` after taking
it. Takes, from the census's entries:

| Path | `PROC` takes |
|---|---|
| `thread_spawn`, `process_start` | 1 |
| `thread_exit`, a process's other threads' ends | 1 each |
| `process_exit`, `process_kill`, `job_kill` per victim, `process_resume`, `bury` | 1 per batch of 16 threads (`wake_threads_of`: the batch read of `live_tids` by a cursor on the thread id, D3) |
| the exception channel calls | 1 per covered process (OLF4) |
| `process_create`, `process_self`, `process_clone_handles`, `process_suspend`, every other call | 0 |

**4. The table.** `UserState::procs` (`ksys::ProcTable`, over `klock::ptab`) loses its owner-only ordered map of bodies: the body is an `FBox<ProcBody>`
the header points at (`ProcHead::body`), published with the header and **retired with it** through the epoch. Writers take the shard's lock, new class
**`PROCS`**: one instance per shard (four per hart, rounded up: the table's existing rule), **between `AS` and `FUTEX`** (the place the amendment of
2026-12-04 (b) left for it, "unused"). Never two; not taken in IRQ context; nothing is taken or allocated under it (`ProcTab::reserve` makes the room
first, KT9). Taken once by `process_create`'s insert and once by `teardown_take`'s remove: per lifecycle event, per shard (exception-free: many
instances). Readers: `Shared::head(pid, &pin)` as today. Ordered walks (`forget_hart`'s cursor by pid, the sweep's root scan, `report_processes`) use
ORG3's `Shared::next_at_or_after(pid, &pin)` (the plan's one ordered walk, review minor 10); an insert under the shard's `PROCS` links in place, keeping
ORG3's sorted buckets. No other walk is added. `TableLocks::hold` (LA6 P32): ORG4 made the calls it converted find their tables through `CallCx`'s
header; **this ticket converts `TableLocks::hold` and `of_call_or_mine` for the calls still using them** (the process, thread and exception calls)
to find the caller's or the target's `HtCell` through `ProcHead::handles` inside the call's epoch section, and deletes their `procs` borrow; the body,
which holds the cell, is freed only after the header's retire.

**5. Exact backstops (owner answer 7; P1, P4).** A new pure module `kcore::backstop`: a counter with a limit, a global `used: AtomicU64` that never
exceeds the limit (each add is a compare-and-swap that refuses past it), and a per-hart stock of reserved units (`AtomicU32` per hart).
- `reserve()`: take one from this hart's stock; else reserve a batch (processes 4, user threads 16, each capped at `max(1, limit / (8 * harts))`) on
  `used` and keep the rest as stock; else reserve one; else **drain every hart's stock** (`swap(0)` each, from any hart, no IPI; subtract from `used`)
  and try one once more; refuse only then, with the status each call answers today at its backstop (unchanged; SYSCALLS.md is not touched).
- `release()`: back to this hart's stock up to the cap, the rest off `used`.
- Two counters: `PROCESSES` (limit `backstops.processes`) and `USER_THREADS` (limit `backstops.user_threads`), made at boot. They replace
  `procs.len() >= backstops.processes` (`ksys::process_create_charge`) and `total_threads(us) >= backstops.user_threads` (`spawn_checks`, `start_ready`).
- P4's pager room: gone. OMM1 deleted `Pagers::reserve_room` (a pager's waiters live on their own stacks), so a spawn reserves nothing for pagers and
  P4's pager part has no state left.

**6. `as_pool` and the ASIDs.** `as_pool` (`ChunkVec<Arc<AsCell>>`, popped by `process_create`, pushed by `teardown_memory`) becomes a boot-sized array
with a free-index stack (`free_head: AtomicU64`, the top in the low 32 bits and a change count in the high 32: `kcore::cpuclock::ClockTable`'s scheme,
`cpuclock.rs:118`). `kcore::asid::Asids` (`alloc`, `refresh`) becomes one `AtomicU64` (`gen << 32 | next`): `alloc` is a compare-and-swap that takes
`next` or, past `max`, moves to `gen + 1, next = 1` and stores the published generation; `refresh` allocates when the tag's generation is old. No lock
(LA6 P19's (b): the generation is re-read at the install, as the quick return already does).

**7. The calls' `OBJ0` sections that go.** A1 (`process_create`: the charge on `PROCESSES`, the build, the insert under `PROCS`, the creator's handle
under its `HT`; P2 keeps "charge first, undo on any later failure", `undo_publish` returns the cell to the stack and the units to the counter), A2
(`process_start`), A4 (`process_stop`: `stopped`, the object bit under the process object's `OBJ`, the bump), A5 (`thread_spawn`'s process side),
A12 (`process_self`, `process_clone_handles`) and `object_get_info`'s PROCESS and THREAD topics (ORG4's relabel: they read `live_tids` and the
ended threads' CPU total, now under `PROC`, the sum allowed to be torn by owner answer 11): these are the last arms of `process_table_call`'s
`locked_state` (`calls.rs:1404`; ORG4 and OMM3 took the others out), so **this ticket deletes that section** and `table_call_machine`'s `UserState`
parameter, A16's process side, D3 (`wake_threads_of`), D4's marks, H1 (the loader's `start_locked` makes its processes the same way), H2's
`process_count`, `report_processes`, `try_process_name` (walks under a pin, no try-lock).

**Two-step pairs.** P1, P4 (5); P2 (kept, 7); P3, P5, P7, P10, P11, P31 (2); P8, P13, P21 (unchanged protocol, marks now atomics written before
the bump); P12 (cursor, OLF4); P19 (6, the install at a return in OLF2 and at the first run in OLF3); P32 (4).

**Allow-list.** `OBJ0` rows removed: `PROCESS_CREATE`, `PROCESS_START`, `PROCESS_SELF`, `PROCESS_CLONE_HANDLES`, `PROCESS_SUSPEND`,
`PROCESS_RESUME`, `THREAD_SPAWN`, `OBJECT_GET_INFO` (8). `ENTROPY` on `PROCESS_CREATE` is MLK4's. The `OBJ0` Sites count falls by the lines removed (the PR
states it).

**Requirements from other epics (fix plan, 2026-12-08).** Collected from the planners' cross-epic notes and the review; each is part of this ticket.
- **One publication of a process's end** (review minor 4): ORG4 built `AsCell::killed` and `exit_code` with this ticket's encoding and the derived
  `ending()`; this ticket deletes `Process::killed` and `exit_code`, so the cell's words are the only copy. No `ending` word exists to delete.
- **`UserState::procs` and `TableLocks::hold` (LA6 P32)** are this ticket's (section 4).
- **`Pagers::reserve_room`**: deleted by OMM1; the spawn does not call it (section 5).
- Its suite tests run ORG5's `census_noise()` in their window.

**Acceptance, written first.**
- Host: `kcore/tests/backstop_model.rs`: random reserves and releases over N simulated harts against an exact counter: no reservation the exact
  counter refuses is granted; a refusal happens only when the exact count is at the limit after the drain. Negative control: refuse without
  draining (a false refusal appears). `kcore/tests/backstop_concurrency.rs` (loom): two harts reserving at the limit with a third releasing never
  exceed it.
- Host: `kcore/tests/proc_state_model.rs`: the state word's transitions under interleaved start, spawn, last-thread end, kill and teardown; no
  spawn succeeds after `Ending`, no start commits after a kill, two starts never both commit. Loom: start against kill; spawn against the last
  thread's end. Negative control: a spawn that checks `Running` without `PROC` (loom finds a spawn into an `Ending` process).
- Host: `klock/tests/ptab_model.rs` extended with per-shard writers (ORG3's `next_at_or_after` and sorted buckets kept under them) against a `BTreeMap`; `asid_model` on the atomic word.
- Suite `the_process_backstop_is_exact_with_stock_on_other_harts`: with the process backstop at L and stock on three other harts, creations on this
  hart succeed until exactly L processes exist. Same for threads.
- Suite `process_calls_take_no_global_lock`: 200 rounds of `process_create`, `process_start`, `thread_spawn`, `process_suspend`, `process_resume`,
  `process_self`, `process_clone_handles` and `object_get_info` (PROCESS and THREAD topics) on two harts take zero `OBJ0` (census cells). Fails today.
- Suite `a_spawn_racing_the_last_thread_exit_is_refused_or_counted` (P5): 1,000 rounds on two harts; never a panic in `take_start`, never a thread
  left in a torn-down process.
- The process, kill, job, exception and backstop suites stay green.

**Review.** **Fable**, in this PR. **PR.** One PR into `epic/obj0-lifecycle`.

(blocks: OLF2)
