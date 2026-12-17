---
id: CALL1
kind: slice
title: "channel_call (umbrella, in the no-retry epic): replies by out-of-band reply id, resumable interrupted calls, withdraw of unread requests; local clients stop resending and the request-id machinery goes (OD379, OD421)"
area: ipc
horizon: long
complexity: H
change_risk: H
epic: no-retry
blocked_by: [CALL2, CALL3, CALL4]
refs: [OD379, OD421, OD189, OD193, OD208, OD364, OD376, FZ1, T142, SIG4, NR0, SYSCALLS]
---

**What.** OD379, as revised by OD421 (2026-12-17): local IPC behaves like a local system call. A call either did not happen or has
one outcome. It lands before FZ1, which waits on this item. It became part of the `no-retry` epic on 2026-12-17 (NR0). This item is
the umbrella, and the work is in CALL2 to CALL4.

**What OD421 changed in OD379's design.** OD379 chose "between (b) and (c)":
- the kernel stamps a call id into bit 31 of the request's first word;
- servers mark replies, and the kernel matches them by that word;
- a plain write carrying a stamped id is refused.

The audit of 2026-12-17 found no relay that passes ids through. It also found that the reserved bit collides with plain traffic that
already sets it: the console's events (`0xFFFF_FFFF`), fork's id prefix, the shell's pid messages to procd, unmasked counters, and
fuzzer bodies. The owner chose the proper design instead, "Out-of-band reply ids" (QNX's `rcvid`):
- a read of a call request returns a kernel-issued reply id;
- the server replies by that id;
- the reply goes to the call and never enters the queue;
- the kernel never reads a message's bytes to match a call.

It is (c)'s behaviour without one-shot reply *capabilities*: an integer id costs no handle-table slot, which was the cost OD379 avoided.
Eight specs were amended with the owner's approval: KERNEL-V1-SPEC, SCHED-SMP-SPEC, W-SPEC, R-SPEC, NET-DESIGN, S4-SPEC, SD-SPEC and
OS-ARCHITECTURE.

**Kept from OD379 as written:**
- interrupted calls kept and resumable, at most four per thread, the fifth abandoning the oldest;
- withdraw of an unread request, with its handles back in reserved slots;
- a caller that dies leaves no stray reply;
- a server learns of a gone caller from its reply's answer (CALLER_GONE);
- **state a server grants comes back as a handle in the reply**, so a dropped reply undoes it (the rule T142's `F_SETLKW` must follow),
  and a grant's handle comes with every grant;
- local clients stop resending, and OD189's "a timeout means outcome unknown" stays.

## Tickets

| Ticket | What | Blocked by |
|---|---|---|
| CALL2 | Kernel: the call record from enqueue, per-pair reply ids, `channel_read` returns the reply id, `channel_reply` and `channel_reply_wait` V2, CALLER_GONE, no payload matching, `channel_read_txid` removed, the global call counters removed | — |
| CALL3 | Kernel: an interrupted call is withdrawn (NOT_DELIVERED, handles back to reserved slots) or parked (four per thread) and resumed with `channel_call_resume` | CALL2 |
| CALL4 | User space: `rt::service` replies by id, the direct repliers follow, every resend and late drain goes, fork's id prefixes go, `proto::retry`, the id tables and REQUEST-IDS are deleted, and the resume API is added for SIG4 | CALL2 (its step 6 needs CALL3) |

NR12 and NR13 wait for CALL4, which deletes the resends in the client functions they also edit. NR1 edits `call_reply`'s pager wait.
If CALL2 lands first, NR1's `channel_call` hole is gone: the reply is copied from the call record, and NR1 only has to keep the remake
on a pager page.

**Rules:** NR0's, for every ticket. That means acceptance tests written first; no smoke or soak run by the engineer; the lock census
before the PR of a ticket that changes locking; Fable review for CALL2 and CALL3. The ABI major is bumped once for the epic, in NR9.
