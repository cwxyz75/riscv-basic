---
id: IPF1
kind: slice
title: "ipc-fast 1: channel_call in at most two lock sections; a reply-and-wait call; rt::service::run replies and waits in one call and takes batches"
area: ipc
horizon: long
complexity: H
change_risk: H
epic: ipc-fast
blocked_by: [OLF0]
refs: [IPF0, OD278, DC1, L24, KW1, R4, docs/prompts/sync-scale.md]
---

**What.**

1. **`channel_call` in at most two lock sections** of its channel on the fast path: one to enqueue the request and register for
   the reply, one to take the reply. Today it takes about ten, counting `notify_sync`, `commit_wake`, `forget`, `finish_read`, the
   `pi_revoke` section and `direct_call`'s `notify`.
   - The priority edge (DC1) and its revocation ride in those sections, or after them with no object lock.
   - The hand-off (L24) stays.
   - `channel_read`'s separate `lend_to_reader` section merges into the read's section.
2. **A reply-and-wait call** (seL4's ReplyRecv, QNX's reply-then-receive).
   - It writes one message (bytes and handles) to a channel, then waits on a port for up to `capacity` packets, as
     `port_wait_many` does.
   - Its arguments are a versioned record (OD258) holding the channel, the message, the port, the buffer, the capacity, the
     deadline and the record size.
   - Errors: the write's errors first, with nothing waited for; then `port_wait_many`'s.
   - The name, number and record layout are the engineer's, recorded in an OD entry.
   - ABI bump; SYSCALLS.md; `abi_conformance.rs`; `syscall-tests.tsv`; `rt::sys`.
3. **`rt::service::run`** (`rt/src/service.rs`, about line 672) replies through the new call and takes batches through
   `port_wait_many` (up to 16 packets) instead of one packet per call.

After the registry epic (ORG4) `channel_call`'s full path takes no `OBJ0` (call ids atomic, no `UThread::call`, ORG4's wait protocol); its two sections are the call's own `OBJ` takes.

**Acceptance, written first.**
- Suite `channel_call_takes_two_sections`: KSC1's counters around a `channel_call` round trip with a server blocked in the new
  call; the client's call takes its channel's `OBJ` at most twice. Today it takes about ten.
- Suite `reply_and_wait_*`:
  - the reply is delivered and the next request is taken in one call;
  - a write error returns before waiting;
  - a deadline with no request returns TIMED_OUT with the reply delivered;
  - a killed server stops waiting.
- `ipc_model` gains the operation and its reference.
- The services' suite tests stay green with the new loop. These are the independent check: the real servers, unchanged clients.
- INVARIANTS DC1 (the edge's sections).

**Review.** **Fable**, in this PR. **PR.** One PR into `epic/ipc-fast`.
