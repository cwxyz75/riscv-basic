# W: targeted wake and ports as registrations (specification, v1)

Version: v1, written 2026-11-14 from the Fable design recommendation (`docs/records/reviews/2026-11-14-wake-path-design.md`,
finding D1 of `docs/records/reviews/2026-11-14-design-review.md`) and the owner's decisions of 2026-11-14 (OD80). This file is the
acceptance contract for W (CLAUDE.md: spec, then acceptance checks, then code, then independent review).

## 1. The problem, measured

One global wait queue (OD43). After almost every syscall `notify()` wakes every blocked thread; each re-checks its own
condition under the big kernel lock and usually sleeps again. Step 0 added kernel counters (`debug_stat`, SYSCALLS.md)
and the suite test `wake_baseline_bystanders_and_counters`, which runs 60 ping-pong round trips between two threads with
and without four *bystander* threads blocked on unrelated events. Baseline, QEMU one hart, debug kernel:

| run | guest ticks | blocks | spurious wakes | threads woken |
|---|---|---|---|---|
| ping-pong alone | 9 | 361 | 241 | 360 |
| plus 4 bystanders | 10 | 601 | 481 | 600 |

After step 3 (`object_wait`, `channel_call` and kernel reads woken by id): 7 ticks, 120 blocks, **0 spurious wakes**, and
0 extra with four bystanders (the futex sleepers of step 2 likewise). Before it: four spurious wakes per round trip with nobody else around, and exactly four bystanders times 60 round trips
(240) more with them. The cost is O(blocked threads) per syscall: harmless at a dozen threads, quadratic at the thread
counts the cheap-threads direction (OD73) is for. When this slice lands the same test must show no extra spurious
wakes for the bystanders (`TARGETED_WAKE = true` in the suite flips its assertion).

## 2. Decisions (owner, 2026-11-14)

Signals stay derived; the single big kernel lock stays and **no new lock** is added (lock order unchanged); ports become
registrations with level-triggered semantics kept and a first-come ready list (report order changes from rotation to
oldest-ready-first, accepted); a port wakes one waiter, first in first out; opt-in one-shot bindings with `port_rearm` in
this slice; closing, narrowing or sending the handle a binding was made through ends the binding; the 256-binding cap goes
in favour of a per-job quota; the global wait queue is retired (futex, kill, IRQ, kernel reads and thread join all wake
by thread id).

## 3. The protocol

State (all under the big kernel lock):

* `Registry.dirty`: a log of objects whose signal word or liveness may have changed, with a *forced* flag (handle removed).
* `kcore::wait::WaitTable`: registrations `(object, waiter) -> kind` (a thread waiter with its mask, or a port binding),
  per-thread wait state (Idle, Registered, Woken(port)), and per port: its bindings, an exact FIFO `ready` set, a FIFO of
  waiting threads and an `inflight` count.

Operations:

1. **Wait** (one BKL region): evaluate the predicate; if true, killed or past the deadline, return. Otherwise assert the
   dirty log is empty, register, `sleep_until`, switch. On resume: if still Registered, deregister (timer or forced wake);
   if Woken(port), `inflight -= 1`; loop.
2. **Mutate**: every mutating `kcore::ipc` operation touches the objects whose signals may change: any change to a channel
   or socket end touches that end and its peer (WRITABLE and WRITE_CLOSED derive from the peer); `release`, `sweep` and
   `peer_destroyed` push ids themselves. Handle removal (close, replace, transfer, drain) is a *forced* touch: waiters on
   that object wake unconditionally and re-validate their handle, preserving BAD_HANDLE.
3. **Commit** (pure; before every BKL release, block or switch): drain the log; per distinct dirty object compute liveness
   and the signal word once; wake a thread registration if the object died, the touch was forced, or its mask matches
   (the registration is removed); update the ready flag of a port binding (remove the binding if the object died, or the
   touch was forced and it was made through that handle); then apply **PW** to every port whose ready set or waiter list
   changed. Output: the thread ids to wake.
4. **Wake**: wake each id, then one `reschedule()` (one batch of IPIs).
5. **Kill and thread exit**: `forget_thread(tid)` removes its registration (or decrements `inflight` if Woken), then commit.
   `leave()` calls it as a backstop and asserts it found nothing.
6. **Port wake (PW)**: while `inflight < |ready|` and a waiter is queued, wake the head waiter and increment `inflight`. A
   woken waiter decrements `inflight` and polls before testing its deadline; finding nothing, it re-queues and sleeps (it
   never returns to user empty-handed before its deadline). A killed winner is removed eagerly and PW re-runs (the baton
   passes). `channel_call` registers for its exact reply (`Call{txid}`), not for READABLE, so an unrelated queued message
   cannot keep it permanently ready.
7. **Bindings**: persistent and level-triggered by default (today's contract); `ONESHOT` disarms a binding on delivery
   until `port_rearm`, which re-evaluates the level. The binding count is limited by the job quota (`BINDING_COST`
   charged honestly), not a fixed 256. A binding records the handle it was made through (finding D17).

## 4. Invariants (each gets a check)

* **W1** The dirty log is empty whenever the BKL is released or the running thread changes. Enforced by construction
  rather than asserted so far: every syscall and every trap from user mode commits before the lock goes, and each wait
  commits before it sleeps (a debug assertion in `bkl::unlock` proved unsound: kernel threads mutate and commit in
  separate lock regions; the review of step 3 found this).
* **W2** A thread has at most one registration, and none while in user mode.
* **W3** Every registration names a live object and a live port (`WaitTable::audit`).
* **W4** Filter soundness: after a commit no Registered thread's own predicate is true.
* **P1** A port's ready set is exactly the bindings whose `signals & mask != 0` at every commit (checked against today's
  stateless scan, which is kept as the test oracle).
* **PW** A non-empty ready set implies no queued waiter or `inflight >= 1`.

Lost-wakeup argument: check, register and block are one BKL region and the BKL stays with the hart across the switch, so no
waker runs between the check and the Blocked state. Every mutation that can make a predicate true touches the object
(completeness is tested), W1 forces a commit before anyone else can observe the state, and the commit wakes by W4. The
argument leans on the BKL; if the scheduler is later carved out (slice L) register-and-block stops being atomic, so the
kcore API is written as prepare / commit / cancel now.

## 5. Acceptance (written first)

Step 0: counters and the bystander baseline (section 1); the baseline test asserts that the defect is visible
(`busy spurious > quiet spurious`) and that the counters count, and is flipped by `TARGETED_WAKE`. Written with
step 2: the shuttle model of the idle/wake/IPI protocol (T38; the storm currently hides any lost reschedule poke) and the
`channel_call` round-trip benchmark with 0 and N bystanders.

Later steps: a completeness property test of the touch rules (snapshot every object's signal word and liveness before and
after each random op: anything that changed must be in the log); model tests of `kcore::wait` against OD43's
wake-everyone behaviour as the oracle (the set the old code would release must be a subset of the set woken; spurious wakes
asserted zero outside forced touches); a port model (P1 after every step, fairness bound, PW); mutation checks (drop one
touch; wake-one without the baton; deadline test before poll; lazy dead-port cleanup), each must fail a test; loom (two
waiters, a waker, a timer and a killer over a mutex standing for the BKL) and shuttle (wider) with a negative control that
checks and registers in separate regions; QEMU: the existing `wait_*`, `channel_call_*`, `futex_*` and kill suites at one,
two and four harts, plus new tests for close, replace and transfer of a waited handle, kill of a port winner, many waiters
on one port, a binding count far above 256, a `fault-skip-touch` negative-control kernel and a debug `wait-audit` feature
that evaluates every blocked waiter's real predicate after each commit and panics if one is true.

## 6. Migration (each step green and bootable)

0. Counters, baseline, this document. 1. The dirty log and touch rules in `kcore`, no behaviour change, with the
completeness property test. 2. Wake by thread id for futex and kill (the T38 shuttle model and the `channel_call` benchmark move to step 3). 3. `kcore::wait` with thread waiters (`object_wait`,
`channel_call`, kernel reads, IRQ); ports still use the global queue, woken only when a port could be affected. 4. Ports as
registrations (the exact ready set, the wake-one baton and per-handle lifetime are SCHED-SMP-SPEC task 21). 5. Retire the queue and the hand-kept syscall list; documents
(SYSCALLS execution model, `object_wait`, ports; INVARIANTS C3b rewritten, W1-W4, P1, PW; T12 and the futex half of T49
resolved). 6. One-shot bindings and `port_rearm` (with the removal of the 256-binding cap: the job quota is the limit).

## 7. Risks

Touch completeness is the single point of failure: a missed touch becomes a hang where today the storm masks it
(mitigations: the completeness test, P1, `wait-audit`). Bugs the storm hides will surface: a lost reschedule poke, a kill
that wakes nobody (`end_process` calls `request_kill` without a notify). Report order of `port_wait` changes (accepted).
Estimated size (not measured): about 1,000 to 1,300 lines of code and 1,200 to 1,800 lines of tests, 6 to 7 PRs.

## Amendment 2026-12-03: user packets and first-come reporting on ports (OD265, OD266) — **user-approved**

**This amendment was made with the project owner's explicit approval (given in conversation on 2026-12-03, answering Q-OBJ with D1 (a), D2 (a), D3 (a) and "Approve all six"); an agent may not amend a spec without it.**

Sections 2 and 3: a port reports user packets (`port_queue`) and ready bindings in one first-come order, and a poll takes the oldest in O(1) (a per-port list of ready bindings, kept equal to a scan of the bindings, which remains the test oracle). A wait does not allocate for a packet: a packet is made, and charged to the port's job, when it is queued.

## Amendment 2026-12-04: observers on each object, edge-triggered bindings, and a port's waiters by priority then most recent (OD277, OD278) — **user-approved**

**This amendment was made with the project owner's explicit approval (given in conversation on 2026-12-04, answering D2 (b), D5 (c) with the LIFO order, and the EPOLLET and nesting questions of the IPC and synchronisation review, OD275); an agent may not amend a spec without it.**

1. **Section 2, superseded in part.** "Signals stay derived" and "the single big kernel lock stays and **no new lock** is added" no longer hold. An object's signal word is **stored** with the object and updated by every mutation that can change it; locks are added by SCHED-SMP-SPEC's amendment of 2026-12-04 (b). "A port wakes one waiter, first in first out" is replaced by item 4 below. Everything else in section 2 stands (level-triggered bindings by default, ONESHOT with `port_rearm`, the end of a binding with the handle it was made through, the job quota for bindings, wake by thread id).
2. **Section 3 (the protocol), replaced.** `Registry.dirty`, the commit and the per-port rescan are gone. Instead:
   * **Observers.** Each object holds a list of observers: a thread waiter (its mask, the handle it waits through, its thread id), a `channel_call` waiter (its transaction id, kept in the channel end's map from transaction id to waiter, so a reply finds its caller without scanning the queue), or a port binding. The list is touched only under the object's own lock (the object lock while there is one `OBJ`; the object's instance of `OBJ` after the split).
   * **Wait.** Under the object's lock: evaluate the predicate; if true, killed or past the deadline, return; else prepare to block (PK1), add the observer, release, sleep. On resume, remove the observer if it is still there (a timeout or a kill) and loop.
   * **Mutate.** A mutation updates the stored signal word under the object's lock and, in the same section, notifies the observers it concerns: thread waiters whose mask is now matched are removed and their ids collected; a binding whose mask is matched is put on its port's ready list (under the port's leaf lock) and the port's waiters are considered (item 4). A mutation of a channel or socket end updates the peer's word too, under both locks in `ObjId` order.
   * **Handle removal** (close, replace, transfer) wakes only the observers registered through that handle, which return BAD_HANDLE; observers registered through other handles to the same object are untouched. A destroyed object wakes every observer.
   * **Wake.** The collected ids are woken after the object's lock (and every lock of the section) is released, then one `reschedule()`. No wake happens under an object lock.
3. **EDGE bindings (new).** `port_bind` accepts the flag `EDGE`. An EDGE binding is listed ready each time a mutation of its object asserts a bit of its mask (not only when a bit goes from 0 to 1), and stays listed, once, until a poll takes it; the poll reports the bits asserted since the last report and the binding is quiet again until the next such mutation, whatever the level. EDGE and ONESHOT may be combined (reported once, then disarmed until `port_rearm`). Level-triggered remains the default. A port still cannot be bound to a port.
4. **A port's waiters (replaces "first in first out" and the wake-one baton of PW).** A port wakes its waiters by **best effective priority, then the most recent first**; the ready items (bindings and user packets) are still taken in first-come order (PQ1). A port may carry a **concurrency limit** N (0, the default, means none): it wakes a waiter only while fewer than N of the threads that last took work from it are running. When such a thread blocks on anything but this port, its port's running count falls and the port may wake another waiter; when the thread wakes, the count rises again and may pass N until threads come back to wait (NT's I/O completion ports). Without a limit, a port that becomes ready wakes as many waiters as it has ready items. The scheduler's side of this is SCHED-SMP-SPEC's amendment of 2026-12-04 (c).
5. **Section 4 (invariants).** W1' ("the dirty log is empty whenever the object lock is released") is retired with the log. In its place: **an observer whose predicate a mutation makes true is removed or listed in the same locked section as that mutation**, and **no wake is lost between a waiter's check and its sleep** (PK1, per object). P1 (the ready list equals the scan of the bindings) stands for level bindings; an EDGE binding is listed exactly when a mutation asserted its mask since its last report.

## Amendment 2026-12-06: how section 4 reads under the observer design (wording only) — **user-approved**

**This amendment was made with the project owner's explicit approval (given in conversation on 2026-12-06, after the `wake-observers` epic landed); an agent may not amend a spec without it.** It changes no contract. The amendment of 2026-12-04 replaced sections 3 and 4 in substance (items 2 and 5); the body of section 4 above was left as written and still speaks of a wait table, a commit and a dirty log, which no longer exist, so a reader could take W2 to W4, P1 and PW to describe machinery that is gone. This item says how each is read now. The kernel's checks are `observer_model`, `observer_concurrency`, the `wait-audit` feature (`obs_audit`) and INVARIANTS C3b, WO1 and PQ1.

* **W1** is retired (2026-12-04, item 5; the body and that item call it W1 and W1').
* **W2** reads with *observer* for *registration*: a thread has observers only while it is blocked in a wait, and none while it is in user mode (on resume it removes any that is still there, item 2 "Wait").
* **W3** reads: every observer is on the list of a live object, and every binding names a live port. The check is `obs_audit` (not `WaitTable::audit`).
* **W4** reads: after every section, no registered observer's predicate is true (the rule of item 5, checked by `wait-audit`). "After a commit" means "after the section that made the mutation", since there is no commit.
* **P1** reads: a port's ready list equals the scan of its bindings after every step (a level binding while it is armed, its object lives and `signals & mask != 0`; an EDGE binding as item 5 says), not "at every commit". The scan stays as the test oracle.
* **PW** stands for the baton as it is kept until `ipc-fast` (a `port_wait` waiter is woken one per port per section while a binding is ready); item 4 of 2026-12-04 replaces the baton's order and limit.
* The *lost-wakeup argument* that follows section 4 ("check, register and block are one BKL region") reads: check, register as an observer and prepare to block are one section under the object's lock (PK1, per object).

## Amendment 2026-12-17: a call waits on its own record, named by a reply id (OD421) — **user-approved**

**This amendment was made with the project owner's explicit approval, given in conversation on 2026-12-17.** Asked "May I add dated amendments to all eight?" (SCHED-SMP-SPEC, W-SPEC, R-SPEC, NET-DESIGN, S4-SPEC, SD-SPEC, OS-ARCHITECTURE, KERNEL-V1-SPEC), the owner answered "Amend all eight". The design is the owner's choice the same day, "Out-of-band reply ids", over keeping OD379's reserved id bit. An agent may not amend a spec without such approval.

`channel_call` registers for its exact reply on its call's record, from the moment the request is queued, not by a transaction id (`Call{txid}` becomes the call's record). An unrelated message never wakes it, because replies do not go through the queue at all.

**A reply is addressed by a reply id the kernel issues, never matched by the message's bytes** (QNX's `rcvid`; OD421, which revises OD379):
- A request written by `channel_call` is a *call*. A read that takes it also returns a **reply id**: a 64-bit number the kernel issues per channel pair, never reused within it, which names that call. For any other message the reply id is 0.
- The server answers with `channel_reply(channel, reply_id, bytes, handles)`, or with `channel_reply_wait` naming the reply id. The kernel finds the live call and gives the reply to it. **A reply never enters the channel's queue**, so no other reader can take it and none is left behind.
- If the call has already ended (it timed out, was abandoned, or its thread died), the reply is not kept. The server is answered CALLER_GONE, and the handles the reply carried are closed, so state the server granted through them comes back to it as PEER_CLOSED.
- **The kernel never reads a message's bytes to match a call.** There is no transaction id the kernel interprets and no reserved bit. A plain `channel_write` is never a reply. Protocols may keep an id field in their headers for their own use, for example plain-write pipelining (SIO2), and the kernel ignores it. `channel_read_txid` is removed.
- **An interrupted call.** If the server has not read the request, the kernel withdraws it: the request leaves the server's queue, its handles go back to the caller, and the call answers NOT_DELIVERED. If the server has read it, the call answers INTERRUPTED and is kept, together with its reply when one comes. A thread keeps at most four such calls, and a fifth abandons the oldest. The thread resumes one with `channel_call_resume`, which does not send again. Thread exit, or closing the handle the call was made through, abandons them.
- **Two new statuses:** CALLER_GONE (-17) and NOT_DELIVERED (-18). -16 stays retired (OD419).
