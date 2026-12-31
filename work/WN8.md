---
id: WN8
kind: slice
title: "The guarantee end to end: daemons and signal delivery under an exhausted kernel heap; T354 and the reference documents brought up to date; Q-FA9 closed"
area: testing
horizon: long
complexity: M
change_risk: L
epic: signals
blocked_by: []
refs: [Q-FA9, SGN0, SGN3, SGN4, T354, OD422, FA13]
---

## Tests

1. **Suite, `fault-alloc`, `-smp 2` and `-smp 4`:** `a_supervisor_loop_survives_a_refusing_heap`: a test supervisor (port, one child,
   the shape of volmgr's loop) armed persistent for 200 rounds of: wait, child exits, restart refused (NO_MEMORY from the spawn),
   back to the wait. It never exits, never spins (its count of calls per round is fixed), and restarts the child when disarmed.
2. `a_signal_is_delivered_with_the_heap_refusing`: the signal thread (SGN3, SGN4) armed persistent; `pthread_kill` of a looping
   thread runs its handler. Checks `port_wait`, `thread_suspend` AT_USER, `thread_write_state`, `thread_resume`. If
   `thread_write_state` or another call on this path is `Makes` and is refused, the test names it and it becomes a WN5 follow-up
   tidy item, not a silent skip.
3. `an_interrupted_call_is_restarted_with_the_heap_refusing` (SGN2's restart of a `channel_call` ended by a handler, with the caller
   armed at its wake: one request at the server, the reply taken by the resume).
4. **Soak tier:** tests 1 and 2 at their 200 rounds, beside FA13's negative control, and the three `fault-` controls of WN1, WN3
   and WN5 in the job that runs the others.

## Documents

- **T354** gains, under A: `CallCx::new_patient` (`call.rs:76-96`) as far as WN5 left it; the kernel thread's `awake`
  (`kobjects.rs:172`); and a note that the scheduler's deadline sleep allocates as class N (`kcore/src/sched2.rs:1509-1510`), which
  is not a refusal. It loses what WN3 and WN6 removed.
- `docs/reference/CONCURRENCY.md` rule 4's "not met yet" clause: by the owner-approved words only.
- `SYSCALLS.md`: one read-through that every call WN3 to WN6 touched says what the code does.
- `work.py done Q-FA9`, with the decision's number.

## Acceptance

The four tests pass at both hart counts; each of tests 1 to 3 fails on the commit before WN3 (shown once, in the PR). The soak tier
is green once with them. `make docs-check` passes. Default review.

The spec text for the owner's approval is `docs/records/spec-draft-2026-12-29-wait-guarantee.md`.

**2026-12-30: built and merged (#1618, #1624, #1626, #1628); open for one line of its acceptance.** "The soak tier is green once" has not been
met: the soak runs only when the owner orders it (OD142). The three tests run in the smoke (`os-ktest-heap-refusal`).
