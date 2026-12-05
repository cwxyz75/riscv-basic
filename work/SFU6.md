---
id: SFU6
kind: slice
title: "scans-followup 6: root-cause hunts: memd_ends_only_a_marked_hog (CRITICAL expected, got Low) and the irq::window panic in the collector (smoke b, #836)"
area: testing
horizon: long
complexity: H
change_risk: M
epic: scans-followup
blocked_by: [SFU5]
refs: [SFU0, KSC6, OD301, OD140, OD160, kernel/src/user/collector.rs, docs/reference/TESTING.md]
---

Two failures of the kernel-scans smokes whose fixes merged without a named cause. TESTING rule 11 (OD140, OD160): a failure is a defect until
its cause is known; a count of green runs proves nothing. This ticket names the causes, or files rule-11 items after five failed
reproductions each.

**1. `memd_ends_only_a_marked_hog`** (suite about line 8265): "CRITICAL expected, got Low", in the smoke of kernel-scans (run 47534725951)
and, per the epic's report, **also on `main` before the epic**. #835 made the test deterministic and added a trace to its failure message, but
the root cause is unproven. Hunt it: read #835's change and the trace it prints; reproduce on `main`'s code before #835 (same shard, 4
harts, `os-repeat` loops are ordinary debugging) with the trace; name why the pressure level read Low (a level not yet settled, a race in
`kcore::pressure`'s settle, the hog's charge landing after the read, ...). If the cause is a kernel race, fix it with a regression test (host
model where it can be) and check #835's change still makes sense; if it is a test race, show it and keep the deterministic form.

**2. `irq::window with a lock held` at `collector.rs:137`** (smoke b, 4 harts, right after `net_tcp_churn`, run 47539347817). #836 changed
`irq::window` to read the held-lock record with interrupts off (a migration between the read and the check), but it was never reproduced.
Either reproduce it (smoke b at 4 harts, the collector under churn; or a targeted kernel self-test that migrates a thread in that window) and
show #836's change removes it, or, after five failed reproductions, give the claim a **structural** check instead: e.g. a debug assertion or
a host model of `irq::window`'s read that fails on the pre-#836 ordering (a loom/shuttle model of the per-hart record against migration), so
the fix is backed by a test that fails without it.

**Acceptance, written first.** For each: the reproduction (log) or the five recorded attempts, then a test that fails on the broken code
(mutation: revert the fix) and passes after. If either stays unexplained after five attempts, a rule-11 item (area `testing`) with where,
when, the log, what was tried and how to trace it, and this ticket says so.

**Review.** **Fable** if the fix changes kernel code; Opus if the findings are test-only. **PR.** One PR into `epic/scans-followup` (a second
only if the two causes are unrelated and the first is ready well before the second).
