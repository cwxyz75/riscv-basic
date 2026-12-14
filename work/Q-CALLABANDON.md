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

**Recommendation** (agent, 2026-12-14; the decision is the owner's). Local IPC should behave like a local system call: a call either did
not happen or has one outcome. It should not behave like a lossy network.
1. **(b), plus a withdraw.** When a `channel_call` ends early (TIMED_OUT or INTERRUPTED):
   - **The server has not read the request yet.** The kernel takes the request back from the server's queue, returns its handles to the
     caller's table, and reports a distinct status meaning "not delivered". Then `EINTR` is clean, and `SA_RESTART` can restart the call
     safely. This matters once SIG4 makes interrupted calls common.
   - **The server has already read it.** The kernel records the txid on the caller's end and discards the reply when it arrives, closing
     its handles. The server's reply still succeeds, so it sees no error (as Zircon does).
     - The record is bounded per end and charged to the caller's quota. It is cleared by the reply or by the peer closing. When it is
       full, a new `channel_call` on that end fails.
     - A `channel_call` that reuses a txid still in the record is refused, because txids are chosen by user code.
   - **Interrupted, as opposed to timed out, after the server read the request.** The caller should be able to resume waiting for the
     same txid without sending it again (for example a flag on `channel_call`), so libc can run the handler and go back to waiting. Only
     a deadline passing, or an explicit choice by the caller, abandons the call.
   - **Not (c).** Reply rights change every server's reply path and the tuned hot path (IPF1, OD364). Callers would see the same
     behaviour as under (b).
   - **`channel_read_txid` stays.** It serves clients that pair `channel_write` with it (SIO2). Such a client owns its end of the
     channel and drops replies it does not recognise.
   - **What goes away.** The late-reply drain in `rt/src/net.rs`. The suite tests that read a late reply after a timeout need
     rewriting.
   - **Timing.** This changes `channel_call`'s contract, so it lands before FZ1.
2. **No kernel notice to the server.** The rule is that a server never holds a call open across a long wait (connect, accept, data):
   such waits are notices and signals, as in netd. A protocol that must hold a call is cancelled by a message carrying the txid. A QNX-style
   unblock notice can be added after the freeze if a server ever needs one.
3. **Local clients stop resending.** Drop the halfway resend and OD376's margin. OD189's rule that a timeout means "outcome unknown"
   stays. POSIX retries (for example `connect` after `EINTR` giving `EALREADY` or `EISCONN`) come from the server's state, not a
   remembered id. Then check whether any local protocol still needs the server-side id table. The resend is part of OD189, so this needs
   owner-approved dated amendments to S4-SPEC, R-SPEC and SD-SPEC.
