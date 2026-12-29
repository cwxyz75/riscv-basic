---
id: WN3
kind: slice
title: "A wait runs on its thread's own section: object_wait, object_wait_bytes, port_wait_many and the wait half of channel_reply_wait are never refused for memory and need none to wake"
area: kernel
horizon: long
complexity: H
change_risk: H
epic: signals
blocked_by: [WN1, WN2]
refs: [Q-FA9, SGN0, OD422, OD451, CONCURRENCY, T354, ORG4, K22]
---

## Today

Every call in `free_of_obj0` (`kernel/src/user/trap.rs:3060-3146`) begins with `CallCx::new` (`trap.rs:2449-2453`, `2516`;
`call.rs:48-69`): the hart's spare section or a new one (`call.rs:198-209`), then `fit_call` (`observe.rs:1019-1022`: about 12.4 KB
of rooms plus 8 bytes per admitted thread and 16 per live port). Either refusal is the call's NO_MEMORY. A thread that sleeps keeps
the hart's spare, gives the rooms back (`obs_idle`, `waits.rs:75`, `94`, `1085`, `1102`) and, woken, makes them again in a loop that
waits for memory (`awake`, `waits.rs:27-41`, called at `46`, `1020`, `1641`).

## The change

1. **`CallCx::own() -> Option<CallCx>`** in `call.rs`: `thread::own_sec_take()?`, then exactly what `CallCx::new` does after its
   section is in hand (`call.rs:49-52`, `58-68`), with **no `fit_call`**. `None` only when the thread has no own section (a kernel
   thread) or it is already in use.
2. **`begin_cx`** (`trap.rs:2449-2453`): for `OBJECT_WAIT`, `OBJECT_WAIT_BYTES` and `PORT_WAIT_MANY`, `*cx = CallCx::own()`; if that
   is `None`, `debug_assert!(false)` and fall to `CallCx::new()?` as today. Every other call is unchanged here (WN5, WN6).
3. **`give_section`** (`call.rs:257-260`): a section with `own_of_thread` goes to `thread::own_sec_put` after `clear_call`, never to
   the hart and never dropped. Its two rooms are kept.
4. **`Section::idle`** (`observe.rs:1025-1027`) and **`ObjsCx::obs_awake`** (`3281-3283`) return at once for an own section. So
   `awake` (`waits.rs:27-41`) is a no-op for these calls: at `46` (`forget_wait`, `object_wait`) and `1020` (`port_block`).
5. **`channel_reply_wait`'s wait half.** The hot path already ends the write half and begins a new context for the wait
   (`wait_cold_end` in `hot.rs`: `CallCx::new_patient`, then `reply_wait_wait`). Change that `new_patient` to `CallCx::own()`, falling
   back to `new_patient` only on `None`. On the full path (`waits.rs:1223-1232`, `1276`) do the same: `call_end` the write half's
   context, then begin `CallCx::own()` for `reply_wait_wait`. The wait half is a `port_wait_many`: it moves no handle.
6. **Wakes these calls make** (a port's rule waking another waiter, `waits.rs:1100`, `1027`, `1150`) find no room for thread ids
   and go on the chain (WN1). That is the normal path here, not an overflow.
7. **The hot path** needs no change: each of its refusals (`take_answer`, `hot.rs:403-415`; a registration without room) is already a
   fallback to the full path, which can now not refuse.
8. `kobjects.rs:124-175` (the kernel's own thread waiting on its own table) keeps `CallCx::kernel`, `obs_idle` and `awake`: it is not
   a system call. It is listed for T354 in WN8.

## What an own section may be asked for

Its rooms are four removed-handle notes and four references. These three calls remove no handle and hold no reference past a lookup
(checked: the users of `push_release` are reads, writes, calls, socket commits and `close`; `kcore/src/ipc.rs:3265`, `3455`, `3558`,
`3563`, `6310`, `6402`; `ipc_hot.rs:803`, `1468`, `2902`). `Answer::gone_short` stays 0; the existing audit reads it.

## Documents, same PR

`SYSCALLS.md`: `object_wait`, `object_wait_bytes`, `port_wait`, `port_wait_many`: "never NO_MEMORY" (for `port_wait_many`, "once WN4
is in": if WN4 has not merged, say NO_MEMORY only for the records' buffer). `channel_reply_wait`: its wait half likewise.
`INVARIANTS.md`: a thread asleep in one of these calls holds its own section and nothing of the heap for the call.

## Not to do

Do not put `channel_call`, `channel_call_resume` or any call that moves handles on the own section (WN6 says why). Do not give the
own section room for thread ids. Do not keep the hart's spare across a sleep for these calls.

## Acceptance

Tests first.

- **Suite, `fault-alloc`, at `-smp 2` and `-smp 4`:** `a_wait_is_never_refused_for_memory`: with `arm_persist(1)` (every class-R
  allocation of the thread fails) each of: `object_wait` that times out; `object_wait` ended by a signal from another thread;
  `object_wait_bytes`; `port_wait_many` on an empty port that times out; `port_wait_many` woken by `port_queue` from another thread
  (accept NO_MEMORY here only until WN4, and say so in the test); `channel_reply_wait` whose reply is sent and whose wait times out.
  No status is NO_MEMORY. Fails before (the entry refuses).
- `a_woken_wait_makes_no_allocation`: arm at the wake (the waker pauses the count until it has signalled): the count of the armed
  thread's allocations from wake to return is 0.
- `a_hart_keeps_its_spare_while_a_thread_sleeps`: after a thread blocks in `object_wait`, a second thread's `handle_close` on that
  hart allocates no new section (count 0 with the spare present before).
- **Negative control:** feature `fault-wait-on-hart-section` (step 2 skipped) makes the first test fail.
- **Host:** `kcore` tests of `Section::new_own` (rooms kept by `clear_call`, `idle` a no-op).
- `ksys/tests/wait_calls.rs` and the suite's wait, port and reply-wait tests pass unchanged.
- One lock-census boot. **Fable review, own PR.**
