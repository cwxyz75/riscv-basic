---
id: OLF5
kind: slice
title: "obj0-lifecycle 5: object_wait latches the signal that woke a waiter, as SYSCALLS.md says"
area: kernel
horizon: long
complexity: M
change_risk: H
epic: obj0-lifecycle
blocked_by: [OLF4]
refs: [OLF0, OLF4, W-SPEC, OD277, SYSCALLS]
---
**Decided** (owner, 2026-12-12, in conversation, on the question `Q-WAITLATCH`): fix the kernel, in this epic. After OLF4, which changes how
blocked threads are woken.

**What is wrong.** `docs/reference/SYSCALLS.md`, `object_wait`: "A wait that a signal ended is OK, with the word that ended it as `observed`, even
if another thread cleared the signal before this one returned." A mutation that matches a waiter's mask removes its observer and wakes it, but the
woken thread reads the signal word as it is now and, if it is clear, registers and sleeps again (`object_wait_loop` in `kernel/src/user/hot.rs`;
`sleep_on_object` in `kernel/src/user/waits.rs` latches only what its own look sees). Found while fixing `interrupt_moves_do_not_lose_or_leak`
(PR 1022). From reading the code: no test of it is in the tree.

**Design.**
- A mutation that removes a thread `Mask` observer because its mask matched writes the word it matched into that observer's record, under the
  object's lock, in the same section. No new lock and no new lock take.
- Both wait paths take that word after they are woken and answer OK with it as `observed`, without looking at the signal again.
- Only a match writes a word. Every other wake (the deadline, a kill, `thread_interrupt`, a suspend's wake by id, a handle removal) records
  nothing, and the waiter looks and decides as it does today. The record's word is cleared when it is registered.
- Whichever unlinks the observer first decides: a signal match, then the handle closed before the waiter runs, is OK; a handle removal first is
  BAD_HANDLE. Say so in SYSCALLS.md if its text leaves it open.
- `channel_call` and `port_wait` waiters are out of scope; report it if their behaviour differs from their own text.

**Acceptance, written first.**
- Host: the observer model (`kcore/tests`) says a waiter whose mask was matched returns that word, whatever later mutations do, and no other wake
  returns a latched word.
- Suite: several threads wait on one event; it is signalled and at once cleared; all of them return OK with the bit in `observed`. Fails today.
  Conclusive on a release boot too, and short.
- A negative control that drops the latch.
- PR 1022 changed `interrupt_moves_do_not_lose_or_leak` to forgive a timed-out wait when another thread had acknowledged meanwhile. With the latch
  that allowance goes: a timeout is a loss again.

**Review.** **Fable** (the wake path). **PR.** One PR into `epic/obj0-lifecycle`.
