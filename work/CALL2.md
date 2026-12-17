---
id: CALL2
kind: slice
title: "channel_call replies by reply id: a read returns the call's reply id, channel_reply gives the reply straight to the call (never through the queue), CALLER_GONE when it has ended; the kernel stops reading messages' first words"
area: ipc
horizon: long
complexity: H
change_risk: H
epic: no-retry
blocked_by: []
refs: [CALL1, OD421, OD379, OD364, OD365, OD161, DC1, IPF1, KERNEL-V1-SPEC, SCHED-SMP-SPEC, W-SPEC, R-SPEC, SYSCALLS, INVARIANTS, CONCURRENCY]
---

**The owner's ruling (2026-12-17, OD421): out-of-band reply ids** (QNX's `rcvid`). KERNEL-V1-SPEC, SCHED-SMP-SPEC, W-SPEC, R-SPEC and
NET-DESIGN were amended the same day with the owner's approval. Read KERNEL-V1-SPEC's amendment "(second)" of 2026-12-17 first: it is
the contract. This ticket builds everything in it **except** interrupted calls and withdraw, which are CALL3.

## Today (research of 2026-12-17, `main` at 3f54391c)

- **The full path** (`kernel/src/user/waits.rs:1150-1313`): `channel_call`, `channel_call_inner`, `admit_caller`, `call_send_free`,
  `call_reply`.
  - The call number comes from a **global atomic** `NEXT_CALL` (waits.rs:8). `pi_call_begin` runs before the send.
  - The request is written by `ksys::channel_call_send_staged` (`ksys/src/wait.rs:1000`): `call_record` (:1106), `call_write`, then
    `ipc::channel_write_from(..., Some((caller, call)))`. The txid is read as the request's first 4 bytes **after** the write (:1074).
  - **The caller is registered only while it sleeps** (`call_sleep`, :1264, `ObsKind::Call(txid)`; `forget_wait`, :1282). Between
    the enqueue and the first registration there is no record, and a reply that comes then is found only by the predicate
    (`reply_ready`, `pick_at`, `kcore/src/ipc.rs:1189`).
- **The hot path** (`kernel/src/user/hot.rs:1662-1901`; `kcore/src/ipc_hot.rs:224-269`). Its call number comes from **another global
  atomic**, `HOT_CALLS`. The call is registered on the caller's own end in the same take of the pair's locks that queues the request
  (`register_call_in`, `kcore/src/observe.rs:1850-1917`).
- **How a reply finds its caller.**
  - Each end has `calls: FMap<u32 txid, CallEnt { head, serial, queued }>` under its slot lock (`ipc.rs:326`, `observe.rs:274-295`).
  - `put_message` (`ipc.rs:2754`) takes `txid_of(data)` of **every** message of 4 bytes or more. `call_wake_in`
    (`observe.rs:2628-2665`) wakes every waiter chained on that id. Any message whose first word matches wakes the call.
  - The reply is a queued message on the caller's end, indexed in `by_txid: FMap<(u32,u64),()>` (ipc.rs:2890-2922).
  - A reply nobody waits for stays queued until something reads it or the end is destroyed.
- **Donation (DC1).** `Message::caller: Option<(tid, call_number)>` (ipc.rs:28); `pi_donate_for_call` when a read takes the request
  (`kernel/src/thread.rs:2685`); `pi_call_end` at the end of every path (`kcore/src/donate.rs:947-954`). The `held[txid]` table in
  SCHED-SMP-SPEC 4.8 was never built.
- **Servers reply with plain writes.** `channel_write` uses a0-a4, and **a5 is unread**. `channel_reply_wait`'s record is versioned at
  80 bytes (`abi/src/lib.rs:1063-1089`) and builds its write as a `[u64; 6]` (`ksys/src/wait.rs:97-122`); its hot half is
  `channel_write_hot` (hot.rs:657).
- **`channel_read_txid`** is used in production only by `rt::net`'s late-reply drain, which CALL4 deletes.

## The change

1. **The call record.** A live call is a record on the **caller's end**:
   `CallRec { id: u64, caller: Tid, call_no, state: Queued { serial } | Read { reader: Tid } | Replied(Message), reply buffers }`.
   - Keep it in the end's `calls` map, now keyed by the u64 id (replacing the txid-keyed `CallMap`). It is under the end's slot lock,
     as now.
   - Make it in the **same hold that queues the request**, on both paths. The full path then gets the hot path's
     register-at-enqueue, and the gap closes.
   - The caller's wait registration names the record. It is never re-made per sleep, and is removed only when the call ends.
2. **The id.** Issue ids from a **per-pair u64 counter** under the pair lock that the enqueue already holds. Ids never wrap in practice
   and are never reused.
   - Delete the global `NEXT_CALL` and `HOT_CALLS` atomics: they are written by every call on every hart.
   - The DC1 call number becomes per thread (a counter in the thread's donation node), so no shared line is written.
   - Store the id in the queued request (`Message::caller` becomes `Option<CallTag { tid, call_no, id }>`).
3. **Reads return the reply id.**
   - `channel_read` returns it in a3 (0 for a plain message). The full, hot and one-section read paths (OD365) all fill it from
     `Message::caller`.
   - Document it in SYSCALLS.md, together with the new contract that the kernel reads no message's bytes.
   - The ABI major is bumped once for the epic (NR9). Note this change in that bump's line.
4. **`channel_reply(channel, reply_id, bytes, nbytes, handles, nhandles)`**, a new call:
   - Under the pair lock, look the id up in the peer end's `calls`, in O(log n). The record must be in `Read` state.
   - **Live:** stage the reply into the record (`Replied(Message)`), charged as the caller's queued data is today, then wake the
     caller in the same hold and revoke its lend (the edge ends on reply, SCHED-SMP-SPEC amended).
   - **Not live** (ended, or never a call): answer CALLER_GONE (-17), and close the reply's handles. The server's grant comes back as
     PEER_CLOSED. Nothing is queued.
   - Refusals for room (QUOTA, NO_MEMORY) answer at once, nothing changed (rule 4). The server then sends a header-only error reply
     (NR12's rule).
   - Make it a hot-path call too: stage, look up, hand off. It is the reply half of the tuned round trip, and it no longer inserts into
     a queue or matches anything.
5. **`channel_reply_wait`.** Its record gets a V2 word: `reply_id`. When it is non-zero, the write half is a `channel_reply`. Bytes past
   the V1 record must be zero for V1 callers, as today.
6. **The caller takes its reply from its record**, not from the queue. Its copy-out is the same `copy_deferred` path as today, from the
   record's `Message`. A failed copy keeps the reply in the record, and the call reports as it does today; it never puts the reply into a
   queue.
7. **Stop reading payloads.**
   - Delete `txid_of` in `put_message`, `arrived`, `call_wake_in`'s by-id lookup, `by_txid`, `pick_at`'s txid range, and
     `channel_read_txid` (syscall, `abi`, `nr::TABLE`, SYSCALLS).
   - A plain message never wakes a call.
   - The chained-waiters walk (`chain_remove_map`, `call_wake_in` over several waiters on one txid) goes: one record, one waiter.
8. **Ending a call** (TIMED_OUT, kill, the thread's exit): remove the record under the caller's end's lock in O(log n). A reply already
   staged in it is freed, and its handles are closed.
   - The request may still sit in the server's queue. Its tag still names the id, and the server's eventual reply gets CALLER_GONE.
   - Withdrawing it is CALL3's.
   - A caller killed mid-call now leaves nothing queued on its end: replies never go there.
9. **Locks.** These are the existing per-slot `OBJ` locks of the pair, in their existing order, then `PI` for the lend. No new lock
   class and no global lock. Room for the record is made before the hold, as `call_room` does today. With room missing, the call answers
   NO_MEMORY with nothing sent.

## Acceptance

- **Host:** `ksys/tests/` and `kcore` IPC models.
  - Call, read (reply id returned), reply (delivered to the record).
  - A reply after a timeout: CALLER_GONE, handles closed, nothing queued anywhere.
  - A plain message with the same bytes as a call's old txid wakes nothing.
  - Ids are unique per pair across 10^6 calls.
  - Mutation checks: a reply that is also queued; a record made only at sleep, which a reply racing the sleep catches.
- **Loom:** a reply against a timeout against a kill of the caller. Exactly one of "delivered" or "CALLER_GONE".
- **Suite:**
  - `channel_call_times_out_but_the_request_was_sent` (`suite.rs` ~:10726) becomes "the late reply answers CALLER_GONE to the server,
    and nothing reaches the caller's end".
  - `wait_and_call_argument_edges` (~:10877) and `channel_call_skips_unrelated_messages` (~:10705) are rewritten under reply ids.
  - New: `a_reply_never_enters_the_callers_queue`; `a_killed_caller_leaves_nothing_queued`.
- **Bench:** the counted hot path of `channel_call` (`bench/counts.tsv`), measured before and after, and recorded in the PR.
- **Docs:** SYSCALLS.md for `channel_call`, `channel_read`, `channel_reply`, `channel_reply_wait` and the statuses, and the removal of
  `channel_read_txid`. INVARIANTS: the call record's row, the ids, and the donation edge's end.
- **Lock census and Fable review** (NR0).
