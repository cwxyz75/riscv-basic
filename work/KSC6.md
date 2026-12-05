---
id: KSC6
kind: slice
title: "kernel-scans 6: the collector off callers' paths: a background collector thread; no system call or process exit runs a pass (OD297, layer 4)"
area: kernel
horizon: long
complexity: H
change_risk: H
epic: kernel-scans
blocked_by: [KSC4]
refs: [KSC0, OD297, OD44, OD39, MM10, SW1, KW1, T206, T265, T278, T257, OD284, KERNEL-V1-SPEC, docs/records/notes/2026-12-05-object-collection-design.md]
---

**Read first:** `docs/records/notes/2026-12-05-object-collection-design.md` (the design, why it is correct, and the bugs other kernels hit),
KERNEL-V1-SPEC's amendment of 2026-12-05 to section 4.6 (the spec; points 4 and 5 are this ticket), OD297, INVARIANTS SW1.

**What.** Layer 4 of OD297, on today's whole-graph sweep (its roots stay every handle table and the kernel's; OSP6 narrows them later):
- **A collector thread.** A kernel thread runs the sliced sweep (`sweep_start`, `sweep_slice`, `Registry::sweep_step`), one slice per critical
  section with a preemption point between (KW1). Give it a priority a busy system cannot starve: either a fixed priority above normal work, or
  the priority lent by a creating call that waits on room (the donation graph, as the fence lends to a walker, OD284). Record the choice.
- **Triggers.** The thread is woken when garbage may have piled up (the threshold today's `sweep_before_create` uses, `max(live*2, SWEEP_MIN)`
  capped near the cap, `kcore/src/object.rs`; or a ratio to the last pass's survivors: choose, measure, record) and when a creation is short of
  room. A trigger only wakes the thread; it does no sweep work itself.
- **Process teardown** (`kernel/src/user/lifecycle.rs`, `collect_step`) no longer helps or runs a pass: after the drain it requests one (if none
  began since the drain) and returns. T265/T278's sharing of passes between teardowns stays, now as "a pass that began after my drain covers
  me".
- **Creating calls** (`sweep_before_create`, `kernel/src/user/trap.rs`) no longer finish a pass near the cap. A creating call short of room
  wakes the thread, advances a running pass by **at most one** bounded slice, and is made again by the kernel after a preemption point (the
  fence's kernel restart, OD284, `fence_restart`, is the pattern), so it answers QUOTA or NO_MEMORY only when a pass that began after its
  shortage finished and freed nothing. A creating call with room does no sweep work at all.
- **A pass never restarts** because the graph changed (condition 2 of the design note): what changes during it is marked alive by the existing
  barrier; garbage made during it is left for the next pass. Check this holds for the roots cursor of #802/#804 too.
- INVARIANTS SW1 and the work classes in SYSCALLS.md change in place; record the choices in an OD entry.

**Pitfalls to avoid** (design note, section 6):
- **6.5, the collector on a caller's path:** the whole point; the cost-growth rows below fail if any call still runs a pass.
- **Starvation of the collector:** a thread at normal priority under a CPU-bound load never runs, and creations then fail for want of room
  that a pass would free. The priority choice above is acceptance, not polish.
- **Restart-on-change:** a pass that starts over when the graph changes can be starved by churn (the shape ASF1 fixed in OD292). Never
  restart; mark and continue.
- **A trigger lost in a race:** a creation short of room must not miss a wake-up (check-then-sleep without a registered wait). Use the wait
  machinery's registration, not a flag read.
- **Teardown racing the thread:** a teardown's "a pass began after my drain" must read the pass epoch in the same section as the drain's
  last step (T265's rule), or a pass that began before the drain could be taken as covering it.

**Acceptance, written first.**
- Host: a model of the trigger and the thread (`kcore/tests/sweep_slices.rs` or a new file): under random churn, a pass finishes in slices
  bounded by its start size plus additions and never restarts; a creation short of room gets its answer after at most one slice of its own
  work plus a finished pass; no reachable object is freed (SW1's controls stay). Negative controls: a pass that restarts on change (starves
  under churn); a creation that finishes the pass itself (its own work exceeds one slice).
- Suite: a cycle of channels (A in B's queue, B in A's, handles closed) is freed by the collector with no system call of the test paying for
  a pass, observed through the object counts.
- Cost-growth rows (T192 harness): `exit_with_live_objects` (process exit costs the same with 1,000 and 100,000 live objects elsewhere) and
  `create_near_the_cap` (instructions per create stay flat over 1,000 creates near the cap). Each fails today.

**Review.** Fable (a new kernel thread, a wake protocol and a lock-order place). **PR.** One PR into `epic/kernel-scans`.
