---
id: Q-COLLSTARVE
kind: decision
title: A collector that is runnable but starved cannot lift itself (ORG3)
area: kernel
horizon: near
---

**Found building ORG3, reviewed 2026-12-10.** The ticket makes the collector thread the only writer of its own priority (P11: callers ask by an atomic add, the thread applies it at the start and the end of a unit). Before, `lift_in_section` set the priority from the caller, so a collector queued at `COLLECTOR_PRIO` behind busier threads was raised at once. Now a collector that is runnable but never scheduled (every hart busy above priority 8) never runs a unit, so it never applies the lift, and `sync_pressure` (the only thing that shows the level to the pressure objects, so memd) never runs either.

KERNEL-V1-SPEC 4.6 item 4: "The collector thread has a priority that a busy system cannot starve." No suite test covers it (the SFU7 test naps while it waits).

Options: (a) a tick-served starvation bound for the collector like the device worker's (ODV1: the tick finds it runnable-but-unrun past a deadline and raises it, the thread lowers itself after its unit); (b) let callers raise and the collector alone lower, re-reading `lift_wanted` after it lowers, under one run-queue hold; (c) keep as built and amend the spec. Option (a) keeps one writer per direction and is the one the engineer would build; it needs a suite test with every hart busy above priority 8.
