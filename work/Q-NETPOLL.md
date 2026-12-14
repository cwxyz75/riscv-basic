---
id: Q-NETPOLL
kind: decision
title: "netd has no 10 ms safety poll since SIO5; NET-SPEC and S9-SPEC still ask for one: amend them?"
area: net
horizon: long
refs: [OD385, T330, SIO5]
---
SIO5 (from T330) says: netd has no idle poll; it sleeps until its next timer or an event. It is built so (OD385). The specs still say otherwise:

- NET-SPEC 5.5 (and the table in section 13, and 8.1 step 6): "Both loops re-poll their rings at least every 10 ms regardless of events",
  the wait ending at `min(core.next_deadline(), now + 10 ms)`; Q17 (`net_lost_doorbell_does_not_hang`) states its bound by that poll.
- S9-SPEC 7.2: the same wait, and P = 32 connections served "round robin" for each direction; the note after 8 says a timer is late by at most
  the 10 ms safety poll. netd now serves 32 ready streams a pass in the order they became ready.

What stands: `netdrv` keeps its poll, so a doorbell `netd` never sends (the `fault=no-doorbell` control) still costs at most 10 ms. What is
gone: a doorbell **from** `netdrv` to `netd` that is lost, or a bit a peer clears, is not noticed until the next event or timer of `netd`.

**Which?** (1) Amend both specs to what is built (recommended: CONCURRENCY rule "wait for the thing, not the time" asks for it, and the
doorbell's announce, fence and re-check is what makes the wake correct). (2) Keep a poll in `netd` only while a ring is attached, at a long
period (seconds) as a fault net, and amend the number. (3) Keep the 10 ms poll, and give up the idle stack sleeping (T330's finding).
