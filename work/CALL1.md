---
id: CALL1
kind: slice
title: "channel_call: kernel-stamped ids, marked replies, resumable interrupted calls, withdraw; local clients stop resending (OD379)"
area: ipc
horizon: long
complexity: H
change_risk: H
refs: [OD379, OD189, OD364, OD376, FZ1, T142, SYSCALLS]
---

**What.** The owner's decision OD379 on what was Q-CALLABANDON (the question and the other options: git history of `work/Q-CALLABANDON.md`).
Local IPC behaves like a local system call: a call either did not happen or has one outcome. Lands before FZ1.

## The design

1. **Between (b) and (c): the kernel stamps call ids and drops replies nobody waits for.**
   - **Stamped ids.** `channel_call` writes the request's transaction id itself, from a counter per end with a reserved bit set (bit
     31, say). An id with that bit cannot be reused while its call is live, so a reply cannot reach the wrong caller.
   - **Replies are marked.** A server sends a reply with a REPLY flag on `channel_write` or through `channel_reply_wait`. Most servers
     reply through `rt::service`'s `send` and `send_handles`, so the change is mostly in one place.
   - **A marked reply with a stamped id that no caller waits for is dropped** when it is written, handles closed. There is no record to
     bound or fill.
   - **A plain `channel_write` carrying a stamped id is refused** (INVALID_ARGS). A relay that passes a caller's id through would
     otherwise have its forwarded request or reply dropped. With the refusal it fails loudly the first time it runs. Relays map ids,
     as any proxy does; one that uses `channel_call` downstream gets a fresh stamp and puts the original id back on its reply.
   - **Unmarked traffic is untouched.** Notices, and SIO2's pipelined `channel_write` plus `channel_read_txid`, use ids without the bit.
   - **The audit.** Every caller that picks its own id, and every server that relays one, needs checking. A grep for "relay" and
     "forward" names clockd, fsd, launcher, registryd, netd, memd and rngd; which of them actually pass ids through is not yet checked.
   - **Not (c).** One-shot reply rights would change every server's reply path and the tuned hot path (IPF1, OD364). Stamped ids,
     the reply mark and the check on write give callers the same behaviour.
2. **Waiting calls belong to the thread, and a thread keeps up to four interrupted calls.**
   - **After TIMED_OUT** the call is abandoned.
   - **After INTERRUPTED** it stays registered and its reply is kept, so libc can run the handler and then resume waiting for the same
     id without sending again. Other system calls, including IPC inside the handler (a `write()` to a file is allowed there), leave it
     alone. It ends only by being resumed, explicitly abandoned, or the thread exiting.
   - **A fifth interrupted call** abandons the oldest. A handler that leaves with `siglongjmp` therefore leaves at most four behind, and
     running out means one old call is abandoned.
   - **A caller that dies mid-call** leaves no stray reply: thread exit abandons its calls. This covers a process that dies while
     another holds the end, as with sockets inherited across `fork`. Today a killed caller's reply stays queued.
3. **Withdraw.** When a call is abandoned or interrupted before the server has read the request, the kernel takes the request back from
   the server's queue, returns its handles, and reports a distinct status meaning "not delivered". Then `EINTR` is clean and
   `SA_RESTART` can restart safely, which matters once SIG4 makes interrupted calls common. The table slots that a request's handles
   left stay reserved until the call ends, so the handles can always go back; only calls that carry handles pay for this.
4. **How a server learns that a caller has gone.**
   - **A quick hint.** A reply to a call that was already abandoned returns a status to the server saying the caller is gone (as QNX's
     `MsgReply` does). It misses the case where a reply arrives while the call is interrupted and is dropped later, and it cannot be
     made complete without the kernel writing into a server's queue.
   - **The guarantee: state a server grants comes back as a handle in the reply.** A record lock, for example, is a token whose peer
     end the server keeps. If the reply is dropped at any point, its handles are closed, the server sees PEER_CLOSED on the token's
     peer and undoes the grant. The same covers a caller's process dying after it took the state, which a lock server must handle
     anyway (POSIX releases `fcntl` locks when the process exits or closes the file).
   - **Why it matters.** A scan of today's servers found none that holds a call open across a long wait (console input is a socket,
     `waitpid` does not wait in a server call, netd's long waits are notices); the scan was not exhaustive. But `F_SETLKW` and `flock`
     do nothing today (T142). Real record locks make `F_SETLKW` a held call, so T142's design must follow this rule.
   - **Later, if a server needs it.** A QNX-style early "caller wants to unblock" notice can be added after the freeze.
5. **Local clients stop resending.** Drop the halfway resend and OD376's margin. OD189's rule that a timeout means "outcome unknown"
   stays. POSIX retries (for example `connect` after `EINTR` giving `EALREADY` or `EISCONN`) come from the server's state, not a
   remembered id. Then check whether any local protocol still needs the server-side id table. The resend is part of OD189, so this
   needs owner-approved dated amendments to S4-SPEC, R-SPEC and SD-SPEC.
6. **Costs and timing.** The late-reply drain in `rt/src/net.rs` goes away. The suite tests that read a late reply after a timeout need
   rewriting. This changes `channel_call`'s contract (including the first 4 bytes of a request) and `channel_write`'s (the REPLY
   flag, and the refusal), so it lands before FZ1.

## Two points added by the owner's decision

- **The audit covers every plain `channel_write` on a channel**, not only callers that pick ids and servers that relay: the kernel judges a
  message by its first four bytes, so any message that starts with something else (raw data, a negative number) is refused if it has the
  reserved bit set. Every writer is checked, and the rule for a message's first word is written into SYSCALLS.
- **A grant's handle comes with every grant**, or the server has another way to learn that a later one was lost. A change to an existing grant
  (an `fcntl` lock upgraded or extended) under one handle per owner sends no handle, so a dropped reply would go unnoticed. The cost against a
  program's object quota is part of T142's design.

## Needs the owner

Item 5 (stop resending) changes OD189, which S4-SPEC, R-SPEC and SD-SPEC record: the dated amendments need the owner's permission before
they are written. Ask before starting that part.

**Acceptance, written first.** Suite tests, each failing on today's kernel: a reply to a timed-out call is not queued and its handles are closed;
an interrupted call is resumed and gets its reply after a signal handler has done IPC of its own; a fifth interrupted call abandons the oldest; a
caller killed mid-call leaves nothing queued; an unread request is withdrawn with its handles; a plain `channel_write` of a stamped id is
refused; a server replying to an abandoned call is told. Model checks for the races of reply, abandon and withdraw, with negative controls. The
counted hot path of `channel_call` (`bench/counts.tsv`) is measured before and after.

**Review.** Fable (kernel, IPC).
