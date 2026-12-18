---
id: CALL3
kind: slice
title: "An interrupted call: withdrawn with its handles if the server has not read it (NOT_DELIVERED), otherwise kept (four per thread) and resumed with channel_call_resume; the caller's handle slots stay reserved until a withdraw can no longer happen"
area: ipc
horizon: long
complexity: H
change_risk: H
epic: no-retry
blocked_by: [CALL2]
refs: [CALL1, CALL2, OD421, OD379, OD365, OD161, IPF1, SIG4, KERNEL-V1-SPEC, SCHED-SMP-SPEC, SYSCALLS, INVARIANTS, CONCURRENCY]
---

**The owner's rulings** (OD379, kept by OD421): a call either did not happen or has one outcome; an interrupted call can be resumed
without sending again; a request the server has not read is withdrawn. KERNEL-V1-SPEC's amendment "(second)" of 2026-12-17 states it.
This builds on CALL2's call records.

## Today (research of 2026-12-17)

- **On `thread_interrupt`** (`interrupt_thread`, `kernel/src/thread.rs:470`), the sleeping call wakes and its registration goes. It
  answers INTERRUPTED (`take_interrupt`, `ksys/src/wait.rs:1289`), and the request stays queued. `pi_call_end` clears the donation.
- **Each thread has one observer record** (`ThreadRec::obs_rec`, thread.rs:181), so parked calls cannot be registrations. With CALL2
  they are call records with no waiter.
- **The queue** is `FMap<u64 serial, Message>`. `Channel::take(serial, ..)` (`kcore/src/ipc.rs:275`) already removes a message in
  O(log n) and fixes `queued_cost` and `queued_handles`.
- **Two read states block a removal:**
  - a message can be *held* or *out* (a read in progress, OSP4 and IPF1);
  - it can be **lent whole** by a one-section read (`hot::read_once`, OD365): out of the queue during the copy, then put back by
    `once_restore` (hot.rs:899) if the copy fails.
- **There are no reserved handle slots.** The nearest primitive is a transfer's held slot (`detach_for_transfer`,
  `kcore/src/handle.rs:835`; `restore_transfer`, :854; `finish_transfer`, :869), and it lasts only while `HT` is held during the write
  (`enqueue_staged`, `ipc.rs:2537-2557`).
- libc interrupts no `channel_call` today. SIG4 (planned, OD391) will. The callers that would resume are `rt::fs::Fs::exchange`,
  `rt::rpc::call` and libc's `shell_call`; CALL4 gives them the API.

## The change

1. **Interrupt, request not yet read.** The call record is `Queued { serial }`, and the message is in the server's queue, neither held
   nor out.
   - **Withdraw it.** Under the pair lock, `take(serial)`, then put its handles back in the caller's table into their reserved slots
     (step 4), and free the record. The call answers **NOT_DELIVERED** (-18). Nothing happened, so `SA_RESTART` can send again safely.
   - If the message is held or out (a read is in progress), the read has begun: treat the call as read, step 2.
   - A one-section read that lent the message whole and then fails puts it back with `once_restore`, and the record is then `Queued`
     again. The interrupt has already chosen step 2 by then, so the call stays parked, and the server will read the request again and
     reply. The order is consistent either way. Write it into INVARIANTS and check it in the loom model of step 6.
2. **Interrupt, request read.** The record becomes `Parked`.
   - Its waiter goes and its lend is revoked.
   - It stays in the end's `calls` map, so a reply is still given to it (`Replied`) and kept.
   - The thread records it in a **fixed array of four** in its own record (`UThread::parked: [Option<ParkedRef { end, id }>; 4]`, under
     the thread's own lock, which comes before `OBJ`). This allocates nothing.
   - The call answers INTERRUPTED and returns the call's id in a1, for resuming.
3. **`channel_call_resume(channel, id, reply buffers, deadline)`**, a new call.
   - Look the parked id up in the thread's array (four entries) and in the end's map.
   - **Replied:** copy the reply out and end the call.
   - **Still read:** register on the record again, lend to the reader recorded in `Read { reader }` again (`call_begin` with the
     record's call number, as SCHED-SMP-SPEC's amendment says), and sleep as a call does.
   - It never sends.
   - A resume of an id that is not parked by this thread answers BAD_STATE.
   - **A fifth park** abandons the oldest: its record is removed, and its reply, if any, is freed with its handles closed. A later reply
     gets CALLER_GONE.
   - **Thread exit, and closing the handle the call was made through, abandon** every parked call of that thread or through that
     handle. Abandon walks only the thread's array of four. On a handle close, the end has the records, so remove those whose `via` is
     the closed handle. Keep a per-handle count so a close with none parked costs nothing, and do not scan the end's map for the common
     case.
4. **Reserved slots for a request's handles.** A request that carries handles keeps the sender's table slots in the transfer's held
   state from the send until the call can no longer be withdrawn: the server's read takes the message, or the call ends.
   - Split `finish_transfer`. Its `handle_gone` part stays at the send. Its slot-freeing part moves to the moment withdraw becomes
     impossible.
   - Clone and fork (`clone_slot`, handle.rs:729), the table's drain and its audit learn this third state. IPF1's HIDDEN generation
     bit (handle.rs:36, :403-445) is the precedent.
   - Only calls that carry handles pay for it. The count of reserved slots is charged as the slots already are.
5. **No scan anywhere.** Every lookup is by id, in O(log n) or over four entries. Withdraw is one `take(serial)`.

## Acceptance

- **Host:** `kcore` IPC model.
  - Interrupt before read: NOT_DELIVERED, the queue is unchanged, and the handles are back in the same slots.
  - Interrupt after read: parked; the reply comes; resume returns it.
  - A fifth park abandons the oldest.
  - Thread exit abandons.
  - Mutation checks: withdraw a held message; free the slots at the send.
- **Loom:** withdraw against a one-section read that fails and puts back. Exactly one of "withdrawn, never read" or "parked, read".
  Its negative control is the withdraw that ignores `out`.
- **Suite:**
  - `an_unread_request_is_withdrawn_with_its_handles`;
  - `an_interrupted_call_is_resumed_and_gets_its_reply`: a handler does IPC of its own between the interrupt and the resume;
  - `a_fifth_interrupted_call_abandons_the_oldest`;
  - `closing_the_channel_abandons_its_parked_calls`.
- **Docs:** SYSCALLS.md for `channel_call` (INTERRUPTED and NOT_DELIVERED), `channel_call_resume` and the reserved slots. INVARIANTS:
  the parked-call bound and the withdraw order.
- **Lock census and Fable review** (NR0).
