---
id: Q-OBJ0
kind: decision
title: "OSP7 cannot delete OBJ0: SCHED-SMP-SPEC amendment 2026-12-06 (e) lists what moves out of it, and the code keeps more under it than that list"
area: sched
horizon: long
refs: [OSP7, OD316, OD325, K1, G1, SCHED-SMP-SPEC, KERNEL-V1-SPEC]
---

**Finding.** OSP7 asks for the global `OBJ0` instance, `user::state()`, `with_state` and `any_state` to be deleted. SCHED-SMP-SPEC's amendment of
2026-12-06 (e) says "There is no `OBJ0` class" and lists what moves: object slots, koids, the process table, pagers, interrupt objects, job
exception channels and the collector's state. Building OSP7 found that `UserState` (`ksys/src/state.rs`) keeps a good deal under `OBJ0` that the
list does not name and that no OSP ticket moves:

- the user thread records (`threads`: suspend counts, pending register writes, interrupt flags, `parked`, the exception state; planned for the TTB
  epic), the starts, the deferred teardowns and their threads, the room waits, the swap areas, the walkers of a SNAPSHOT's fence;
- the registry's owner lists (`Kobjs`: the graveyard and its twin, the credits owed, the handle-gone log, the destroyed-peer logs (`closed`), the
  tracked lists of jobs and pressure objects, the observers' notify answer), and the full path's calls that change them;
- the kernel's own handle table, the CPU-clock timer list (`TimerSet::cpu`), the pagers' wait table (`pagers`: waits by pager id, the woken list),
  the process records' bodies (PT1: "under `OBJ0` until it is split").

Every full-path call (`irq::without(dispatch)`) still takes `OBJ0` once, and the rare ways of the trap paths take it (a mark or a pending register
write at the return, a thread's first FP save with no claim, a kernel-owned source's handler, an MSI vector's notice, a CPU-clock timer's expiry,
the page fault's slow path). Deleting the lock means giving each of the above a lock of its own (or an epoch), which is several epics of work
(TTB for the thread records; the registry's lists; the CPU-timer list; the pagers' table), not one ticket.

**What OSP7 built instead** (OD325): the steady-state paths the amendment names (the entry, the return, the switch from a trap's tail, device
interrupts, a timer's expiry, a new thread's first run, a call's `notify` and `cleanup_dead` when there is nothing to clean, `timer_set`) take no
`OBJ0`, which the suite's `object_calls_take_no_global_lock` checks with KSC1's counters. `OBJ0`, `user::state()`, `with_state` and `any_state`
stay, as the lock of the state listed above.

**Second, smaller point.** OSP7 added the lock class `AIA` (number 4, between `HT` and `OBJ`): the interrupt controller's route table, which `OBJ0`
used to cover. It is the amendment's exception 3 (a lock per hardware unit), but SCHED-SMP-SPEC 3.3's order does not list it (as Q-SLOTLIST for
`SLOTLIST`).

**Questions for the owner.**
1. Should the deletion of `OBJ0` be planned as its own epic (or epics) that gives each item above a lock of its own, with the amendment's "There
   is no `OBJ0` class" read as the end state, or should the amendment's list be amended to name what stays under a renamed per-domain lock?
2. Approve a dated amendment to SCHED-SMP-SPEC 3.3 adding `AIA` (between `HT` and `OBJ`), or say how else it should be recorded.

Found while building OSP7 (engineer, 2026-12-07).
