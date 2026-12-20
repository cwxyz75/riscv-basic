# Design principles for locks and waiting

For anyone who adds or changes a lock, a wait or a retry in the OS track, and for whoever reviews it. These are the owner's rules
(2026-12-07 and 2026-12-12). `INVARIANTS.md` has the lock order and the invariants; this page says how to choose a design.

**Where they apply.** To new and changed code. The kernel does not meet all of them yet (some refusals for
room are retried or waited on): work item T354 covers that. The RETRY part is done: no call answers RETRY, the status is deleted and -16 is never reused (NR9, OD419). A spec that asks for something these forbid still stands until the owner
amends it: say so, and do not edit the spec.

## Waiting

1. **No system call returns RETRY or anything like it** (the status is deleted, -16 is never reused: NR9, OD419). The kernel may try again itself; it does not hand that to the caller.
2. **Wait for a thing, never for time.** A wait ends because a condition changed: a lock was acquired, a named piece of work
   finished. No sleeps, polling or back-off, and no timeout as a backstop for a wakeup that might be missed. A timeout the program
   asked for (a sleep, a timed wait) is a different thing.
3. **What you wait for is certain to happen, and where one known thread will do it, that thread inherits the waiter's priority** (a call, a PI
   lock, a walk). A wait on a ring, a port or an event names no such thread and inherits none: there "certain to happen" means that it happens
   or that the peer's death ends the wait. A waiter that blocks on one known thread alone uses a call or a PI lock, not a ring or an event (a
   server that must not block sends pipelined requests, OD280, and gets no inheritance). No deadline as a backstop (rule 2). (OD380)
4. **A shortage now is a failure now.** A call refused for memory or quota returns NO_MEMORY or QUOTA. It does not wait in case
   some turns up.

## Locks

5. **Add no lock the design does not name.** A hand-rolled spin flag or busy bit is a lock. If the design does not fit the code,
   stop and ask.
6. **Every lock says what it protects**, where it is in the lock order, and which paths take it and how often.
7. **No lock with one instance on a path that runs per call, per event or per fault.** Split the state, or use a lock-free scheme
   (an epoch, an atomic, a per-hart table).
8. **Hold few locks, briefly, and never sleep holding a spin lock.**

## In review

Each new or changed lock, wait or retry in a change is named and checked against these, however small it looks. A report that moves
a lock, weakens a guarantee or leaves a step under a global lock says so.
