---
id: NR8
kind: slice
title: "A channel end's READABLE and PEER_CLOSED count only what a read can take now, so no reader that waited on them is answered SHOULD_WAIT; the second reader of an end sleeps until the held message comes back or another arrives"
area: kernel
horizon: long
complexity: M
change_risk: M
epic: no-retry
blocked_by: []
refs: [NR0, OD419, OSP4, IPF1, OD326, OD364, WOB3, P1, SYSCALLS, CONCURRENCY]
---

**Why.** In the SHOULD_WAIT review of 2026-12-17 (`docs/records/should-wait-audit-2026-12-17.md`) the owner ruled that SHOULD_WAIT
means only "would block". A signal that says "ready" followed by a read that says "would block" is a request to call again: the
reader wakes, reads, is refused, and waits on a signal that is still up. That is a spin.

## Today

- An end's READABLE is `!queue.is_empty()` (`kcore/src/ipc.rs`, the `KObj::Channel` arm of the signal word, ~:3470).
- A message stays in its place in the queue while a read holds it, in one of two ways:
  - OSP4 part 3: a held read, `Message::held`, counted by `Channel::held_msgs`;
  - IPF1: a one-section read that has it out, `out`. `Message::is_held` is `out > 0 || held`.
- So when the only queued message is held, READABLE is up, but a second reader's `channel_read` skips the held message and answers
  SHOULD_WAIT.
  - SYSCALLS.md `channel_read`, "Two readers of one end", says the reader "may be answered SHOULD_WAIT again and again for the length
    of the first read's copy". That copy is up to `MAX_MSG_BYTES` in 16 KiB pieces.
- PEER_CLOSED is up whenever `peer_closed` is set. While a held message is queued on such an end, though, a read that finds nothing
  else answers SHOULD_WAIT, not PEER_CLOSED, because the message may come back. A reader waiting on `READABLE | PEER_CLOSED` spins
  the same way.
- A put-back already asserts READABLE, telling the end's waiters and EDGE bindings, and wakes the `channel_call`s waiting for its
  number. A `channel_call`'s reply half already never answers SHOULD_WAIT.

## The change

1. **Count what a read can take.** Keep `takeable` exact beside `held_msgs`. It is the queued messages that are neither held nor out.
   - Make it one counter, adjusted where a message is queued, held, sent out, put back or taken, in the same holds that adjust
     `held_msgs` and `queued_cost` today. Never compute it by walking the queue.
   - If `out` is per message today, count the out messages in the queue as `held_msgs` counts the held ones.
2. **READABLE is `takeable > 0`.**
   - When a read holds or takes the last takeable message, READABLE goes down in that hold.
   - When a put-back or a new message makes one takeable, READABLE goes up and is asserted. WOB3's "a write asserts READABLE whether
     or not it was up" stays.
   - The port ready lists that follow the signal must stay exact (P1: `settle`'s cascade). Run the same settle on hold and put-back
     that a take and a write run now.
3. **PEER_CLOSED counts the same way.** It is up when the peer is closed **and** nothing is held or out. A held message taken for
   good raises it, so an EDGE binding fires: that is the existing "asserted again" behaviour, which then becomes the one time it
   rises. A put-back on a closed end raises READABLE and leaves PEER_CLOSED down until that message is taken.
4. **The read's answers do not change.** A second reader that reads anyway, without waiting, still gets SHOULD_WAIT: "would block"
   is true. What changes is that a reader that waited on the signals is no longer woken to a SHOULD_WAIT.
5. **Sockets.** Confirm that a socket's READABLE (`!buf.is_empty()`) has no claimed-but-uncommitted state that a second reader
   cannot take. The two-section socket read restarts inside the kernel, and its claim leaves the bytes in `buf`, so check it. If such
   a state exists, apply the same counter. If not, write that down in a comment where READABLE is computed.

## Acceptance

- **Host:** `kcore` channel model tests (`ipc` model or `read_commit.rs`).
  - Two readers of one end, one message. While the first holds it, READABLE is down. On put-back it is up. On take with a closed peer,
    PEER_CLOSED rises once.
  - After every step, `takeable` equals a walk of the queue (the walk is the test's oracle only).
  - Mutation check: leave READABLE as `!queue.is_empty()`, and the model's "woken reader gets SHOULD_WAIT" assertion fails.
- **Suite:** `a_second_reader_of_an_end_sleeps_while_the_only_message_is_held`.
  - Reader A reads a 1 MiB message into a buffer in a slow pager's VMO, so the copy takes a while.
  - Reader B waits on READABLE. B is not woken until A's copy fails and puts the message back (B then gets it) or until a second
    message arrives.
  - Count B's wakeups and assert that no wakeup ends in SHOULD_WAIT.
- **Docs:** SYSCALLS.md `channel_read` "Two readers of one end": delete the "again and again" sentence and state the signal rule. The
  signal table says READABLE and PEER_CLOSED of a channel end count only what a read can take.
