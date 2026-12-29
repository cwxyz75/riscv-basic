---
id: WN5
kind: slice
title: "The calls that make nothing are named in one table; their entry cannot be refused and their bodies allocate nothing that can be"
area: kernel
horizon: long
complexity: H
change_risk: M
epic: signals
blocked_by: [WN3]
refs: [Q-FA9, SGN0, SGN3, SGN4, OD422, OD451, KERNEL-V1-SPEC, KT9]
---

**Needs the owner's approval of the spec text** (the amendment drafted for Q-FA9: KERNEL-V1-SPEC 3.6 and 4.2). No spec file is
edited before that approval; the amendment goes in this PR, word for word.

## The rule

A call that makes nothing never answers NO_MEMORY. "Makes" means: an object, a handle in a table, a message or packet, a binding, a
mapping, a timer's arming record, a thread or process.

## Today

`begin_cx` refuses any call of `free_of_obj0` for its section (`trap.rs:2449-2453`, `2516`). So `handle_close` can fail, a signal
thread's `thread_suspend` and `thread_interrupt` can fail (SGN3, SGN4), and a daemon's `socket_read` can fail (which sessiond reads
as "terminal gone").

## The change

1. **The table**, host-tested, in `ksys` (a new `ksys/src/entry.rs`): `pub enum Entry { Makes, Nothing, Waits }` and
   `pub fn entry(n: usize, a: &[u64; 6]) -> Entry`. `Waits` is WN3's three calls. `Nothing` is, to begin with:
   `HANDLE_CLOSE`, `OBJECT_SIGNALS`, `OBJECT_SIGNAL`, `OBJECT_SIGNAL_PEER`, `TIMER_CANCEL`, `SOCKET_READ`, `SOCKET_READV` without
   `socket_read_flags::RIGHTS`, `SOCKET_SHUTDOWN`, `PORT_UNBIND`, `THREAD_SUSPEND`, `THREAD_RESUME`, `THREAD_INTERRUPT`,
   `PROCESS_SUSPEND`, `PROCESS_RESUME`, `JOB_KILL`, `EXCEPTION_RESUME`, `INTERRUPT_ACK`. Everything else is `Makes`.
   The futex calls take no section and are outside the table. A test asserts every syscall number is classified.
2. **Entry.** `begin_cx`: `Waits` as WN3. `Nothing`: `CallCx::new()`; on `Err(NoMemory)`, `CallCx::own()`; if that is `None`
   (cannot be, for a user thread outside a call), the refusal stands and a debug kernel asserts. `Makes`: as today.
   So a `Nothing` call runs on the hart's fitted section when there is memory and on the thread's own when there is not.
3. **Bodies.** For each `Nothing` call, the sweep of the acceptance finds every class-R allocation in its body. Each one found is
   removed (a stack buffer, or the record made earlier) in this PR. A call whose body cannot be fixed here is moved to `Makes` with
   a tidy item naming the allocation (work/README's rule), and the PR says so; it is not left failing.
   Known going in: `handle_close` and `socket_read` each need at most one reference note and one removed-handle note
   (`ipc_hot.rs:2902`, `ipc.rs:6310`, `6402`), inside the own section's four.
4. **What the own section cannot hold.** If the sweep shows a `Nothing` call needing more than four notes of either kind
   (`Answer::gone_short` non-zero, or the debug assertion at `observe.rs:841` or `2102`), that call is `Makes` until redesigned.
   Do not raise `OWN_NOTES`.
5. **`deliver_fault`** (`trap.rs:2354-2365`): `CallCx::new()`, then `CallCx::own()`, and only then `new_patient` (a fault taken while
   the own section is in use). The remaining `new_patient` calls in `hot.rs` (the cold ends of a hot call) do the same. What is left
   of the patient loop is recorded for T354 in WN8.

## Documents, same PR

The spec amendment. `SYSCALLS.md`: a sentence in the general rules ("a call that makes nothing never answers NO_MEMORY; the calls
are ...") and NO_MEMORY removed from each listed call's errors. `INVARIANTS.md`: the table is the single place that says which calls
may be refused at entry. No ABI number changes: a status is removed, none is added.

## Not to do

Do not add a call to `Nothing` without its sweep. Do not make `Makes` calls fall back to the own section. Do not wait or retry.

## Acceptance

- **Host:** `ksys/tests/entry.rs`: every number classified; `SOCKET_READV` with RIGHTS is `Makes`.
- **Host, `ksys/tests/allocfail.rs`:** a scenario per `Nothing` call; a new check kind: the reply is never NO_MEMORY at any N, and
  the audits hold. Fails before for each call with a body allocation.
- **Suite, `fault-alloc`, `-smp 2` and `-smp 4`:** `calls_that_make_nothing_are_never_refused`: each `Nothing` call under
  `arm_persist(1)`; none answers NO_MEMORY; `gone_short` reads 0 after. Fails before (the entry).
  `a_stopped_thread_can_be_resumed_with_the_heap_refusing` (`thread_suspend` with AT_USER, `thread_resume`, `thread_interrupt`).
- **Negative control:** feature `fault-nothing-entry-refuses` (step 2's fallback removed) fails the suite test.
- One lock-census boot. **Fable review, own PR.**

The spec text for the owner's approval is `docs/records/spec-draft-2026-12-29-wait-guarantee.md`.
