---
id: LOCKWAIT
kind: slice
title: Record the longest lock wait per class under latency-trace (SCHED-SMP-SPEC 3.12, B2)
area: kernel
horizon: long
epic: lock-wait
refs: [SCHED-SMP-SPEC, OD370]
---
**What.** Under `latency-trace`, `klock` records the longest time any hart waited for a lock of each class. `debug_stat` exposes it and the
suite prints it as `##BENCH` lines beside B1 and B3 (SCHED-SMP-SPEC 3.12, "How it is measured"). `klock::stats` already keeps the total
wait per class; this adds the longest.

**Acceptance.** A check written first that fails without the recording: one hart holds a lock for a known time while another takes it, and
the longest wait read for that class is at least that time, and other classes' figures are unaffected. The figures from the epic gate's
boots are recorded. The smoke asserts no bound on them (3.12 asserts only B1 and B3 there); a wait over B2's 200 us target is reported
to the owner.
