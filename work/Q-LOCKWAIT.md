---
id: Q-LOCKWAIT
kind: decision
title: The longest lock wait per class is specified as measured, and nothing measures it
area: kernel
horizon: long
refs: [SCHED-SMP-SPEC]
---
SCHED-SMP-SPEC 3.12 (B2) names "the longest lock wait per class" as something the `latency-trace` build measures. The trace only ever
recorded a wait for the big kernel lock; that lock is gone (ODL1, ODL2) and its hold and wait columns with it, so nothing measures the
longest wait of any class now, and no ticket owns building it. (`klock::stats` still counts takes, contended takes and the total time
they waited per class in every build, `debug_stat` 310 to 315; that is a sum, not a longest wait.)

The options:

- (a) Build per-class longest-wait recording in `klock` under `latency-trace`, in the kernel-scaling program now running.
- (b) The same, in a later program.
- (c) Amend SCHED-SMP-SPEC 3.12 to drop the measure (only the owner can allow a spec change).
