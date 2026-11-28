# Review findings: what became of them (2026-11-18)

A record, append-only. For every review in `docs/records/reviews/`, where each finding went: **fixed** (in the PR named,
according to that PR's commit message), **tracked** (a work item in `work/` holds it), **design input** (the review was a
recommendation that a spec absorbed), or **not recorded** (no commit message, work item or record says what happened).
"Fixed" here is what the merge commits say; it was not re-checked against the code for this record. The not-recorded
findings are collected in work item T150, to be checked against the code and then closed, fixed or turned into items.

Built from the merge commits of the reviewed PRs, the old roadmap (`roadmap-2026-11-18.md`), the old Resolved table
(`done.md`, R-rows) and the work items as of 2026-11-18.

| Review | Fixed | Tracked | Design input / other | Not recorded |
|---|---|---|---|---|
| `2026-11-14-design-review.md` (D1-D18) | D1 (slice W), D3 (slice V), D5 (slice I), D6 (slice DM), D7, D8, D11, D12 (slice R), D9 (slice T), D10 (slice SD), D13 (slice A), D14 (T55, PR 94), D4 (S9) | D1 remainder and D17 (T60, T61; L21), D2 (SCHED-SMP-SPEC, `L` items), D9 remainder (T1, T13), D10 remainder (SD4), D11 remainder (T30, R4) | D15 (entropy: OD108; wall clock: Q-OS11) | D16 (NO_MEMORY overloaded, no cancel), D18 (VMO child, resize, page source; lifetime by scanning) |
| `2026-11-14-wake-path-design.md` | | L21 (what W left) | The basis of W-SPEC and OD80 | |
| `2026-11-14-security-review.md` (bugs 1-4, suspicions 5-10) | 1, 2, 4 (PR 108) | 3 (T60) | | suspicions 5 (object ids wrap), 6 (infallible kernel allocations on user paths), 7 (long BKL holds at teardown; partly T11, T76), 8 (`debug_stat` is ambient; partly T2), 9 (memfsd fairness; partly T30), 10 (frame overcommit) |
| `2026-11-14-smp-review.md` (1-6) | 1 (R21), 2 (R22), 3 (R26), 4 (T65, scheduler task 4) | 5 (T66), 6 (T40) | | |
| `2026-11-14-slice-i-aia.md` (1-6) | 1 to 5 (PR 106) | 6 (T59) | | |
| `2026-11-14-task8-priority-authority.md` (1-6) | 1, 2, 3 (PR 132) | the launcher policy and unrestricted jobs (T80) | | 4 (`thread_set_sched` on a fresh handle answers BAD_STATE), 5 (`max_prio` 0 against PR1), 6 (error order; the root's budget) |
| `2026-11-15-filesystem-survey.md` | | | The basis of FS-SPEC | |
| `2026-11-15-growable-heap.md` (1-10) | 1, 2, 3, 4, 7 (PR 133) | 3 remainder (T81), 8 (T82) | | 5 (lock-order checker coverage of `HEAPS`), 6 (idle harts take the BKL on every wakeup; partly L12), 9 (panic while `HEAPS` is held), 10 (first-fit latency) |
| `2026-11-15-s8-network.md` (1-15) | 1 to 4, 8, 9, 10 and parts of 12, 13 (PR 139) | 5, 6, 7, 11, the rest of 12 and 13, 14, 15 (T88) | | |
| `2026-11-15-s9-step1.md` (1-15) | 1 (P8), and the P1, P2, P5, P7 corrections (PR 144); 14 (T91, R28) | | | which of 2 to 13 and 15 the "tighter P1/P2/P5/P7, corrected result" covers is not itemised |
| `2026-11-15-s9-step4b.md` (1-13) | 1 to 4, 7 (PR 150) | 5, 6, 8 to 13 (T98) | | |
| `2026-11-15-s9-step5.md` (1-13) | 3, 4, 6, 8, 9 and the warnings of 1 and 7 (PR 152) | 1, 2, 5, 7, 10, 12, 13 (T99 item 7) | | 11 (spec and bookkeeping out of step: partly the S9-SPEC revision note) |
| `2026-11-15-task10-klock-park.md` (1-8) | 1, 2, 3, 4, 7, and the PK1 part of 5 (PR 136) | 8 and the stand-ins (T85) | | 5 (the controls accept any panic), 6 (`Held` looser than the table: partly T85 item 5) |
| `2026-11-15-thread-spawn.md` (1-9) | 1, 2, 4, 5, and the caller-stack part of 7 (PR 134) | 3, 6, 9 (T83) | | 7 remainder (error order against SYSCALLS), 8 (`find_gap` is linear) |
| `2026-11-16-doofs-slice.md` (1-15+) | 1 to 7, 9, 12 (PR 177) | the rest (T117; 15 partly T109, T115) | | |
| `2026-11-16-l11b-scheduler.md` (1-13) | the findings PR 167's message lists (class-aware pull and push, one mark per thread, ...) | the rest (T107) | | which of 5 to 13 were fixed is not itemised in one place |
| `2026-11-16-l12-step1.md` (1-9) | 1, 2 and the double-dispatch and stale-transit asserts (PR 168) | 6 (T108) | | 3 (models and suite do not cover the change), 4, 5, 7, 8, 9 |
| The independent review of 2026-11-17 night (no file; spawn, signal, terminal, attribute work) | its fixes (PR 229) | the rest (T148; policy item 5 is Q-SIGINT) | | |

## T150: the findings checked against the code (2026-11-28)

Every finding listed above as not recorded was checked against the code of `epic/stability` at 58200acf, after T285, T289, T290
and T259. A fresh-context Opus pass read each review document, and the engineer checked each disposition again.

- **Fixed**: the commit that fixed it, or "T150" for this change.
- **Overtaken**: the code it describes was redesigned.
- **Accepted**: still true, but harmless or intended, with the reason.
- **Tracked**: an open work item holds it.
- **Owner**: a question of semantics or policy, recorded in `work/Q-REVIEWLEFT.md`.

Files are named as they are at 58200acf.

T150 fixed three still-live defects. Each was first shown by a check that failed on 58200acf:

- **`thread_info` and `process_info` with `which` 1 could panic the kernel.** `KernelMachine::read_cpu`
  (`kernel/src/user/calls.rs`) listed the threads' CPU times with an infallible `Vec::push`. That is class R, outside `nofail`, so a
  heap refusal was a kernel panic.
  - Fix: the list is reserved first, and a refusal is NO_MEMORY.
  - Check: the scenario "process cpu times" of `kernel_allocation_failure_sweep` (the guest half of `make os-allocfail`) panicked
    at n=1 in `process_table_locked`, with "memory allocation of 64 bytes failed".
- **`resource_dtb` could panic the kernel.** `scrubbed_dtb` (`kernel/src/user/trap.rs`) copied the device tree with an infallible
  `to_vec`, although its caller's comment said "`None`: no memory".
  - Fix: the copy is reserved first, before the VMO is made, and a refusal is NO_MEMORY.
  - Check: the sweep scenario "resource dtb" panicked at n=1, with "memory allocation of 10794 bytes failed".
- **A fatal kernel trap printed nothing.** `fatal` (`kernel/src/arch/riscv64/trap.rs`) broke the console lock and then wrote
  through `Console`. Since ff9048c7 (PR 566), `Console` returns early once the lock is broken. So "unexpected trap" and "page fault
  refused" ended the run with a failing status and no `##PANIC` line.
  - Fix: `fatal` writes through `PanicConsole`, as the panic handler does.
  - Check: a new `fatal-trap-demo` kernel boot in `make os-boot-test-overflow` (soak tier). With the old writer it reports "no
    ##PANIC containing 'unexpected trap'".

The epic's smoke repeats none of these three checks:

- The fatal-trap boot is soak tier.
- The two sweep scenarios run only in `os-allocfail`, an overnight target, because the suite skips the sweep unless the kernel is
  built with `fault-alloc`.

The engineer ran each check by hand on T150's branch (PR 634): it failed before the fix and passed after. The soak and the overnight
runs repeat them only when the owner asks for those runs.

The rows `syscall-tests.tsv` gives for the new NO_MEMORY of `process_info` and `thread_info` were chosen by `syscall_tests.py`'s
heuristic, which picks a test that calls the syscall and mentions the status. The tests it named do not reach this NO_MEMORY. The
real check is the sweep scenario above, which calls `sys::process_cpu_ns`, so the generator cannot pick it.

| Review | Finding | Disposition | Evidence |
|---|---|---|---|
| design | D16 | Accepted; the rest is owner | OD135 and KERNEL-V1-SPEC 4.7 keep one NO_MEMORY for both a job limit and an exhausted machine. OD161 (T285, PR 627) narrowed it to real exhaustion. Cancel is by closing the reply channel and by deadlines (SCHED-SMP-SPEC Q6), plus `thread_interrupt` (T56, SYSCALLS). Left for the owner (Q-REVIEWLEFT 5): S9-SPEC open point 6's QUOTA status, and whether a protocol says what a timed-out request did |
| design | D18 | Fixed | OD133. Resize: 9a153fd7 (MM6, PR 369). Children: 74020e35 (MM8, PR 372). Page source: d4f60deb (MM9, PR 381). Lifetime by reference count instead of scanning: 1c70292a (L15, PR 334; `Vmos::retain` and `release` in `kcore/src/aspace.rs`) |
| security | 5 | Fixed | 98054ecb (AB3, PR 325, OD130): 64-bit generations, a slot retired at its last one, and koids that saturate (`kcore/src/object.rs`). INVARIANTS CNT1, `kcore/tests/counters_cnt1.rs` |
| security | 6 | Fixed; the rest is tracked | Fixed by KT9 ad5a830f (PR 292), T177 (PRs 517 to 567, closed in c4443b06), the sliced root scan dd48ea2a (PR 469), the stack free push 9638fef3 (PR 630) and the class-R reserve (INVARIANTS K6). Two class-R sites were still live; T150 fixes them (above). The class-N remainder is tracked in T257 (the `heap::nofail` sites) and T268 (the scheduler's maps) |
| security | 7 | Fixed; a remainder accepted | T11 was closed by L20, 042a12a1 (PR 447): syscalls take the object lock, not the BKL. T76 was closed by T206 (PR 469). Teardown runs in chunks without the big lock (c1f461e9, L19, PR 418), and unmap is chunked (b9d4c8b3, T207, PR 544). Accepted: each `PageTable::unmap` still rescans its leaf table for emptiness (`kcore/src/pagetable.rs`). That is a constant factor bounded per chunk (`TEARDOWN_CHUNK`, 64 PTEs, times 512), not a hold that grows with the space |
| security | 8 | Fixed; a remainder is owner | `debug_stat` needs a debug resource: 8461ef53 (HD4, PR 435). `object_info` returns the koid, not slot and generation (PR 325; OD55). The koid is a global creation counter, so it is a low-grade activity channel: Q-REVIEWLEFT 6 |
| security | 9 | Owner | memfsd's `POOL` (200 connections, 2 MiB) is still shared by every connection, because no program gets a memfsd account (`init/src/bin/memfsd.rs`). The `Account` op exists since b323bce5. Whether the launcher should open one per program is policy: Q-REVIEWLEFT 3 |
| security | 10 | Owner; partly tracked | The review's scenario (two launcher programs) is bounded today by the `apps` job inside the session job (`init/src/session.rs`). Overcommit as such is not bounded: some memory has no limit, and a lazy first touch that finds no frame ends the toucher. Q-REVIEWLEFT 4; the page-table part is in T263 (2) |
| task 8 | 4 | Fixed | 533163ac (EX1, PR 379) and 7f73d873 (T177 PR 3a, PR 519): the spawner registers the tid before the handle is returned (`ksys::thread_registered_by_spawner`), so `thread_target` finds a thread that has not run yet. T150 drops the stale "or has not started" from SYSCALLS `thread_set_sched` |
| task 8 | 5 | Accepted; the spec is owner | 277d4be1 (PR 132) chose a floor: a job with maximum 0 runs its threads at 1 (`clamp_prio` in `ksys/src/thread.rs`, SYSCALLS `job_set_sched`). T150 states the floor in INVARIANTS PR1. SCHED-SMP-SPEC 4.9 has no floor: Q-REVIEWLEFT 2 |
| task 8 | 6 | Fixed | The root's budget: 277d4be1 (PR 132) refuses an `rt_budget` above the 100 ms window for every job (`kcore/src/job.rs`). The error order: in T150, `ksys::job_set_sched` checks a zero weight and an overlong budget before the handle, as it already did for `max_prio` 64 and weight 65537. `job_set_sched_rows` in `ksys/tests/proc_calls.rs` failed on 58200acf (ACCESS_DENIED for weight 0 without SET_LIMITS). SYSCALLS now gives the order |
| growable heap | 5 | Fixed | b83f52d4 (task 10, PR 136): `HEAPS` is a `klock::Spin` of class HEAP (`kernel/src/heap.rs`, `with_heaps`), and the magazine paths call `bkl::check_use(Class::Heap)`. Every ordered pair is checked since T288 (d88f5067, PR 624) |
| growable heap | 6 | Fixed | bedfa19f (L12 step 1, PR 168) gates the idle safe point on the lock-free `heap::needs_service`. 042a12a1 (L20, PR 447) runs it under `irq::off`, with no big lock (the idle loop in `kernel/src/thread.rs`). `grow` takes `KPT` and the frame lock (T224). T150 updates the wording of INVARIANTS K6 |
| growable heap | 9 | Accepted | The panic path takes no lock and allocates nothing: the panic handler in `kernel/src/main.rs` runs `console::break_lock`, then `testlog::panic` into `PanicConsole`, then `finisher::exit`. So a panic with `HEAPS` held still prints and exits. The fatal-trap path printed nothing at all; T150 fixes that (above) |
| growable heap | 10 | Fixed in part; the rest is tracked | c4f1b10d (MM4 part 2, PR 336) serves requests up to 2 KiB from per-hart slabs. The first-fit remainder goes with `linked_list_allocator`: T271 (5), OD154 |
| S9 step 1 | 2, 3, 4, 12 | Fixed | 7ddcfc92 (PR 144) corrected the result text (`docs/records/S9-STEP1-RESULT.md`). (2): 4 objects per stream. (3): both P7 figures. (4): the P4 caveat that the hand writes 1 KiB pieces. (12): `-smp 1` and `-smp 4` only |
| S9 step 1 | 5 | Fixed | PR 144: P5 queues 32 KiB toward the client and closes the hand before the ledger checks (`init/src/stream_proto.rs`). A kill in the middle of a transfer came with T233 (PR 501, `a_kill_storm_on_a_stream_loses_no_range`) |
| S9 step 1 | 6 | Accepted | A test gap, not a defect. The P2 loop still bounds attempts at 3 to 60. The one-shot-plus-timer retry that the review asked for is built in netd: 0b8cc273 (S9 step 4b, PR 150; `init/src/bin/netd.rs`, 20 ms doubling to 500 ms). No test drives that path; accepted as coverage |
| S9 step 1 | 7 | Fixed in part; the rest accepted | PR 144 tightened the bound to 24 to 40 KiB (`stream_proto.rs`). An exhausted system budget that landed inside that 16 KiB window would still pass, but the 64 KiB fill that follows would catch it (the engineer's argument) |
| S9 step 1 | 8, 13 | Fixed | PR 144. (8): P7 asserts the pair and stall counts (`stream_proto.rs`, `(64..=200)` and `(1..=3)`). (13): P4 has a 10 s deadline per round and checks the wait |
| S9 step 1 | 9 | Fixed in part; the rest accepted | PR 144 made the charge exact (`c1 == c0 + 128 KiB`). Two test gaps remain, neither a defect: no lower bound after the peer exits, and no measurement across `handle_duplicate` |
| S9 step 1 | 10 | Fixed | 0b8cc273 (PR 150): netd's `admit_socket` refuses a duplicate, and a socket shut before it was sent. `net_stream_quotas_and_bad_handles` sends a real duplicate |
| S9 step 1 | 11 | Fixed; the rest is tracked | Notices go through `Core::send`, which holds a NO_MEMORY message and retries it (`rt/src/service.rs`), and PeerFin is sent before the shutdown (PR 150). A second notice while one is held still closes the channel: T98 (10) |
| S9 step 1 | 15 | Tracked | S9-SPEC 5 and 14.3 name `##BENCH stream_pipe_1mib` and `stream_pipe_wakes`, which nothing emits. T150 adds them by name to T102 (3), the step 8 benchmark leftovers |
| S9 step 5 | 11 | Fixed; the rest is tracked | The netsup and rngd points were fixed before the squash, a4fdd47b (PR 152). rngd was later redesigned (IOMMU11, PRs 601 and 602). The spec deviation (a one-page secret VMO, against the environment) is T99 (1), which S9-SPEC's revision note points to |
| task 10 | 5 | Fixed | The park controls match "PK1" in the payload: b83f52d4 (PR 136), then d88f5067 (T288, PR 624; `is_caught` in `kcore/tests/park_concurrency.rs`). In T150 the Spin control (`klock/tests/spin_concurrency.rs`) also requires its own "updates were lost" assertion. Mutation check under loom: with a different expected message the control fails with "caught by another panic". Control 3 is still a PK1 variant; that is accepted, because the Sched2 models check PK2 (INVARIANTS) |
| task 10 | 6 | Fixed; one part accepted | PR 136 refuses a third RQ lock (`most_at_once` in `klock/src/lib.rs`). PR 624 makes the release strict for every class but UART. `work/T288.md` accepts that `note_acquire` pushes after a failed check: the probe's own release pops it |
| thread_spawn | 7 (the rest) | Overtaken and fixed; a remainder is owner | The `wide(0)` check went with 64-bit handles: 9b8c220b (AB1, PR 324). b0ab9896 (PR 134) made the priority default 10 in both places. In `ksys` the order matches SYSCALLS error by error. But the kernel's NO_MEMORY for thread ids and the kernel stack comes before every other check, by KT9's design (`thread_spawn` in `kernel/src/user/calls.rs`), against the order SYSCALLS gives: Q-REVIEWLEFT 1 |
| thread_spawn | 8 | Accepted | SCHED-SMP-SPEC 5.3, corrected in PR 134, says `find_gap` is linear in the regions after the hint, bounded by the thread limit. Only the kernel's stacks live in the arena (OD157 (1)). The comment on `stack_place`'s retry (T259, PR 632) accepts its cost as the process's own, and the audit of quadratic sweeps is T257 (T192) |
| L11b | 5 | Fixed | 35c9e933 (PR 167): `spawn_on` and `set_priority_on` refuse priority 0 (`kcore/src/sched_smp.rs`), tested in `kcore/tests/sched2_kernel_walk.rs`. The single-hart `Sched2` paths still accept 0, but the kernel never passes 0, since a donated priority is at least the base (the engineer's argument) |
| L11b | 6 | Fixed in part; the rest is tracked | PR 167: a migrated thread keeps its slice (`Enq::Migrated`). That it goes to the back of its level is T268 (T107 (4)) |
| L11b | 7 | Fixed in part; the rest is tracked | PR 167 indexes thread to level, and 0f5c999c (PR 461) pulls only from overloaded harts. The scans over pinned threads and the RoundRobin queue are T268 (T107 (5)) |
| L11b | 8 | Tracked | PR 167 added tick-time `balance`. The 100/50/50 split of three equal threads on two harts is T268 (T107 (3)), the fair class under OD150. No thread starves |
| L11b | 9 | Fixed | PR 167: `mark` checks `is_online`, and `join_scheduler` sets the hart online before its first reschedule (`kernel/src/thread.rs`) |
| L11b | 10, 11 | Tracked | T268: T107 (2) is the `rr` flag; T107 (6) and (8) are the round-robin build's strict RT band and `class_name`. T150 points SYSCALLS' `thread_set_sched` at T268 instead of "TIDY-UP T107" |
| L11b | 12 | Overtaken; the rest is tracked | Late timers on a secondary hart went with the tick: be12a407 (L13b, PR 273), where every hart programs its own Sstc one-shot. A timer-woken thread still skips placement: T268 (T107 (7)). It is not a lost wake, because `tick_on` settles it |
| L11b | 13 | Overtaken | kcore has been built at opt-level 2 in the dev profile since 85a5b221 (PR 61). On 2026-11-28 `sched2_smp_model` ran its 6 tests in 1.8 s |
| L12 step 1 | 3 | Fixed in part; tracked and accepted | (a) The executing-thread reference is modelled: bedfa19f (PR 168; `kcore/tests/sched2_kernel_walk.rs`, `rq_concurrency.rs`). (c) A negative-control kernel for TR1 is T268 (T108 (8)). (d) The spinning kernel thread was overtaken by L13. (b) and (e) are accepted as coverage: `rq_concurrency.rs` (shuttle, with a "marked but no IPI" quiescence check) covers the per-hart locks and the poke order, and `sched_transit_g4.rs` (PR 266) and the random walks cover the named transit cases |
| L12 step 1 | 4 | Fixed | bedfa19f (PR 168): `switched` is called on the no-switch fast paths (`reschedule_fast`, `timer_interrupt` and `yield_fast` in `kernel/src/thread.rs`) |
| L12 step 1 | 5 | Tracked | T268 (T108 (9)): `a_wake_preempts_a_lower_priority_hart` accepts two thirds of the wakes as IPIs |
| L12 step 1 | 7 | Accepted | `wake_many` counts `WAKES` in one scheduler-lock hold and wakes in the next, so a concurrent wake can make it over-count. It is only a statistic: its one reader is `debug_stat(2)` in the suite's ping-pong baseline, which logs it and asserts nothing |
| L12 step 1 | 8 | Fixed | In T150 the reschedule IPI's lock-taking paths service the heap, and its quiet return to user mode requires the heap not low, as the tick's paths do (`ipi_trap` in `kernel/src/arch/riscv64/trap.rs`). INVARIANTS K6 lists both |
| L12 step 1 | 9 | Fixed | PR 168 updated K1 and K5. In T150 the `kernel/src/bkl.rs` header and item 1 of the INVARIANTS lock order no longer say the lock is taken at every trap or is reentrant per hart, and SYSCALLS' paragraph on syscalls under the big lock now describes L20 |

**Count: 48 findings, none left without a disposition.** A row is counted under its first disposition. So "Overtaken; the rest
is tracked" counts as overtaken, and "Accepted; the rest is owner" counts as accepted.

| Disposition | Findings |
|---|---|
| Fixed | 20 |
| Fixed in part, the rest accepted, tracked or owner | 13 |
| Overtaken | 2 |
| Accepted | 6 |
| Tracked | 5 |
| Owner | 2 |

- T150 changed code, tests or reference documents for security 6, task 8 findings 4 to 6, growable heap 6 and 9, task 10 finding
  5, L11b 10, and L12 step 1 findings 8 and 9.
- Still-live stability defects: three. All are fixed here: the two allocation panics and the silent fatal trap.
- Questions for the owner: six, in Q-REVIEWLEFT. They come from security 8 to 10, task 8 finding 5, thread_spawn 7 and D16.
