---
id: Q-LIBCWALL
kind: decision
title: "The C library has no wall clock: should it take clockd's offset?"
area: libc
horizon: near
refs: [EPL2, OD390, SIG4, Q-OS11]
---
EPL2 asks that a `CLOCK_REALTIME` timer convert an absolute time through `clockd`'s offset. The C library has no such offset to convert through:
`clock_gettime(CLOCK_REALTIME)`, and every timed wait on it, is time since boot, and no program a shell starts is given a way to ask `clockd`. EPL2
therefore keeps `timerfd` on the clock `clock_gettime` gives (OD390): applying the offset to `timerfd` alone would put a time computed with
`clock_gettime` decades in the past.

Choose:
- (a) a slice gives libc the wall clock (how a program reaches `clockd`; `clock_gettime`, the timed waits of the threads library and `timerfd`
  move together; a step of the clock is where `TFD_TIMER_CANCEL_ON_SET` and SIG4's REALTIME timers come in);
- (b) `CLOCK_REALTIME` stays time since boot until SIG4.

Related, for the same ticket's "survives fork and passing": `posix_spawn` passes only the three standard streams (noted under Q-LIBCWAIT), and an
`eventfd`, `timerfd` or `signalfd` cannot be one of them. A `fork` child has them.
