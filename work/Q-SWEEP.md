---
id: Q-SWEEP
kind: decision
title: "How the kernel collects unreachable objects at scale: keep the global mark-and-sweep (and who runs it), or change the design, before kernel-scans starts"
area: kernel
horizon: long
epic: kernel-scans
refs: [OD44, MM10, T206, T265, T278, T177, OD275, KSC4, KERNEL-V1-SPEC, docs/prompts/sync-scale.md]
---

**Raised by the owner on 2026-12-04, at the end of the `as-scale` epic: resolve this before any `kernel-scans` work begins.** KSC1 is
blocked by this item, so the whole epic waits for it.

**What is there today.** Unreachable objects (reference cycles made by sending handles through channels, such as an endpoint queued in its
own channel) are freed by a tracing mark-and-sweep over the object registry (OD44; KERNEL-V1-SPEC 4.6; MM10). Its roots are every live
process's handle table plus the kernel's own (`ksys/src/state.rs`, `sweep_start`, `sweep_slice`, `roots`), so a full sweep costs time in
proportion to all live processes and all live objects. It is sliced (T206): each slice is its own critical section, with interrupts taken
between slices, so no single lock hold is O(processes). It runs in two places:

1. **Process teardown** (`kernel/src/user/lifecycle.rs`, about lines 370-410): after a dying process's handles are drained, its teardown
   makes sure a sweep begun since then finishes, helping one already running rather than starting its own (T265, T278). So the time a
   process takes to finish dying grows with the whole system, and the work is done by the exiting process's teardown, not by a background
   thread.
2. **Creating calls near the object cap** (`sweep_before_create`, `kernel/src/user/trap.rs`, about lines 1898-1935): near the cap, every
   creating call finishes a full sweep before it answers. This one is on a syscall path. KSC4 item 4 ("sweep hysteresis") plans to make it
   amortised O(1) per create, with a creating call advancing the sweep by one bounded slice.

`as-scale` lifted the process backstop to RAM / 1 MiB, at most 2^20 (T335, ASC5), so a sweep's size can now grow by four orders of
magnitude. T335's survey marked the root list "fine as is (O(P) memory, sliced work)", and the program's specs never asked whether a global
collector fits the program's goal (OD275: every operation costs what its own objects cost, whatever the size of the rest of the system).

**The question for the owner.** Is a global tracing collector the design we keep, and if so who runs it and when? Options, not exclusive:

- **(a) Keep the collector; take it off the paths that callers pay for.** A background kernel thread (or per-hart idle work) runs the
  sliced sweep; teardown only queues "sweep wanted", and creating calls near the cap wait for or help with a bounded slice (KSC4 item 4,
  widened to teardown). No spec change to the collector itself; possibly a SCHED-SMP-SPEC note for the thread.
- **(b) Make the collector incremental or local.** Trace only from the objects a change could have made unreachable (trial deletion, as in
  cycle-collecting reference counting), so the cost follows the objects touched, not the system. Needs a KERNEL-V1-SPEC 4.6 amendment and a
  new model and proof of SW1.
- **(c) Prevent cycles and drop the collector.** Plain reference counting, with the handle transfers that could close a cycle refused
  (as Zircon does in effect). Needs a KERNEL-V1-SPEC amendment and an ABI change (what `channel_write` refuses), before FZ1.
- **(d) Keep everything as it is** and record why (exit is not a hot path; the work is shared and sliced), leaving only KSC4 item 4.

**What it blocks.** KSC1 (and so the whole `kernel-scans` epic). Whatever the answer, KSC4 item 4 is rewritten to fit it, and the answer is
recorded as an OD entry (and a spec amendment if (b) or (c)).
