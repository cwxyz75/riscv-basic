---
id: SGN5
kind: slice
title: "alarm, setitimer, timer_create and the CPU-time timers use kernel timers and real signals, and the C library has the wall clock"
area: libc
horizon: long
complexity: M
change_risk: M
epic: signals
blocked_by: [SGN4]
refs: [SGN0, OD265, OD268, OD403, T359, SIG2]
---

## Today

`alarm` and `setitimer(ITIMER_REAL)` are deadlines that waits honour (`ALARM_AT`, `sig.rs`; `poll.rs:709`, `:782`), so they stop no loop; other timers are EINVAL. The kernel has periodic timers with exact expiry counts, on the monotonic and the CPU clocks, charged as memory: the old system-wide count is gone.
`CLOCK_REALTIME` is time since boot (T359): `clockd` answers `NOW` only, and tells nobody when the clock steps.

## The change

1. Each `alarm`, `setitimer` and `timer_create` timer is one kernel timer bound to the signal thread's port by key. An expiry marks the signal; `timer_getoverrun` is the expiry count less one; `SIGEV_THREAD` runs the function on a thread made for it; `SIGEV_THREAD_ID` and `SIGEV_NONE` too. `ITIMER_PROF`, `ITIMER_VIRTUAL`, `CLOCK_*_CPUTIME_ID` and SIGXCPU use the CPU clocks.
2. Delete `ALARM_AT` and its checks.
3. **The wall clock.** `clockd` keeps a page: `{ generation, offset, frequency correction }`, written under a sequence count, and an event raised at each step of the clock. A program gets a read-only view of both with its startup, as a role from the launcher, like the other system services.
   `clock_gettime(CLOCK_REALTIME)` reads the page and makes no call. `clock_settime` goes to `clockd` for a session that may.
4. `CLOCK_REALTIME` timers, timed waits and `timerfd` turn an absolute time into a monotonic one, and **bind the step event** to turn it again. `TFD_TIMER_CANCEL_ON_SET` is that event.
5. `fork` copies no timer (POSIX); `exec` keeps `alarm`'s time left, sent in the bundle (DSC2).

## Acceptance

- **Host:** the clock page under loom: a reader never mixes two generations. The conversion of absolute times over a step, as a pure function.
- **Suite:** `alarm_stops_a_loop`, `a_step_of_the_clock_wakes_an_absolute_sleeper_on_time`, `the_wall_clock_costs_no_system_call`, `date_prints_the_hosts_day`.
- **Open POSIX:** the timer and clock groups; `fork/13-1` and `18-1` leave `pts.skipped`. T359 closes. Default review.
