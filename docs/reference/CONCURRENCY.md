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
   **Narrowed for the wait for a pager (OD395, STR10):** a page-in or a grant waits for the file server or the block driver, which is not one thread the waiter can name, so the pager side runs at a **fixed priority ceiling**: `fsd` and `blkd` take priority 21 first thing in `main`, beyond the 20 that a launched program's job allows (`launcher`'s `PROGRAM_MAX_PRIO`), so no program the launcher started can hold them off the hart. A client that is itself above the ceiling is not covered, and low-priority readers are served at the ceiling. Where a launch's job caps below 21 the raise is refused: the server says so in a line and runs at the job's maximum, and the guarantee does not hold for that launch.
4. **A call waits only for a thread in the kernel to finish, for what its caller asked it to wait for, or for a page or a leave that one server owes it. It never waits for room, and it holds nothing while it waits for a server.** (OD451)
   - *Room* is memory, quota, disk space or a server's budget. Refused for it, a call answers at once, or short if it has moved something. Where something could make room, the answer says so, and the program asks for it in a wait of its own.
   - *Holds nothing:* a call that has done nothing lets go of its holds, waits, and begins again. One that has done something ends short.
   - *The server's half,* which the kernel cannot enforce: a server never makes a call wait for room. It answers a call's request for a grant at once, with the grant, a part of it or a refusal, and a request for a page as soon as the page is read. Only a fault's request
     may be left while the server makes room, because a fault has nobody to give an answer to.
   - *Not met yet:* the waits after a refusal for memory that T354 lists, swap's among them, which the owner decides there; and the bounded waits for the IOMMU's hardware, also T354's.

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
