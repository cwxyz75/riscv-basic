---
id: Q-WAITLATCH
kind: decision
title: "object_wait: a woken waiter whose signal was already cleared sleeps again; make the kernel latch it, or change SYSCALLS.md?"
area: kernel
horizon: long
refs: [W-SPEC, OD277, SYSCALLS]
---
**The mismatch.** `docs/reference/SYSCALLS.md`, `object_wait`: "A wait that a signal ended is OK, with the word that ended it as `observed`, even if
another thread cleared the signal before this one returned (an `interrupt_ack` by a second waiter, say)." The kernel does not do that. A mutation that
matches a waiter's mask removes its observer and wakes it; the woken thread then reads the signal word as it is **now**, and if it is clear, registers
and sleeps again (`object_wait_loop` in `kernel/src/user/hot.rs`; `sleep_on_object` in `kernel/src/user/waits.rs` latches only what its own look
sees). Found on 2026-12-12 while fixing `interrupt_moves_do_not_lose_or_leak`, where one of several waiters on an interrupt timed out after 3.4 s
while about 4700 interrupts were acknowledged. The mismatch itself is from reading the code: no test of it is in the tree.

**Who it hits.** Any level signal set and cleared before a woken thread runs: several waiters on one interrupt (one acknowledges, the others can time
out); an event set and at once cleared to release every waiter (some or all may never wake); channel and socket readiness taken by another reader
(sleeping again is mostly harmless there).

**Comparable systems** (not checked against their sources): Zircon and Windows NT satisfy the wait when the object is signalled and answer success,
Zircon reporting what was observed. Linux `poll`/`epoll` check again and sleep, which is what this kernel does today.

**Options.**
1. **Fix the kernel** (recommended): the waker records the signal word for each thread waiter it removes, and both wait paths return it. The
   documented contract holds. Cost: a change to a hot wake path; a caller may get OK with nothing left to read, so it must handle that (SHOULD_WAIT).
   Acceptance: a suite test with several waiters on a signal that is set and cleared at once, where all of them return OK; it should fail today.
   `channel_call` waiters and ports are outside this question unless the same look shows they differ from their own text.
2. **Change SYSCALLS.md** to say a waiter returns only if it still sees the signal when it looks. No kernel change; programs must never rely on a
   brief signal.

**Recommendation: 1.** It is what the reference document already promises and what Zircon does. It is a behaviour contract, so it is best settled
before the kernel freeze.
