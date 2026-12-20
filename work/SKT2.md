---
id: SKT2
kind: slice
title: "accept is a call that brings a fresh socket pair and takes one waiting connection; one bit on the listener says that connections wait; posted accepts and their four notices go"
area: net
horizon: long
complexity: M
change_risk: M
epic: sockets
blocked_by: [SKT1]
refs: [SKT0, OD207, OD390, OD411, OD421, OD427, OD442, S9-SPEC]
---

## Today

- `listen` and each `accept` post an accept: a channel and a socket pair whose client halves stay in this process (`rt/src/net.rs:395-660`). `netd` matches an established connection with a posted one and sends ACCEPTED with its cookie.
- If another process reads that message it drops it, and the connection with it (:626-628). ROOM, QUEUED, ACCEPT_STARVED and `owes_post` patch other gaps.
- A connection whose buffers the account cannot pay for is aborted after it was established (`netd.rs:1973`).

## The change

1. **`ACCEPT`**, a call on the listener's channel carrying `netd`'s halves of a fresh channel and socket pair. The accepting program makes the pair, so it pays. The answer is the two addresses, or NONE_WAITING with the halves closed.
   `listener_request` (:1460) does not get the request's reply token today: pass it, and answer with `core.reply`.
2. **The bit** USER_0 on the listener's channel: a connection waits. `netd` sets it at **every** arrival, so EPOLLET and EDGE see each (IPK1), and clears it, before it answers, when its queue empties.
3. **The client** looks at the bit first and makes the pair only if it is up. On NONE_WAITING (another process took it) it waits for the bit. That is a wait for an event, not a retry: the bit was cleared before the answer was sent.
4. **The charge is at the match (OD442 (1)).** An accepted connection's socket is made, and charged to the caller of `ACCEPT`, when the call is matched with the connection at the head of the queue. While queued, the connection and what it receives are charged to the listener's account; that charge ends at the match. If the caller's charge is refused, the answer is NO_BUFFERS (`ENOBUFS`), as when Linux has no memory for a socket; the connection stays at the head of the queue and the bit stays up. This replaces OD411 (8)'s charge "when the handshake completes" (S9-SPEC 5.9, as amended on 2026-12-15): delete the refusal path that ignores the completing ACK, and the abort after establishment (`netd.rs:1973`).
5. **A caller that has gone (OD442 (5)).** An `ACCEPT` that comes back unread leaves the queue as it was: nothing was matched. If `netd` matched it and `core.reply` returns CALLER_GONE (OD421), `netd` closes the halves the call carried and puts the connection back at the head of the queue, with the bit up. `netd` moves no data into the carried socket before the reply is delivered, so nothing is lost. Nothing waits or retries: the next `ACCEPT` takes it.
6. **Delete** in `rt::net`: `Posted`, `post`, `owes_post`, `needs_post`; in `svc`: `PostedSet`, and `cookies` if nothing else uses it; in `netd` and `netcore`: the accepts table, `starved`, `unheld`, ACCEPTED, ACCEPT_STARVED, ROOM, QUEUED. The accept queue in `netcore` and its backlog rule (OD411 (6)) stay.
7. `httpd` waits on the bit through its port.

**A recorded exception to "no wake-all".** One arrival raises a level that every process blocked on this listener sees. Each looks at the bit; the first to call takes the connection, and a later one may make a pair and be told NONE_WAITING. The cost is bounded by the processes blocked on one listener. A pool that wants one wake uses one port for its threads, as `httpd` does. Count the calls per connection in the four-process test: at most 4.

## Acceptance

- **Host:** `netcore/tests`: the bit equals "the queue is not empty" after every step of a random run, and each arrival asserts it.
- **Suite:** `four_processes_accept_from_one_listener_and_lose_none` (1,000 connections, each served once), `a_listener_waits_for_the_bit_and_nothing_else` (system calls counted), `a_refused_accept_leaves_the_connection_waiting` (failalloc on the caller's account: the connection is still at the head), `an_accepter_that_dies_after_the_match_loses_no_connection` (the caller exits between call and reply; the next `accept` gets the connection and its data), `an_edge_triggered_listener_hears_every_arrival`.
  Delete `net_listener_is_told_when_room_returns` and `net_queued_notices_never_crowd_out_an_answer`; rewrite `net_stream_cookies`.
- **Mutation check:** clear the bit after the answer: the four-process test hangs, and its own bound reports it.
- The PR states lines deleted. Default review; Opus on `netd`'s part.
