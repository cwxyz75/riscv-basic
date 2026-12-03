---
id: OBJ0
kind: slice
title: The object-finish epic (umbrella): a timer object with CPU clocks, user packets on ports, a precise WRITABLE, shared futexes, display names, a complete mapping record
area: kernel
horizon: long
complexity: H
change_risk: H
epic: object-finish
refs: [KERNEL-V1-SPEC, OS-ARCHITECTURE, SCHED-SMP-SPEC, OD255, OD265, FZ1, SIG4, TESTING, docs/prompts/object-finish.md]
---

**Purpose.** A review of the object model (2026-12-02/03), made against what Linux, NT, Fuchsia, FreeBSD and QNX do, found the
core sound (handles, rights, signals, channels, sockets, ports, VMOs and pagers, process, thread, job, exceptions, interrupts,
IOMMU domains, PI futexes) and found a short list of primitives that a real OS has and this kernel lacks, plus two places
where an object's behaviour is weaker than the real-OS rule. This epic builds them before the freeze (FZ1 is `blocked_by` this
item), so the freeze review sees the whole kernel once. The owner's answers (2026-12-03) are in `docs/prompts/object-finish.md`,
"The owner's answers", and OD265; every engineer reads that addendum with `engineer.md`.

**The ABI rule (OD255, unchanged).** The OS has no users: until FZ1 a call changes in place, and each PR that changes the ABI
bumps the ABI version once (a breaking change is a major bump). A removed call is deleted, no stub.

## The children, in order, and why

| # | Item | What | Size (lines of diff) | Review | Blocked by | Why here |
|---|---|---|---|---|---|---|
| 1 | OF1 | The timer object: create, set (absolute monotonic deadline, optional period, slack), cancel; an expiry count; a level signal a port can bind. The first step measures what expiry costs | 1200-1800 | **Fable**, own PR | none | Every later signalling and timing feature (SIG4) stands on it; it is the one that may need a new path into the object domain |
| 2 | OF2 | CPU-time clocks for timers: the thread's and the process's | 800-1200 | **Fable**, own PR | OF1 | It uses OF1's `clock` argument and puts a hook in the scheduler; highest change risk of the epic, so early |
| 3 | OF3 | Ports and channels: user packets (`port_queue`), the O(1) oldest-first ready list (T220), WRITABLE means "room for a maximum-size message" (T28), and the services stop polling | 1200-1800 | **Fable**, own PR | OF2 | One ABI bump for the wake paths: the port record grows and a signal changes meaning (a major bump) |
| 4 | OF4 | Shared futexes in the kernel (T74): the SHARED flag, a (VMO, offset) key, `futex_requeue`, a bitset wait and wake, shared PI futexes with owner-died | 1200-1800 | **Fable**, own PR; **smoke by hand after** (covers OF1 to OF4) | OF3 | The kernel half; the libc half cannot start without it |
| 5 | OF6 | Display names: a NAME topic and `object_set_name` for the kinds that matter, with the rule that they are for display only | 700-1000 | default | OF4 | Small and independent; late so that it adds to a settled `object_get_info` |
| 6 | T208 | The mapping record: `process_map_info` becomes a versioned record with the VMO's koid, flags and committed pages; the guard gap of ANYWHERE; code written at one address and run from another | 800-1200 | **Fable**, own PR | OF6 | Its record shares `object_get_info`'s conventions; the instruction-cache call is a contract change |
| 7 | T310 | A process's thread set, and the sweep for quadratic paths | 400-800 | default | T208 | Process records; independent of the rest |
| 8 | OF5 | The libc half of shared futexes: process-shared mutexes, condition variables, semaphores, barriers, read-write locks, robust mutexes, `pthread_cond_broadcast` by requeue; `rt::start_arg` per thread (T244) | 800-1200 | default | OF4 | The acceptance of OF4 from user space; Open POSIX is the oracle |

The chain is linear because every child touches `abi/`, `rt::sys`, `init/src/bin/suite.rs`, `abi_conformance.rs`,
`syscall-tests.tsv` and SYSCALLS.md. The numbers OF5 and OF6 are not the order: the table is.

## How each is checked (TESTING rule 8)

| Item | Host (logic) | Suite (syscall behaviour) | QEMU only for the machine |
|---|---|---|---|
| OF1 | `kcore/tests/timer_model.rs` (random set, cancel, close, expire and clock steps against a reference with a virtual clock; the expiry count and overrun exact), shuttle for expiry against cancel and close, mutation-checked | `timer_fires_after_its_deadline`, `a_periodic_timer_counts_missed_expiries`, `a_closed_timer_never_fires`, quota and creation-policy rows | one timer of 1 ms on each hart in the kernel-only boot: the interrupt path fires on the hart it was armed on, and after a hart goes offline |
| OF2 | `kcore/tests/cpu_clock_model.rs` (a thread and process CPU clock against the scheduler model: a timer fires within a stated lateness of the CPU time, not of the wall time; suspended time does not count) | `a_cpu_timer_fires_after_the_cpu_time_not_the_wall_time` (a spinning and a sleeping thread), `a_process_cpu_timer_counts_all_its_threads` | the lateness bound at four harts (kernel-only boot) |
| OF3 | `kcore/tests/port_model.rs` (user packets and bindings in one FIFO: oldest first; P1: the ready list equals the scan after every step; the packet charge exact), `kcore/tests/channel_model.rs` (WRITABLE exactly when the queue has room for a maximum message and a free slot) | `port_queue_*`, `a_port_reports_the_oldest_ready_first`, `a_writable_channel_takes_a_maximum_message`, the services' tests with the timer poll removed | none new |
| OF4 | `kcore/tests/futex_model.rs` (shared keys: two spaces, one VMO; requeue and bitset against a reference), loom for wake against requeue against destroy, owner-died on a shared PI word | `shared_futex_wakes_across_processes`, `a_private_or_cow_mapping_refuses_the_shared_flag`, `requeue_moves_waiters`, `shared_pi_owner_death` | none new |
| OF6 | `kcore` tests for the name type; `ksys/tests/info_calls.rs` rows for the NAME topic | `names_are_set_and_read`, `a_name_with_control_characters_is_refused` | none |
| T208 | `ksys/tests/info_calls.rs` and a `process_map_info` record test (every size and tail case) | `process_map_info_reports_koid_flags_committed`, the guard-gap test, the icache-call test | none |
| T310 | `ksys` test that a process's tid set equals the scheduler's after random spawns, exits, kills and detaches; the count-based complexity check | the 800-thread kill time check | none |
| OF5 | host-compiled C programs that print the same transcript on Linux | the Open POSIX `pthread_mutexattr_setpshared`, `pthread_condattr_setpshared`, `sem_init`, `pthread_barrierattr_setpshared`, `pthread_rwlockattr_setpshared` and robust-mutex tests, through `scripts/posix_tests.py` | none |

## What "done" means for the epic

1. Every child is merged into `epic/object-finish`, its acceptance is met, and each has had the review its row names. The
   checkpoint smoke after OF4 is green. The closing gate is the epic's pull request into `main` (it runs the epic gate);
   **nobody starts a smoke by hand before opening it** (owner, 2026-12-03).
2. `SYSCALLS.md`, `INVARIANTS.md` (the new NM1), `syscall-tests.tsv` and `abi-conformance` describe what was built; each ABI
   change has its OD entry; each owner-approved spec amendment has been appended in its carrying PR.
3. The manager closes every child and this umbrella in the closing commit (`work.py done`), then updates FZ1's `blocked_by`
   (done in the planning PR: FZ1 waits for OBJ0).

## Spec amendments (planned; **not yet approved**: spec files are the owner's)

The manager asks the owner for approval of the text before the carrying PR; nothing under `docs/specs/` is written without
it (CLAUDE.md). The owner's answers (OD265) are the substance; each amendment is dated and appended, never a rewrite.

| Spec, section | Change | Carried by |
|---|---|---|
| KERNEL-V1-SPEC 3.5 or 3.6 (a new table) | the timer calls and the CPU clocks | OF1, OF2 |
| SCHED-SMP-SPEC 4.11 (timer slack) | a timer has its own slack; coalescing applies to it | OF1 |
| OS-ARCHITECTURE 5.2, 5.3, 5.4 and W-SPEC 2, 3 | the timer object (the table already lists "Event / timer"); user packets on ports; WRITABLE means room for a maximum-size message | OF1, OF3 |
| SCHED-SMP-SPEC 5.7 and OD68's "private only" | shared futexes keyed by (VMO, offset); requeue; bitset; shared PI | OF4 |
| KERNEL-V1-SPEC 3.2 or a new subsection | display names: **for usability only; no kernel or OS mechanism may rely on a name** (INVARIANTS NM1) | OF6 |
| KERNEL-V1-SPEC 3.5 (`process_map_info`) and 4.5 | the record's words; the instruction-cache call | T208 |

## Left out on purpose

- **One lock for the object domain (T70).** Linux and NT dropped their global dispatcher locks long ago; this is a scalability gap,
  not an object-model one, and it waits for T267's measurement.
- **Wall-clock (REALTIME) timers.** The wall clock is `clockd`'s: libc re-arms a monotonic timer when the clock steps. That differs
  from Linux, where the kernel owns it; it is recorded in OD265.
- **A job's CPU clock** (NT's job time limit), `futex_waitv` (waiting on several futexes), and robust futexes for non-PI mutexes
  (a robust mutex is a PI futex in libc, OF5).
- **T256, T268** (soundness and scheduler overhaul): not object-model work.
- **The userland signals** (SIG4) depend on OF1, OF2 and OF3 and are deferred by the owner.
