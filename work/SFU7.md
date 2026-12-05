---
id: SFU7
kind: slice
title: "scans-followup 7: collector hardening (OD301 leftovers): memory pressure lifts the collector and asks for a pass; the five creating calls that answer at once ask for a pass on refusal (no new waits)"
area: kernel
horizon: long
complexity: H
change_risk: H
epic: scans-followup
blocked_by: [SFU6]
refs: [SFU0, KSC6, OD297, OD301, OD236, KERNEL-V1-SPEC, kernel/src/user/collector.rs, kcore/src/object.rs, kcore/src/pressure.rs, docs/records/notes/2026-12-05-object-collection-design.md, docs/reference/SYSCALLS.md, docs/reference/INVARIANTS.md]
---

**Why.** KSC6's collector (OD301) runs at priority 8 and is lifted to 31 (`collector::BOOST_PRIO`, `lift_in_section`) only when the
**object count** passes 1.5x the last pass's threshold (`Registry::overdue`, `kcore/src/object.rs` about line 1271). Since KSC6 no process exit
runs a pass, so cyclic garbage that holds heavy objects (VMOs with frames, queued in a channel cycle) can linger on a CPU-saturated machine
while the object count stays low. And `vmo_create`, `process_create`, `thread_spawn`, `job_create` and a channel write against the queue meter
answer NO_MEMORY/QUOTA at once without asking for a pass (OD301 (1)). The owner considers the risk real; no "prove it is needed" test first.

**The owner's decisions (2026-12-05).**
1. **Memory pressure is a trigger.** The collector's lift to 31 and its request for a pass fire on the memory-pressure level (the levels memd
   reads, Low and Critical: `kcore::pressure::PressureCell`, OD236), as well as on the object count. Reuse the existing pressure machinery;
   **add no new frame-count threshold**. Decide (and record in the OD entry) which levels lift and which only ask, and how the lift ends (as
   today: lowered in the section that sees the trigger gone).
2. **No new waits.** The five calls above still answer NO_MEMORY/QUOTA at once. On such a refusal, **in the section that refused the call**, they
   set the registry's wanted flag (`Registry::wanted`, as `collect_due` does) and lift the collector (the same trigger as 1), and wake it outside
   the section, so the caller's retry meets freed memory. No wait, no new lock hold, no pass or slice run on the refusal path.
3. **The contract** goes in SYSCALLS.md (in place, a reference doc): NO_MEMORY or QUOTA from those calls can be transient; a retry after a
   collection may succeed. INVARIANTS SW1 and the "Object lifetime" section follow if their text names the triggers.

**The spec.** KERNEL-V1-SPEC's 2026-12-05 replacement of 4.6, item 4, says a creating call short of room answers QUOTA/NO_MEMORY only when a
finished pass found nothing to free. The owner is amending 4.6 so that decision 2 (no new waits) is consistent with it; **the manager makes that
amendment, not the engineer. This ticket must not edit any spec file.** Build to the amended text.

**Acceptance, written first.**
- Host: a case in the sweep/trigger model (`ksys/tests/collector_model.rs`): a pressure level of Low/Critical with the object count under the
  mark lifts and asks; a refusal of each of the five kinds sets `wanted` and lifts; the existing never-restart and one-slice bounds still hold.
  Mutation: a refusal that does not ask fails it.
- Suite: a creation refused for memory (a `vmo_create` against a job limit, say) while a channel cycle holding VMOs with frames is garbage
  succeeds on retry after the collector ran, with no other call making a pass (`debug_stat` 320-328). Cheap at 4 harts: keep it out of the
  4 GiB shard, or measure it there (that shard's `rest` half was 175 s of 300).
- A check that the refusal path gained no wait and no lock hold: the refusal is answered in the same section as before (a host test over
  `ksys`'s dispatch, or the lock-take counters of KSC1 around a refused call: the same `OBJ` takes as before, no sleep).
- An OD entry (amending OD301's (1)) records both decisions and the levels chosen.

**Ships with T342 in ONE PR** (owner, 2026-12-05): one engineer, one Fable review, T342's change first and this ticket's after it in the same
PR. Both items are started together once SFU6 has merged.

**Review.** **Fable**, one review for the PR with T342 (collector, scheduling priority, the creating calls, the retained DTB VMO).
