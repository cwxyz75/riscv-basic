---
id: SGN8
kind: slice
title: "sigqueue with a value, and real-time signals that queue, in order, paid for by the sender"
area: signals
horizon: long
complexity: M
change_risk: M
epic: signals
blocked_by: [SGN7]
refs: [SGN0, T149, SIG2]
---

## The change

1. In the server's entry, real-time signals (34 to 64) are a queue per target, ordered by number then arrival, each `{ signal, value, sender PID }`. Standard signals keep their one bit and the first `siginfo`.
2. A queued signal is charged to the **sender's** account, as memory; at its limit `sigqueue` is EAGAIN, as POSIX says. The charge returns at delivery or at the target's end. There is no fixed count (`_SC_SIGQUEUE_MAX` is -1).
3. The push (SGN7) carries up to 32 a message. libc keeps them in the process's queue, in blocks taken when the message is read. The server sends the next message when the last is acknowledged, so a slow program's signals wait in the server, where they are charged.
4. Delivery takes the lowest number first. `sigwaitinfo`, `sigtimedwait` and `signalfd` return the value and sender. `pthread_sigqueue` within the process. `SI_USER`, `SI_QUEUE`, `SI_TIMER`, `SI_TKILL` are right.

## Acceptance

- **Host:** `pidtable` model: order, counts and charges against a reference.
- **C, against a kept Linux transcript** (macOS has no real-time signals): `sigrt.c`. **Open POSIX:** `sigqueue`, `sigwaitinfo`, `sigtimedwait`.
- **Suite:** `ten_thousand_queued_signals_arrive_in_order`, `a_sender_at_its_limit_gets_eagain_and_the_target_is_unhurt`. Default review.
