---
id: SGN1
kind: slice
title: "Kernel: thread_suspend can stop a thread only at its return to user code, and a thread can get a handle to itself"
area: kernel
horizon: long
complexity: M
change_risk: H
epic: signals
blocked_by: [FA0]
refs: [SGN0, OD432, KERNEL-V1-SPEC, INVARIANTS, SYSCALLS]
---

## Today

- `thread_suspend` raises a count and returns. A running thread parks as it returns to user code. **A blocked thread parks at the head of its wait** (`suspend_blocks`, `kernel/src/thread.rs:3137-3165`), before it looks at the interrupt flag, and raises SUSPENDED there.
- `thread_write_state` is BAD_STATE unless the thread is parked at the return to user code (`ksys/src/thread.rs:1865-1885`).
- So interrupt then suspend usually stops the target inside its call, where it cannot be rewritten, and nothing says when it could be. A thread in a page fault ignores an interrupt altogether (`kernel/src/user/pagers.rs:351-420`). The suite injects only into a spinning thread (`suite.rs:22766`).

## The change

1. **`thread_suspend(thread, flags)`**, flag `AT_USER`: the thread passes the wait heads as if not suspended and parks only at its return to user code; SUSPENDED rises there. `thread_interrupt` before it ends an interruptible wait, so the park follows; a fault finishes and then parks.
   Keep **two counts**, `anywhere` and `at_user`, each lowered by `thread_resume` with the same flag. Who parks where:
   - a wait head parks only while `anywhere > 0`, and its sleep ends when `anywhere` is 0, **whatever `at_user` is**; `may_block` and the recheck after a sleep is committed look at `anywhere` alone (`lifecycle.rs:1255-1311`), or a thread with an AT_USER stop pending would spin at `wait_at`;
   - the return to user code parks while either is above 0.
   So a `resume` that takes `anywhere` to 0 while the thread is stopped in a call clears the stop, lowers SUSPENDED and wakes it, even with `at_user > 0` (`Suspend::resume`, `kcore/src/suspend.rs:101-113`, does not today). It then runs on to its return and parks there.
2. **A signal of its own:** STOPPED_AT_USER, a level on a free kernel bit, raised only by the park at the return and lowered when the thread leaves it. SUSPENDED keeps its meaning (stopped, anywhere). A signaller binds STOPPED_AT_USER and never has to look twice. `process_suspend` stays "anywhere".
3. A stop at user code is the state that allows `thread_write_state`, GENERAL, FP and VECTOR, unchanged.
4. **`thread_self() -> handle`** with MANAGE, WAIT, INSPECT, DUPLICATE and TRANSFER, charged as any handle. Today only a thread's maker has one, so the first thread and detached threads cannot be signalled. First check whether `process_create`'s or startup's handles already give it; if so, use that and drop this step.
5. The state machine is `kcore/src/suspend.rs`.

## Acceptance

- **Host:** `kcore/tests/suspend_model.rs` with both counts: never parked while both are 0, never running user code while either is not, and the sequence: stopped in a call by job control, AT_USER, then job control resumes: the thread reaches its return.
- **Loom:** suspend, interrupt and a wake racing at a wait head. Negative control: look at the count after the sleep is committed.
- **Suite:** inject a call into a thread blocked in `futex_wait`, `port_wait`, `object_wait`, `channel_call` before and after the server's read, and a page fault that a pager finishes: `a_blocked_thread_runs_an_injected_handler` for each, and each call then answers INTERRUPTED or NOT_DELIVERED.
  `stopped_at_user_rises_only_at_the_return`, `job_control_and_a_signal_stop_do_not_undo_each_other`, `an_at_user_stop_pending_on_a_sleeper_costs_it_no_cpu` (its thread clock stands still).
- Census boot. ABI: the old call is `flags = 0`. **Fable review.**
