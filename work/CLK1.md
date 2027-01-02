---
id: CLK1
kind: slice
title: The kernel's clock object, timers armed on it, and the C library machinery it replaces
area: kernel
horizon: long
epic: clock
refs: [OD494, OD481, KERNEL-V1-SPEC, FS-SPEC, S4-SPEC, INVARIANTS-CK6]
---
Build the amendments of 2026-12-30 (OD494): KERNEL-V1-SPEC, FS-SPEC and S4-SPEC (`ClockStep`). The text and a way to build it are in
`docs/records/spec-drafts-2026-12-30-signals.md`, drafts 1 to 3. A kernel slice with a Fable review; read `docs/reference/CONCURRENCY.md` first.

1. **Kernel:** `clock_create`, `clock_set`, `timer_set` on a clock with `CANCEL_ON_SET`, the cancelled answer of `timer_take` and `timer_set`; SYSCALLS and
   INVARIANTS (CK2, CK4, CK6, TM1, TM2) with it. No new lock class. A lock census of a four-hart suite run before the pull request.
2. **Services:** `sessiond` makes the clock object in place of the step event; `clockd` alone gets SET, and writes its page before `clock_set`.
3. **C library:** absolute `CLOCK_REALTIME` timerfds and POSIX timers are armed on the clock. Deleted: the turning and hand-over of timers in `libc/src/ptimer.rs`,
   the bundle's `TimerWall` record, `clockmodel`'s `reconvert`. Sleeps stay as they are.

**Acceptance.** Written first, and seen to fail: a timerfd set for a time of day, shared by `fork`, by starting a program and over a socket, whose arming process has
ended, fires on time after a step forwards and a step backwards; with `TFD_TIMER_CANCEL_ON_SET` the holder that reads next gets `ECANCELED` once; a timer another
holder set again is not moved by the old setting. A reference model of the timer with a clock, and `clock_set` under the schedule explorers against set, take, cancel,
close, expiry and a hart going offline. `ctest timers` passes at one, two and four harts.
