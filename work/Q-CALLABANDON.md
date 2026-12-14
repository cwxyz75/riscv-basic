---
id: Q-CALLABANDON
kind: decision
title: Should the kernel dispose of the reply to a channel_call its caller gave up, and should local IPC clients stop resending
area: ipc
horizon: long
refs: [OD189, OD364, OD376]
---
**Raised** by the owner, 2026-12-14, on PR #1072 (LSC4): local IPC has the semantics of a network protocol, "and that's not correct".

**Today.**
- `channel_call` matches a reply by its transaction id. When the call ends as TIMED_OUT, "the reply may still arrive and can be read with
  `channel_read_txid`" (SYSCALLS.md, `channel_call`): the kernel keeps no record that the caller left, and the reply stays queued on the
  caller's end.
- So each client of a shared channel cleans up after itself. The net client (`rt/src/net.rs`, LSC4) remembers up to 16 abandoned ids for
  30 s and drains their replies before later requests; a reply later than that stays queued.
- A net request that changes state is resent once, half way to its deadline, with the same id; the server remembers a connection's 16 last
  ids (OD189, `svc::ids::MAX_IDS`). With many threads on one connection the client gives up instead of resending (OD376: a margin, not a
  proof). On a reliable local channel a request is not lost, so the resend helps only if the server dropped it or is slow.

**Other systems** (from general knowledge, not surveyed for this item): QNX and seL4 tie a reply to the one caller waiting for it, so
a reply to a caller that gave up has nowhere to go; QNX can also tell the server that the caller wants to unblock. Resending with a
remembered id is what RPC over a network does (NFS).

**Questions.**
1. Where does a late reply go?
   - (a) As today: it stays queued and every client drains its own.
   - (b) The kernel remembers the abandoned call's id on the caller's end (bounded) and discards the reply, handles included.
   - (c) A one-shot reply right per call, as seL4 and QNX: the reply to an abandoned call fails at the server. A larger change to the IPC
     interface.
2. Should a server be told that a caller gave up, so that it can stop the work?
3. Should local IPC clients stop resending? A timeout would then mean "outcome unknown", which OD189 already says a client must assume.
   OD189 was the owner's decision and S4-SPEC, R-SPEC and SD-SPEC were amended for it, so changing it needs dated amendments the owner
   approves.

**Bears on.** SIO2 (server-io: a pipelined client with outstanding requests by transaction id) builds on today's behaviour, so an answer
before it saves rework. The kernel freeze (FZ1) fixes `channel_call`'s contract. Callers that read a late reply with `channel_read_txid`
would need checking under (b) or (c).

**Recommendation** (agent, 2026-12-14, revised the same day after the owner's review; the decision is the owner's). Local IPC should
behave like a local system call: a call either did not happen or has one outcome. It should not behave like a lossy network. The
revision replaces a bounded record of abandoned ids, which one stuck server or careless thread could fill for everyone sharing an end.
1. **Between (b) and (c): the kernel stamps call ids and drops replies nobody waits for.**
   - **Stamped ids.** `channel_call` writes the request's transaction id itself, from a counter per end with a reserved bit set (bit
     31, say). An id with that bit cannot be reused while its call is live, so a reply cannot reach the wrong caller. Messages without
     the bit (notices, and SIO2's pipelined `channel_write` plus `channel_read_txid`) are untouched. Servers already echo the id they
     are given; every caller that picks its own id needs checking.
   - **A stamped reply that no caller waits for is dropped** when it is written, handles closed. There is no record to bound or fill.
   - **The waiting call belongs to the thread.** After TIMED_OUT the call is abandoned. After INTERRUPTED it stays registered and its
     reply is kept, so libc can run the handler and then resume waiting for the same id without sending again. The thread's next
     call of any other kind, or the thread's exit, abandons it. A handler that leaves with `siglongjmp` therefore leaks nothing, a
     thread has at most one such call, and a caller that dies mid-call (including a process that dies while another holds the end, as
     with sockets inherited across `fork`) leaves no stray reply. Today a killed caller's reply stays queued.
   - **Withdraw.** When a call is abandoned or interrupted before the server has read the request, the kernel takes the request back
     from the server's queue, returns its handles, and reports a distinct status meaning "not delivered". Then `EINTR` is clean and
     `SA_RESTART` can restart safely, which matters once SIG4 makes interrupted calls common. The table slots that a request's handles
     left stay reserved until the call ends, so the handles can always go back; only calls that carry handles pay for this.
   - **Not (c).** One-shot reply rights would change every server's reply path and the tuned hot path (IPF1, OD364). Stamped ids and
     the check on write give callers the same behaviour.
   - **What goes away.** The late-reply drain in `rt/src/net.rs`. The suite tests that read a late reply after a timeout need
     rewriting.
   - **Timing.** This changes `channel_call`'s contract, including the first 4 bytes of a request, so it lands before FZ1.
2. **The server is told, when it replies.** A reply to a call that was abandoned returns a status to the server saying the caller is
   gone (as QNX's `MsgReply` does), and the server undoes what it did. This comes from the same check as the drop in 1.
   - **Why.** A scan of today's servers found none that holds a call open across a long wait (console input is a socket, `waitpid`
     does not wait in a server call, netd's long waits are notices), but the scan was not exhaustive. More to the point, `F_SETLKW` and
     `flock` do nothing today (T142). Real record locks make `F_SETLKW` a held call, and a lock granted to an abandoned call would be
     held by nobody unless the server learns of it.
   - **Later, if a server needs it.** A QNX-style early "caller wants to unblock" notice can be added after the freeze.
3. **Local clients stop resending.** Drop the halfway resend and OD376's margin. OD189's rule that a timeout means "outcome unknown"
   stays. POSIX retries (for example `connect` after `EINTR` giving `EALREADY` or `EISCONN`) come from the server's state, not a
   remembered id. Then check whether any local protocol still needs the server-side id table. The resend is part of OD189, so this
   needs owner-approved dated amendments to S4-SPEC, R-SPEC and SD-SPEC.
