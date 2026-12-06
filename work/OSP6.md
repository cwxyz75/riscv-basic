---
id: OSP6
kind: slice
title: "obj-split 6: the collector looks only at the in-flight graph (OD297, layer 3); every kernel holder counted; the whole-graph sweep kept as the oracle"
area: kernel
horizon: long
complexity: H
change_risk: H
epic: obj-split
blocked_by: [OSP5]
refs: [OSP0, OD297, OD312, OD316, OD276, OD44, MM10, SW1, KW1, OD158, KSC6, KERNEL-V1-SPEC, SCHED-SMP-SPEC, docs/records/notes/2026-12-05-object-collection-design.md]
---

**Read first:** `docs/records/notes/2026-12-05-object-collection-design.md`, all of it, and section 6 twice: this ticket is where other
kernels' collectors went wrong. Then KERNEL-V1-SPEC's amendment of 2026-12-05 to section 4.6 (points 1, 3 and 5 are this ticket), OD297, KSC6's
OD entry (the background thread this ticket's passes run on), and `obj-split`'s lock model (OD276, SCHED-SMP-SPEC's amendment of 2026-12-04 (b)).

**What.** Layer 3 of OD297: a pass looks only at the **in-flight graph**, so its cost follows what is in flight, not what is alive.
1. **The holder inventory, first, from the code.** List every kernel structure that holds a reference to an object: handle-table entries,
   queued messages (and every place a message with handles can sit: a channel's queue, a `channel_call` reply slot, an exception channel's
   queue, a pager's channel), address-space mappings (VMOs), port bindings, job exception channels, timers, pager links, the kernel's own
   table, the kernel's hold on a loader-started process (OD158 (5)), interrupt objects, IOMMU domains, the swap resource, wait and observer
   records. The design note's list is a start, not complete. Each holder is either a **counted reference** or is **shown unable to be part of a
   cycle** (it cannot itself be held by a message, directly or through what it holds). Write the result as an INVARIANTS row with its check.
2. **In-flight accounting.** Each object counts the references held by queued messages, changed in the same step as the handle moves
   (`channel_write`, `channel_call` request and reply, `channel_read`, a read whose copy-out fails and leaves the message queued), never before a
   check that can still fail.
3. **Candidates and the pass.** A candidate is an object whose every counted reference is in flight. A pass considers only candidates and the
   messages that hold them: trial deletion over the candidates (subtract the references candidates hold on each other; a candidate with a
   reference left is reachable from outside; restore what it reaches; free the rest), or an equivalent you justify. Sliced, never restarting,
   with the barrier: a reference made or moved during a pass marks its object alive. It runs on KSC6's thread.
   **The trigger moves to the in-flight count** (KERNEL-V1-SPEC 4.6 as amended, point 4): KSC6's thread is woken when the objects held only by
   queued messages pass a threshold, and still when a creation is short of room, replacing KSC6's live-object threshold. Both conditions of the
   design note's section 5 must hold again on the new collector, and its acceptance tests them: passes run (garbage in flight stays bounded by
   the threshold; a creation is refused only after a finished pass freed nothing) and a pass finishes (never restarts; slices bounded by its
   graph at the start plus what is added).
4. **Locks.** Design the pass against `obj-split`'s per-object locks and epoch-protected lookups: one object's lock at a time, never two nested,
   the barrier carrying the rest; the collector's own state under its own lock (OSP2), taken by the collector thread and by a creating call
   only when it is short of room (OD312 rule (2), OD316), never on a hot path; its place in the lock order goes into SCHED-SMP-SPEC's order via INVARIANTS (no spec edit: record it, and ask
   if the order needs an amendment).
5. **Keep the whole-graph sweep** as a reference model for tests (and, if affordable, a debug-kernel audit).

**Pitfalls to avoid** (design note, section 6; the CVE numbers there are from memory: look them up):
- **6.1, a reference made without the collector seeing it** (Linux CVE-2021-0920, `MSG_PEEK`): any path that copies handles rather than moving
  them (`process_clone_handles`/`install_clone` today) or reads a message without removing it must mark its objects during a pass. Test each
  against a running pass.
- **6.2, a holder the collector does not count** (Linux CVE-2022-2602, io_uring): the inventory of point 1 is the guard; the oracle catches a
  forgotten holder.
- **6.3, a container the model forgets** (Linux's "embryo" socket fixes, around CVE-2024-26923): every place a message can sit is an edge in the
  graph.
- **6.4, counts that drift on error paths:** the error-path model below.
- **6.6, incremental bookkeeping:** not in scope (no graph maintained across passes); do not add it.
- **6.7, lock order:** point 4.

**Acceptance, written first.**
- The **oracle**: random sequences of create, send (with handles, including channel ends in other channels' queues), receive, failed receive,
  table copy, close and kill; after each, the in-flight collector frees exactly what the whole-graph sweep frees. Negative controls: a forgotten
  holder (a mapping not counted) and a copy path without its barrier each make the in-flight collector free a live object.
- **Error paths:** every error of `channel_write`, `channel_call` and `channel_read` leaves the in-flight counts equal to the oracle's.
- **Concurrency:** loom and shuttle tests of send, receive, table copy, close and kill against a running pass, with the negative controls above.
- **Cost:** a cost-growth row `collect_with_live_objects`: collecting a cycle of N in-flight objects costs the same with 1,000 and 100,000 live
  objects outside the in-flight graph. Fails today.
- **Liveness on the new collector:** under random churn, every garbage cycle is freed by some later pass once in-flight garbage passes the
  threshold or a creation is short of room; no pass restarts. Negative control: a trigger on live objects only (KSC6's) leaves in-flight
  garbage uncollected while live objects stay below their threshold.
- SW1 holds; KSC6's acceptance still passes.

**Review.** Fable (a collector: the class of bug in section 6). **PR.** One PR into `epic/obj-split`; if the inventory alone is large, it may be
its own first PR.
