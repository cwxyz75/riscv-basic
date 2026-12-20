---
id: IPK5
kind: slice
title: "Kernel: a channel_call that times out or whose caller is killed takes its request back when the server has not read it, and says so"
area: ipc
horizon: long
complexity: M
change_risk: H
epic: ipc-kernel
blocked_by: [DSC0]
refs: [IPK0, OD421, OD431, SYSCALLS, INVARIANTS]
---

## Today

An interrupt withdraws an unread request with its handles (CALL3). A timeout or a kill leaves it in the queue, so the server still acts on a request nobody waits for.
Paths: full, `call_reply` (`ksys/src/wait.rs:1542`, `kernel/src/user/waits.rs:1345-1527`); hot, the deadline branch of `call_wait_reply` (`kernel/src/user/hot.rs`, near :1980). `call_interrupt` (`kcore/src/ipc.rs:3084`) parks a call whose request was read; a timeout must end it.

## The change

1. `call_interrupt` takes `Unread::Park` (an interrupt) or `Unread::End` (a deadline or a kill). With `End`, a request already read answers `Delivered` and `call_end` follows as now.
2. The full path calls it with `End` when the deadline passed or the caller is being killed. The hot path gives a passed deadline to the cold path, which has the handle table; a timeout need not be fast.
   **Handles:** a call that was parked gave up its held slots (`call_finish`, `waits.rs:1345`), so a timed-out `channel_call_resume` has nowhere to put them back. If the server's read failed and put the request in the queue again, `withdrawn_back` with no held slots would release every handle. So with `End`, withdraw a request with handles **only if the call still holds a slot for each**; else end the call as delivered. Check what today's interrupt path does in that state, and fix it here if it loses them.
3. **A reply that arrived in between** (`Interrupt::Take`): take it once more and succeed. This is bounded: the reply is there, or the peer is gone.
4. **Telling the caller.** The status stays TIMED_OUT. `a1` is 1 when the request was withdrawn and its handles are back in their slots, else 0. Set it on **every** TIMED_OUT, the hot path's and `channel_call_resume`'s included. NOT_DELIVERED is not used here: callers read it as an interrupt.
5. `rt::rpc`: `CallError::TimedOut { delivered: bool }`, and `sent()` uses it, or callers would treat returned handles as gone.
6. **A deadline of 0** never waits, so the request would always come back: refuse it with INVALID_ARGS, for `channel_call` and `channel_call_resume` both (OD440). A request that came back unread was never seen, so a client may send it again as a new call. Fix the one test that sends it (`suite.rs:11694`) and check for other callers.
7. A killed caller's handles go with its table, as now.

## Acceptance

- **Loom** (`withdraw_model`, `reply_race_model` in `hot_concurrency.rs`): deadline against the server's read and against its reply: exactly one of withdrawn, read, or answered. Negative control: withdraw a held message.
- **Suite:** `a_timed_out_call_the_server_never_read_leaves_nothing_behind`, `its_handles_come_back`, `a_timed_out_call_the_server_read_says_so`, `a_resumed_call_that_times_out_never_loses_handles_it_says_came_back`, `a_killed_callers_request_is_withdrawn` (replaces `a_killed_caller_leaves_nothing_queued`).
- Fix the stale sentence in SYSCALLS.md's `thread_interrupt` (it says an interrupted call leaves its request queued). Census boot. **Fable review.**
