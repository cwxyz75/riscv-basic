---
id: OLF3
kind: slice
title: "obj0-lifecycle 3: the thread start in the thread record, the first run without OBJ0, teardown and the deferred teardowns on the deferred-work thread, the cleaning guards deleted"
area: kernel
horizon: long
complexity: H
change_risk: H
epic: obj0-lifecycle
blocked_by: [OLF2]
refs: [OLF0, OLF1, OLF2, TTB1, TTB3, ODV1, ORG5, JBO1, LGS3, Q-TAILDRAIN, OD337, OD326, OD329, LA6, LA7, KT9, T63, T308, T265, T335, J2, K6, docs/records/notes/2026-12-08-obj0-inventory-lifecycle.md, docs/prompts/lock-audit.md]
---

**What.** LA6 section 5.4 and rows C1 to C4, D2 and D4 (their lifecycle state), owner answer 1 (Q-TAILDRAIN: deferred teardown work runs in a
background kernel thread, woken by the call that makes it pending; the closing call returns without waiting; "destroyed" means "begun" until the
thread finishes, and the object's state shows it). The objects' own graveyard (`U.objs`'s dead objects, `cleanup_dead`'s object work, the object
part of `CLEANUP_HINT`) is the registry epic's under the same answer; this slice takes the lifecycle state out of those paths.

**The deferred-work thread.** Answer 1's background kernel thread is ODV1's **`deferred::TEARDOWN`** (its own kind and thread, not the device
worker's: a teardown must not wait behind a 100 ms fence, and a fence must not wait behind a teardown; ODV1 1). This slice gives it its one item,
`ProcBody::teardown_work: deferred::Item` (ODV1 1.1: intrusive, in the body, queued with `queue_and_kick` from any context, allocation-free, run in
queue order; its `run` is the teardown, which frees the body last, so the worker never touches the item after). The thread runs under its census path
`teardown_worker`. Nothing waits for it but an `object_wait` on the process object's TERMINATED (an ordinary wait: no help, no lift, ODV1 1.4).

**1. The start in the record (5.4; closes P6 with TTB3's complete insert).** `ThreadStart` (`ksys/src/state.rs:14`) becomes a field of the user
part (TTB3), `start: Option<ThreadStart>`, written by the spawner before the record is inserted (A2, A5, H1). `U.starts`, `U.next_token`,
`take_token`, `new_start` are deleted; the kernel thread's argument is unused (0). `take_start` takes the field out of the **own** record with no lock:
after the insert only the thread itself touches it. The record is in the table, complete, before `spawn_prepared` makes the thread runnable.

**2. The first run (C1; `lifecycle.rs:user_thread_main`, `take_start`, `enter_token`, `entry_frame_of`).** Today one `bkl::lock` by hand from
`take_start` to the hand-off to `enter_user_frame`. New, as the slow return (OLF2 1): **one interrupts-off region with no switch point**, no lock:
take the start; publish the hart's `cur_pid`, `cur_as`, `attention_seen` (the word read before the marks, K6: P20 (b)); read `killed`, `stopped`, own
`stop_owed`; park if stopped (the region starts again after it) or leave if killed; `set_job` and the priority clamp (the job's maximum read under the
job's lock, LGS3; `late_clamp` as today); `fp::mark_present` (OLF2: own `THREAD`); the initial registers from the own record (`initial_regs` taken
under the own `THREAD`); `enter_token` (`install_token_of`, OLF2); the hand-off. "A kill that lands after the publication finds this hart published
and kicks it" holds as today.

**3. Where teardown runs.**
- The **last thread's `leave`** (`process_exit`, `thread_exit`, a fault with no handler, `exception_resume` KILL, a killed thread at its return) runs
  the teardown itself, as today: it is that thread's own end, it never returns, and no other call pays for it.
- **Every other teardown is queued to `deferred::TEARDOWN`**: a Created process killed (`request_kill`: OLF1 moved it `Created -> Dead`),
  a start that lost to a kill (OLF1), a kill made from inside the objects' cleanup (`user::destroyed`'s `Process` arm, ORG1: its `OBJ0` section goes
  here, so the arm takes no `OBJ0` and `object_cleanup` keeps only the exception arm's, OLF4). The work node is `ProcBody::teardown_work` (in the body,
  so the push allocates nothing, KT9); the body cannot be freed before the work runs (it leaves the table only in `teardown_take`, which the work
  runs). `process_kill` returns at once; the process object shows TERMINATED when the work has ended (answer 1: until then the process is `Dead`
  in its `state` word and `object_get_info`'s PROCESS topic says ENDED only once TERMINATED is raised, as today).
- `finish` (C2, the kernel-started process's joiner) waits for `AsCell::threads == 0` (OLF1) with no lock, then runs the teardown itself (it is a
  kernel thread whose only work this is).
- Deleted: `U.deferred_teardowns`, `U.deferred_runners`, `run_deferred_teardowns`, the second `any_state` of `request_kill_held`, `U.kernel_cleaning`,
  `UT.cleaning` (TTB3's field), `begin_cleaning`, `is_cleaning`, `end_cleaning`. T63's recursion guard and T308's deferral existed because a kill
  inside `cleanup_dead` ran a teardown inline; nothing runs a teardown inline now but a thread's own last `leave`, which is never inside a cleanup.
  `cleanup_due`'s read of `deferred_teardowns` (the `CLEANUP_HINT` computation at every section's end) goes with the field.

**4. The teardown's own steps (C3, C4; P9, P36).** `teardown` stops letting go and re-taking `OBJ0` (`bkl::release_all` ... `reacquire`); each step
takes what it uses:
- `teardown_take`: the process's `PROC` (OLF1: `-> Dead`; `live_tids`, `stacks`, `vmos`, `kernel_end`, `exc_channel` taken out), let go; the shard's
  `PROCS` for the remove; the job's member index under the job's lock (LGS3); the futex index (`forget_process_quiet`: buckets); the frame
  ledger's dying record (the memory epic's); `U.clocks` (lock-free, `ClockTable`); the CPU timers' subject end (`subject_gone` under the
  subject's `CPUTIMERS` bucket, ORG2).
- `teardown_objects` (5 holds today): the handle table drained a slice of 256 at a time under the process's `HT` (as today, `process.handles.lock()`
  per slice), each closed handle through the registry's close (the registry epic's locks); the kernel table's entries (`kernel_end`,
  `exc_channel`, the kernel's hold on the process object) removed under the kernel table's `HT`; the sweep's mark (`sweep_epoch`, T265, P9 (b): the
  epoch is the generation) and `request_pass_after(mark)` as the registry epic left them; `reap_closed_job_channels` (OLF4's job channels);
  `U.line` is gone (OLF1).
- `teardown_memory`: the cell back to `as_pool`'s lock-free stack (OLF1), after `wait_walkers` as today.
- `teardown_end` (P36, (b)). **The one order of the plan** (review minor 5; it supersedes the wording of JBO1 section 6 and LGS3, which name the same
steps without TERMINATED's place): (1) credit the process count (LGS1's exact counter); (2) release the process's use of the job's record (the record
lives: the job object holds a use while the job's `direct` count is above 0, JBO1); (3) sync NO_PROCESSES for the job and its ancestors (LGS3's
lock-free check: one job object's `OBJ` per level whose flag changes, none otherwise); (4) the process object's TERMINATED under its own `OBJ`;
(5) last, the job's `direct` down (JBO1: at 1 -> 0 the structure reference is released, which may destroy the job object through the dying list, so
it comes after every step that signals the job object). No lock is held across steps: the facts a reader can see appear in that order (the counts back,
the use gone, the job's signal, then the process's), which is what "a count of 0 is never seen while a job record a process held lives on" asks, and a
waiter woken by TERMINATED already sees NO_PROCESSES.

**5. The CPU-clock timer lists: the registry epic's (ORG2).** ORG2 split `TimerSet::cpu` into 64 buckets under the class `CPUTIMERS`
(after `TIMERQ`, before `AS`, taken in the timer interrupt) and deleted E1's fallback arm and E3's `bkl::ensure`. This ticket only moves the
two callers of `subject_gone` it owns, a thread's last `leave` and `teardown_take`, to the new teardown steps above: one bucket take each,
with no `OBJ0` and no other lock held. (The planner of this epic proposed a list per subject under a class `CPUQ`; the plan chose ORG2's buckets
because the registry epic runs first and needs no thread record. Do not build `CPUQ`.) **E4** (`probe::*`, test builds) is the last epic's.

**Two-step pairs.** P6 (1); P24 (ORG2); P9 ((b) for the sweep, the use count held to `teardown_end` for the member index, as today); P10, P11 (OLF1's state word,
the deferral now a push); P20 (2); P36 (4); P33 (`CLEANUP_HINT`): its teardown part is deleted; its object part is the registry epic's.

**Allow-list.** `OBJ0` rows removed: `PROCESS_EXIT`, `PROCESS_KILL`, `THREAD_EXIT`, and `thread_end` (ORG5's path of a thread's end and a
teardown) (4). `THREAD_YIELD` left with ORG5. `OBJ0 timer_interrupt` is relabelled `to go: ODL1`: with ORG2's E1 and this ticket's E2 gone, its only
takes are the test builds' timer probes (E4), which ODL1 converts. **Added** (moved takes, amendment (j)): none: a teardown moved from `thread_end` to
`teardown_worker` takes `OBJ0` before this ticket and nothing of a covered class after it (its burials' `AIA`/`IOMMU` are on `object_cleanup`, nested,
`exception 3, OD337`); a covered class the gate shows on `teardown_worker` means this PR is not done. The `OBJ0` Sites count falls by the lines
removed (C1's `bkl::lock`, the 3 `with_state` lines; C3's re-take; C4's holds; D2's `run_deferred_teardowns` 3 and the cleaning guards; D4's second
`any_state`; E2's 1; the `Process` arm's section; E1's and E3's went in ORG2).

**Requirements from other epics (fix plan, 2026-12-08).** Collected from the planners' cross-epic notes and the review; each is part of this ticket.
- **The teardown worker** (ODV1's `deferred::TEARDOWN`, its own kind) takes this ticket's teardowns as the intrusive item
  `ProcBody::teardown_work`, with no allocation. `teardown` no longer calls `iommu::drain` (ODV1 removed it).
- **The grace period**: a process body and its `HtCell` are dropped only after the grace period the teardown waits for its address space (PT2), which
  ORG3's collector relies on.
- Its suite tests run ORG5's `census_noise()` in their window.

**Acceptance, written first.**
- Host: `kcore/tests/proc_state_model.rs` (OLF1's) extended with the teardown pushed to a worker: a killed Created process is torn down exactly
  once whoever wins (the killer's push, a racing start's loss, two killers). Negative control: push on both the killer's and the start's side.
- Suite `a_thread_runs_only_after_its_record_is_complete` (P6): 10,000 spawns on two harts, each new thread reading its own start at once; never a
  missing start. With the negative control feature `fault-start-after-wake` (the wake made before the start is written) it fails.
- **The exception room's reserve-then-install** (ORG4 follow-up, INVARIANTS `HT`): `cover_one` and `room_ensure` (the room a covered process's new thread
  or first thread gets) still lean on `OBJ0` for the pair "reserve the room, install it" when run outside `thread_spawn` and `process_start`. When this ticket
  takes `OBJ0` off `thread_spawn`/`process_start` that is a real race: make the pair one step under the table's own lock or retry (OLF4's spawn rule), delete
  the INVARIANTS sentence that says it leans on the section, and add the suite test named in OLF4's acceptance.
- Suite `lifecycle_calls_take_no_global_lock`: 200 rounds of `process_create`/`process_start`/`process_kill` of a running and of a Created
  process, `thread_spawn`/`thread_exit`, `process_exit`, and 50 yielding threads killed: zero `OBJ0` on those paths and on `thread_end` and
  `teardown_worker` (census cells). Fails today.
- Suite `process_kill_of_a_created_process_returns_before_its_teardown`: the call returns; the process object's TERMINATED is raised later (the test
  waits for it); `object_get_info` says ENDED only after it.
- The kill, exit, job, exception, CPU-clock, `bomb` and leak suites stay green (the leak oracle at the end of each boot sees nothing left).

**Review.** **Fable**, in this PR. **PR.** One PR into `epic/obj0-lifecycle`.

(blocks: OLF4)
