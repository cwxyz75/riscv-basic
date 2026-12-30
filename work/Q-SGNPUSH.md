---
id: Q-SGNPUSH
kind: decision
title: A message pidd cannot write for want of memory or quota has no event that ends the refusal; what should wake the program
area: signals
horizon: long
refs: [SGN7, OD480]
---

**Found in SGN7's review.** `pidd` writes signals and child events to a process's connection; a write refused for memory or quota
(not for a full queue, which `WRITABLE` ends) is not timed (CONCURRENCY rule 2), so `pidd` tries one refused connection again at each
event it serves, and a connection's own requests try its own. A program asleep in `waitpid` whose push was refused, in a system where no
other event reaches `pidd`, sleeps on (rule 3: what is waited for is not certain to happen).

**Options.** (A) A notice that takes no memory (a signal bit on the client's end meaning "ask me"), the program then fetching by a call.
(B) Reserve a message's room when the entry is made. (C) A kernel event for quota or memory coming back (T354). (D) Accept it.
