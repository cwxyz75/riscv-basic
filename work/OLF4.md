---
id: OLF4
kind: slice
title: "obj0-lifecycle 4: SUSPENDED strict; the exception channels without OBJ0; scheduling limits by a generation; the administrative calls (jobs, placement, harts, suspend) without OBJ0"
area: kernel
horizon: long
complexity: H
change_risk: M
epic: obj0-lifecycle
blocked_by: [OLF3]
refs: [OLF0, OLF1, TTB1, TTB2, TTB3, ORG1, ORG4, ORG5, OD326, OD329, OD337, OD155, OD185, SFU3, EX1, EX2, J2, LA6, LA7, KERNEL-V1-SPEC, SCHED-SMP-SPEC, docs/records/notes/2026-12-08-obj0-inventory-lifecycle.md, docs/prompts/lock-audit.md, JBO2, OD336]
---

**What.** Owner answers 10 (SUSPENDED rises only once the thread has actually stopped, as Zircon) and 2 (administrative, exception 4:
`job_create`, `job_set_limits`, `job_set_sched`, `job_kill`, `system_set_placement`, `hart_set_online`, `hart_info`, `system_suspend`, the exception
channels, `thread_read_state`, `thread_write_state`; **not** administrative: process and thread create, start, exit, `process_kill`,
`thread_suspend`/`thread_resume`, every futex call). LA6 rows A7 (the signal), A9 to A11, A13 to A15, C5, D2's exception arm, H2's thread reports;
pairs P14, P25, P28, P34; LA6 Q6 and Q7. An administrative call may take a lock with one instance (exception 4); **none of the designs below
needs one**: every lock named is per process, per thread, per job or per hardware unit.

**1. SUSPENDED strict (A7, C6, C7; P14; LA6 Q6 answered "no, strict").** Today `thread_suspend` reads the scheduler's `is_blocked(tid)` and
`UT.parked` and raises SUSPENDED for a thread it finds blocked: a futex sleeper woken in between is running in its call when the signal rises (P14).
New rule: **the suspender never raises SUSPENDED for a thread that is not parked; the thread raises it itself at its stop point.**
- `thread_suspend`, under the target's `THREAD`: the count goes up; at 0 -> 1, `stop_owed` is set (TTB3). If the target is **parked** at the return to
  user mode (`parked`, set and cleared only by the thread under the same lock), it is stopped: SUSPENDED is raised now on its object (`OBJ`, under
  `THREAD`). Otherwise the call lets `THREAD` go, bumps the process's attention word (a thread in user mode is kicked to its return, as today) and
  wakes the target by id (`wake_id`: a blocked thread runs its wait loop once more). `is_blocked` is no longer read.
- The thread stops itself at one of two points, each under its own `THREAD`, and raises SUSPENDED there: `park_while_stopped` (the return: its
  `thread_at_return`), and `suspend_blocks` (inside a blocking call: every wait loop runs it before it looks at its condition, so the woken thread
  reaches it before it can leave the wait; it then sleeps there, "stopped where it is", until resumed). Every wait loop re-checks its condition after
  a wake (the futex waits on `still_queued`, the object waits, the PI waits, the pager and fence waits, `channel_call`, timed sleeps), so the extra
  wake changes no call's result. The quiet futex sleep's `ready` reads the own `stop_owed` (TTB3) and leaves to the full path, where `suspend_blocks`
  stops it.
- A thread made with SUSPENDED (EX1) has not run: it is stopped from its creation, and the spawner raises the signal as today.
- A fault's stop (EX2): the thread stops itself in `raise_fault` (TTB3's reorder) and raises SUSPENDED at its park.
- **A detached thread** (LA6 Q4's second half): it has no object unless an exception channel covers it (the room makes one:
  `ksys::exception::ExcRoom::thread_obj`); then its SUSPENDED is raised on that object by the same rule. With no object nothing can name it to
  `thread_suspend` (no handle exists, and SUSPENDED with detached is INVALID_ARGS at spawn), and a fault with no channel ends its process, so its only
  stop is recorded in its record's `Suspend` under its `THREAD`, which `object_get_info` cannot reach and nothing waits on.
- Docs in place: SYSCALLS.md's `thread_suspend` paragraph gains "SUSPENDED is raised by the thread when it reaches its stop point; a thread blocked
  in a call is woken to reach it, and its call is not ended by that"; INVARIANTS's suspend row: "SUSPENDED is up only while the thread is parked or
  stopped in `suspend_blocks`", checked by `suspend_model` and the suite test below. KERNEL-V1-SPEC 3.6's table says "The thread object raises the signal
  SUSPENDED when it has stopped": the design meets it; no spec change.

**2. The exception channels (A11; P25).** Answer 2 makes them administrative; spawns are not.
- **`process_exception_channel`.** The channel and its kernel end in the kernel table are made first (the kernel table's `HT`, the objects' `OBJ`,
  the job's ledger), with nothing of the target held. Rooms are built for the target's threads with no `PROC` held (building one takes `HT` and
  `OBJ`, which come before `PROC`): read the count under `PROC`, let go, build that many, take `PROC`, install one per thread in `live_tids` under
  each thread's `THREAD` (one at a time, `PROC` -> `THREAD`: legal); if `live_tids` grew meanwhile, let go, build the difference, and repeat; then
  store `exc_channel` in the body and let go. On QUOTA or NO_MEMORY, nothing installed: the built rooms are released after `PROC` is let go
  ("nothing changed", as SYSCALLS.md says). A spawn reads the levels that cover it under its process's `PROC` (OLF1's spawn hold) and builds its room
  before; if the levels it finds under `PROC` are more than it built for, it lets go, builds, and repeats. **P25 closed:** the channel is stored and
  the spawn reads it under the same `PROC`, so a thread is either covered by the walk or sees the channel.
- **`job_exception_channel`** (the job and every process below it). The job's channel state is in its object (JBO2): `exc` under the job object's `OBJ`, mirrored in the head's `exc_state` (bit 0 a channel; bits 1-63
the serial of an install in progress, 0 none; a second install while one runs is BAD_STATE). (1) Under the job object's `OBJ` set the serial in
`exc_state`. (2) Walk the subtree's processes (LGS3's cursor) and cover each process's threads as above. A spawn anywhere below reads each ancestor's
`exc_state` with no lock (`Acquire`, under its own process's `PROC`) and covers its thread for a channel or an install in progress. (3) Under the job
object's `OBJ` store `exc` and set bit 0, clear the serial. On a refusal in (2): walk again shrinking that level from every thread that has it for this serial
  (`room_shrink`, the spawns' included), clear `exc_installing`, answer QUOTA or NO_MEMORY: nothing changed.
- **`exception_resume`** (P27 is TTB3's) and `act_on_resolution` take no `OBJ0`: `exit_code`/`killed` are atomics (OLF1), `exc_pending` and the suspend
  are under the thread's `THREAD`, the kill is OLF1's. The exception object's last handle (`user::destroyed`'s `Exception` arm, `exception_gone`, run
  in the destroyer's context by ORG1, under ORG5's `object_cleanup` path) does the same with no `OBJ0`: **this ticket takes that arm's section out, the
  last arm of `object_cleanup` to take `OBJ0`** (ODV3 took the device arms', OMM1 the pager's, OLF3 the process's), so `OBJ0 object_cleanup` leaves. `reap_closed_job_channels` reads the job's end under its object's `OBJ` (JBO2).

**3. Scheduling limits (A9, A10; P28).** The job's `max_prio` gains a generation, `sched_gen`, both under the job's lock (LGS3).
- `thread_set_sched`: under the job's lock read `(max_prio, sched_gen)` and check the request; let go; set the base priority (TTB2's walk);
  `sched_flags` (TTB3's atomic); then read `sched_gen` again under the job's lock: if it moved, cap the thread at the new maximum and read again (the
  loop ends when the generation holds: each turn is a `job_set_sched` that ran meanwhile). **P28 closed by (b).**
- `job_set_sched`: under the job's lock lower `max_prio` and bump `sched_gen`; let go; `cap_priorities` walks TTB1's table, a shard at a time under a
  pin (no lock), and caps every user thread whose process's job (the header's, immutable) is the job or below it, with `set_priority` (per-thread
  locks, TTB2) inside the pin (a spin-lock hold, no switch point); a window between shards. A thread made after the walk passed its shard is
  clamped at its first run (`late_clamp`, OLF3), as today.
- `job_kill`: `job_kill_begin` under the job's lock (limits to 0), then the victims one at a time by the cursor (P12's own fix, unchanged), each
  `request_kill` (OLF1).

**4. The other administrative calls.** `job_create`, `job_set_limits` (A13): the job tree under the per-job locks (LGS3) and the new job object
through the registry's creation. **These three calls (with `system_set_placement`) are the last arms of `object_call`'s `bkl::section`** (ORG4 section
1; review M1): this ticket adds them to ORG4's `free_of_obj0`, runs them through `dispatch_view` with the call's `CallCx`, and deletes `object_call`'s
section with `dispatch` and `dispatch_in`. `system_set_placement` (A13):
`thread::set_placement` stores an atomic word. `hart_info`, `system_suspend` (A14): a resource-handle check by the lock-free lookup; `A14`'s
`bkl::section` goes.

**5. `hart_set_online` (A15, C5; P34, P35; LA6 Q7 answered).** **Q7: the pin is held by the hart's run-queue lock `RQ[v]`**, not by `OBJ0`:
`Sched2::begin_offline` (`kcore/src/sched_smp.rs:427`) decides "a thread is pinned to `v`" under `RQ[v]`, which every creation of a thread pinned
to `v` also takes (SFU3), and refuses then. `OBJ0` in `hart_change` (`kernel/src/thread.rs:832`) only orders the route evacuation against route
placement. New (re-review major 2): **`begin_offline` is split into a reserve and a commit** (with a cancel) in `kcore::sched_smp`, and the `bkl::section` becomes a hold of **`AIA`**
(SCHED-SMP-SPEC amendment 2026-12-08 (l), OD337 (3): `AIA` also orders a hart's going offline against route changes, on this administrative call):
1. **`offline_reserve(v)`**, under `RQ[v]` (inside the `AIA` hold: `AIA` before `RQ`, legal): refuse if a thread is pinned to `v` (today's check); else
   set `leaving[v]` (a per-hart flag read under `RQ[v]`), which makes every later creation or move of a thread pinned to `v` refuse as it refuses for
   an offline hart (SFU3's check, under the same `RQ[v]`). Nothing else changes: `v` stays online in the scheduler.
2. **`aia::evacuate(v)`** (ODV2's name; it asserts `AIA` is held): the routes move off `v` **first**, as IOMMU-SPEC 8.5 says. If it answers
   `NoMemory` ("with nothing changed, when the other harts have too few free identities", `aia.rs:810-816`): **`offline_cancel(v)`** clears
   `leaving[v]` under `RQ[v]`, `AIA` is let go, and the call answers NO_MEMORY with nothing changed (`thread.rs:827`'s rule holds).
3. **`offline_commit(v)`**, under `RQ[v]`: today's `begin_offline` state change (`online_count`, the `online` mask, `set_offline(true)`,
   `online[v] = false`). It cannot refuse: no pin could be made since step 1.
A pin made between today's `offline_refused` look and `begin_offline` can no longer slip in (step 1 is the one look, and it closes the door under the
lock pins take), and a refusal at any step changes nothing. Every route placement takes `AIA`, so none lands between the evacuation and the commit.
**P34 closed by (a).** `CHANGING` stays.

**P35** (`hart_idle_step`, `evacuate`, `forget_hart`: the draining hart's idle step against the call). The idle step's work starts when the scheduler
says `v` is offline (`!is_scheduler_online(hart())`, `thread.rs:740-758`), which is step 3, **after** the routes moved in step 2, all within the call's
`AIA` hold; the idle step then evacuates threads and timers and runs `forget_hart`, none of which touches a route. So the idle step never runs while
`v` still has routes, and a cancelled offline (step 2's NoMemory) never starts it: (a), by the order of the three steps under `AIA`.
`forget_hart` (C5) walks the process table with ORG3's `next_at_or_after` under a pin,
128 spaces per step, clearing `ran_on` bits (atomics): no `OBJ0`, so `OBJ0 idle` leaves (OMM4 relabelled it here).

**6. The thread reports (H2).** `report_stall`, `stall_threads`, `dump_state` walk TTB1's table under a pin and read each record's user part with
a try-lock of its `THREAD` (a record whose lock is held is printed as "busy"): the panic path never waits.

**Allow-list.** `OBJ0` rows removed: `THREAD_SET_SCHED`, `JOB_SET_SCHED`, `JOB_KILL`, `JOB_CREATE`, `JOB_SET_LIMITS`, `SYSTEM_SET_PLACEMENT`,
`HART_SET_ONLINE`, `HART_INFO`, `SYSTEM_SUSPEND`, `PROCESS_EXCEPTION_CHANNEL`, `JOB_EXCEPTION_CHANNEL`, `EXCEPTION_RESUME`, `idle` (`forget_hart`),
`object_cleanup` (the exception arm, the last) (14). `AIA` keeps its
`HART_SET_ONLINE` row (exception 4, OD328). The `OBJ0` Sites count falls by the lines removed.

**Requirements from other epics (fix plan, 2026-12-08).** Collected from the planners' cross-epic notes and the review; each is part of this ticket.
- **`hart_change`**: after ODV2 its `bkl::section` covers only the scheduler half; this ticket replaces it with the `AIA` hold of section 5 and calls
  `aia::evacuate` (ODV2's name) between `offline_reserve` and `offline_commit`, cancelling on its NoMemory.
- **`idle`**: OMM4 relabelled `OBJ0 idle` `to go: OLF4`; it goes here (section 5).
- **`object_call`**: ORG4 left its section for the arms of ODV2, ODV3, OMM3 and this ticket; this ticket's are the last, and it deletes the section
  (section 4).
- **`object_cleanup`**: the exception arm is the last arm with an `OBJ0` section; it goes here (section 2).
- Its suite tests run ORG5's `census_noise()` in their window.

**Acceptance, written first.**
- Host: `kcore/tests/suspend_model.rs` with the strict oracle: SUSPENDED is up exactly while the model thread is parked or stopped in its call,
  under random suspends, resumes, wakes and returns. Negative control: the old rule (raise for a blocked thread) fails on a wake between the look and
  the raise.
- Suite `suspended_rises_only_when_the_thread_has_stopped`: a thread in a futex wait on hart 1, woken by a `futex_wake` from hart 2 racing a
  `thread_suspend` from hart 3, 2,000 rounds; whenever SUSPENDED is observed, `thread_read_state` succeeds and the thread's registers do not change
  until `thread_resume`. Fails today (P14).
- Suite `a_thread_spawned_during_a_job_channel_install_is_covered`: spawns on two harts while `job_exception_channel` runs; every thread's fault
  afterwards reaches the job's channel (P25). And `a_refused_job_channel_install_changes_nothing` at the job's kernel-byte limit.
- Suite `a_thread_spawned_during_a_process_channel_install_is_covered`: the same as the job test above for `process_exception_channel` (a process's own
  channel, not a job's), with `thread_spawn` on two harts and `process_start` of a process the channel is being installed on; every thread's fault reaches
  the channel. (Today's suite covers a covered `process_start` and a covered `thread_spawn` after the channel exists, not the race; ORG4's follow-up found this
  gap. It is also the check for `cover_one`/`room_ensure` in OLF3.)
- Suite `a_lowered_job_maximum_caps_a_racing_thread_set_sched` (P28): 1,000 rounds; no thread above the new maximum after both return.
- Suite `admin_calls_take_no_global_lock`: each call of 2 to 5 run 50 times, and 50 closes of the last handle of an exception channel and of an
  exception object: zero `OBJ0` on those paths and on `object_cleanup` (census cells).
- Suite: a `hart_set_online(v, false)` racing the creation of a thread pinned to `v`: either the offline is refused and every route is where it
  was, or it succeeds and the pinned creation is refused (review minor 6). 200 rounds at four harts.
- Suite `a_hart_offline_short_of_identities_changes_nothing` (re-review major 2): with the other harts' interrupt identities used up (granted
  vectors until `NoMemory`), `hart_set_online(v, false)` answers NO_MEMORY; then `hart_info` says `v` is online, a thread pinned to `v` can be made
  and runs there, every route of `v` (`debug_stat` 148) is where it was, and a vector routed to `v` still fires there.
- Host: `kcore/tests/sched2_smp_model.rs` gains reserve, cancel and commit against the old `begin_offline` as reference: a pin and a reserve race
  so that exactly one wins; a cancel leaves the state as before the reserve. Negative control: a commit with no reserve (the pin slips in).
- The suspend, exception, job, scheduling, hart-offline and `smp_tests` suites stay green.

**Review.** **Fable**, in this PR. **PR.** One PR into `epic/obj0-lifecycle`.
