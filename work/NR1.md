---
id: NR1
kind: slice
title: "A page of a pager's VMO that a call needs: the kernel waits for it and makes the call again, so no call answers RETRY for it; the 'RETRY with no need' holes in channel_call and channel_reply_wait close"
area: kernel
horizon: long
complexity: M
change_risk: M
epic: no-retry
blocked_by: [AVR1]
refs: [NR0, OD419, MM9, AC6, OD261, OD284, AVR1, AVR0, T354, SYSCALLS, KERNEL-V1-SPEC]
---

## Today

- A kernel copy through user memory, or `vmo_read`, `vmo_write` or `vmo_commit`, can meet a page of a pager's VMO that nobody has
  supplied (`FaultError::NeedPager`). The call then fails with RETRY, having changed nothing, and posts a need (`PagerNeed`) in the
  thread's own record. The conversion is `kcore::usercopy::fault_status` (`kcore/src/usercopy.rs:95`); the others are
  `ksys/src/vmo.rs` :595, :677 and :701 and `ksys/src/pager.rs:45`.
- `user_syscall` (`kernel/src/user/trap.rs:1708`) runs `pager_after_call` (`kernel/src/user/waits.rs:832`) **after** `syscall()` has
  returned. It waits for the page and leaves RETRY as the answer, so the program has to call again. By then the call's `CallCx` has
  ended and only `a0`-`a2` of the frame hold anything; the original arguments are gone.
- The fence already does what this ticket wants. `fence_restart` (`trap.rs:2206`) runs inside `dispatch_and_retry` (`trap.rs:2079`),
  waits, then calls `dispatch_call(frame, n, a, cx)` again with the arguments saved at entry. It does not rewind `sepc` or restore the
  frame. Any need that is not the fence's or a look's is put back (`put_need`) for `pager_after_call`.
- **Every call that can meet NeedPager changes nothing first** (the research of 2026-12-17). `vmo_read`, `vmo_write`, `vmo_commit`,
  the channel and socket reads and writes, `port_wait_many`, the futex calls, and the record copy-ins and copy-outs all check or copy
  before they take or change anything. For the deferred big copies (`copy_deferred`, `trap.rs:531`), the user buffer may hold some of
  the bytes when the copy stops, but nothing has been taken. A remade call writes the buffer again from the start. So a remake is safe
  for each of them. `pager_supply` never meets NeedPager: a source page it does not own is BAD_STATE.
- **Two holes reach user space after the request was sent.** In both, a RETRY with no need recorded is returned as the call's answer.
  - `reply_wait_page` (`waits.rs:1126`): `channel_reply_wait`'s wait half, through `reply_wait_wait` (:1104).
  - `call_reply` (`waits.rs:1196-1260`): `channel_call`'s reply half, when `take_need()` returns `None`.

## The change

1. **Wait and remake inside `dispatch_and_retry`.** Add a step beside `fence_restart`. When the reply is RETRY and the thread's need
   is a real pager page (not `FENCE_PAGER`, not `LOOK_PAGER`), take the need, wait for it with `pager_wait(need, true)` (AVR1's
   version), and then:
   - `Ok`: the page arrived. Call `dispatch_call(frame, n, a, cx)` again, followed by the reclaim retries, as the fence loop does now.
   - `Err(status)`: reply with that status. This is the pager's failure, PEER_CLOSED for a dead pager, INTERRUPTED, or a kill.
   Fold this into the existing `while fence_restart(frame)` loop: one loop, "while the reply is RETRY and a need is pending, wait for
   that need, then remake". Do not add a second loop. A call may need a fence wait, then a page, then another page.
2. **Delete `pager_after_call`** and its call in `user_syscall`. `put_need`'s handover to it goes too. A need is now consumed in the
   remake loop or nowhere. Delete the code that put a need back for it (`trap.rs:543`, `:586`, `:1014`, `:2225`) and the comments
   that point at it. A thread that returns to user mode with a need still pending is a bug: add a `debug_assert!(!need_pending_mine())`
   (the thread's own slot, not the global `NEEDS_HELD`) at the end of `syscall()`.
3. **The `channel_call` and `channel_reply_wait` holes.** These are a RETRY from a copy with no need recorded. A copy that stops for a
   pager page always posts its need, so a RETRY with none can only come from a path that answers RETRY for something else. First find
   every source that can reach these two places, and route each through a need: a fence or a look posts one already, and NR2 makes a
   range holder post one too. Then make the no-need case unreachable by construction: `reply_wait_page` and `call_reply` take the need
   and wait on it, as the remake loop does. A RETRY with no need left after that is a kernel bug, so `debug_assert!` and answer
   IO_ERROR; RETRY is never handed up. If the search finds a source that cannot post a need, fix that source in this ticket.
4. **Progress.** Each round of the loop waits for a page to be supplied, which is an event, not a timer. The page can be reclaimed
   again before the remake, so a call can take more than one round. That is accepted, as the fence's rounds are (OD284 (5)). A
   `vmo_write` or `vmo_commit` over a range that is wholly absent takes one round per page today (`access_commit`,
   `kcore/src/aspace.rs:6043`). **Make that one round per call**: have the plan post every absent page of the range in one need list,
   bounded by the call's own page count, which is capped at `MAX_MSG_BYTES` / page for `vmo_write` and by the commit chunk for
   `vmo_commit`. Then `pager_wait` waits for each page in turn and the remake happens once. If AVR1's index makes a multi-page wait
   natural, use it. Otherwise post the first absent page and, in the plan, ask the pager for the whole run in one request, which
   `pager_supply` can already answer in one call.
5. **No new lock and no new global atomic.** The need lives in the thread's own record, as now. `NEEDS_HELD` is read once per call
   today; leave it as it is or make it per-hart, but do not add writes to it.

## Coordination

AVR1 rewrites `pager_wait_page` and `pager_wait_leave` (`kernel/src/user/pagers.rs`): the 10 ms tick goes and the waiter list becomes
an index. This ticket calls `pager_wait` and edits only `trap.rs` and `waits.rs`. Start it after AVR1 is merged to `main`. AVR0 already
hands "`vmo_read`'s own RETRY after a pager wait" to this work (through T354).

## Acceptance

- Suite: a reader in another process `vmo_read`s, and also `channel_read`s a message whose buffer is in a pager's VMO, with the page
  absent. The pager supplies it after the call is asleep. The call returns OK with the bytes, and the test never sees RETRY.
  `a_pager_serves_a_vmo_to_a_reader_in_another_process` (`init/src/bin/suite.rs` ~:20659) changes from asserting RETRY to asserting
  this. Add the same for `futex_wait` on a word in an absent page.
- Suite: the pager fails the page with `pager_fail`. The call answers the pager's status. The pager dies: PEER_CLOSED.
  `thread_interrupt` during the wait: INTERRUPTED.
- Suite: `vmo_write` of 64 KiB over wholly absent pages is answered after one pager request (count the requests the pager reads).
- Host: `kcore/tests/usercopy_status.rs:57` and the RETRY assertions in `ksys/tests/pager_calls.rs` move to the new contract (the
  status is internal now; see NR9 for the type).
- `SYSCALLS.md`: the "Copying from and to user memory" table row for `NeedPager`, and every call's "RETRY (a page a pager owes, waited
  for)" clause, become "the kernel waits for the page and makes the call again". The status table's RETRY row loses this case.
