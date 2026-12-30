---
id: Q-SIGCOST
kind: decision
title: Is a periodic signal timer of about 1 ms meant to be usable? A delivery costs about that on the CI machine
area: libc
horizon: long
---

**What was seen** (CI run 52816777184, `kernel (smoke m)`, debug kernel under TCG, four harts). `eintr.c` ran a 1 ms periodic `ITIMER_REAL`; the
signal thread used 37 s of CPU in about 44 s and the test never ended. A signal that catches a thread in its own code is delivered by the signal
thread and the handler's return goes through it too. Where that costs more than the period, the next signal is pending at every return, is
delivered before the thread runs an instruction, and the program makes no more progress. Linux does the same, with a period of microseconds. The
cost here is estimated at about 0.8 ms or more from the CPU times; it has not been measured directly. A CPU-time timer (`ITIMER_PROF`) may be
worse, if the process clock counts the signal thread's delivery work: not traced.

The test now uses a one-shot timer, so nothing checks a bound. No spec states one.

**The question.** Whether a bound on the cost of a delivery (and so on the shortest useful signal timer) is wanted, with a measurement and a
slice to meet it, or whether this is left as it is.
