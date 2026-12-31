---
id: HR1
kind: slice
title: "No wake vector (A3): a held section's size does not depend on the number of threads or ports; the pager-end close holds no section; why held sections gather"
area: kernel
horizon: near
complexity: H
change_risk: H
epic: held-section
refs: [OD499, OD474, WN1, C3b, KT9]
---

**Why.** A call on the full path holds a section of its hart's with room to note a wake of every thread of the machine (about 145 KiB
with 9,000 threads), and no job pays for it. The owner decided to remove the list rather than cap it (OD499). The analysis is D42,
sections 1, 3 and 4, at commit 4ee8e7e72 (`git show 4ee8e7e72:work/D42.md`).

**Acceptance check, written and watched failing first.**
1. Host: the heap a section holds after it is fitted for a call is the same with 10 admitted threads and 8 live ports as with 10,000
   and 1,000 (a counting allocator). Today it grows with both.
2. For the pager-end close: with the heap full, a call that destroys a pager sleeps holding no section of its hart's, and
   `thread::sleep_keeping_section` is gone, so the debug assertion at every block point covers it.

**Work.**
- Remove `Notify::threads`: every wake a section collects goes on the answer's chain through the waiter's record (`View::collect`).
  With it go the fit of the vector, `IRQ_WAKES`, `Room`, `take_room`, `put_room`, `PerHart::hot_room` and the loop over the vector
  at each delivery site. Every delivery site drains the chain before any preemption window; a debug kernel asserts it there.
- Remove the vector of port names (`Notify::ports`, one place for every live port). The kernel never reads it.
- Host tests that read `threads()` or `take_notify` (about 60 reads in 20 files) drain the chain through one shared helper.
- **The pager-end close** (`close_kernel_end`): when its context cannot be had, the close is queued for a kernel thread that is not
  the collector, and the call does not wait. It is in this item because HR2 charges one section a thread, and this is the path where
  a thread holds one while it makes or waits for another.
- INVARIANTS C3b (chain, the close), and the text of SYSCALLS if behaviour a program sees changes.

**Stated openly, not fixed here:** a delivery to very many threads has no preemption point. That is so today, and this item does not
change it: records left on a chain are off their object's list and stay claimed, so a preemption point between batches would weaken
the rule that a chain crosses no window. The PR says how long one delivery to the most waiters it can make takes.

**Speed, before the merge.** `make os-count` and `os-count-2` and the wake benchmarks, before and after, on the same host in the same
quiet window. **Come back to the owner** if any hot-call or wake row is more than 3 % worse, or if a single wake costs more than 50
instructions more. The fallback then is a cap with a small fixed room (A1).

**Why held sections gather (part of this item, not closed without an answer).** An unprivileged job that preempts its own writers
held at most 74, 6 and 12 sections in three boots (D42 section 1): one climbed steadily, two hardly. Removing the vector makes a
section smaller and does not limit how many are held. Find where a held writer was stopped and why it does not run again, say why the
count climbs and why the boots differ, and say whether anything but the number of threads bounds it.

**Review:** Fable (kernel, locking and wake paths). A lock census run before the PR (`TESTING.md`).
