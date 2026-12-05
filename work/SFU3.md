---
id: SFU3
kind: slice
title: "scans-followup 3: attention and hart leftovers (KSC2, KSC5): cur_pid cleared at idle, the suite retry removed, the kick scan's cost decided, loom with the real orderings, begin_offline and the reached count"
area: sched
horizon: long
complexity: H
change_risk: H
epic: scans-followup
blocked_by: [SFU2]
refs: [SFU0, KSC2, KSC5, OD279, OD300, kcore/src/attention.rs, kernel/src/smp.rs, kernel/src/user/trap.rs, docs/reference/INVARIANTS.md]
---

Review findings of KSC2 and KSC5 that their engineers did not fix (each verified on `main` 2026-12-05).

**1. `cur_pid` is not cleared when a hart goes idle (KSC2).** `trap::publish_running` publishes the running process at each return to user
mode and clears it only for a thread with no address-space cell; a hart that then idles keeps the stale pid, and `smp::raise_attention`
(about line 550) kicks it when that process is killed or stopped: a spurious IPI. Clear (or mark idle) the published pid where the hart leaves
the process (the switch to idle, or any switch to a kernel thread), with the ordering the attention protocol (`kcore::attention::enter`/`raise`)
needs: a kick may be over-sent but never lost. Then **remove the 3-attempt retry** in the suite's
`killing_one_process_leaves_other_harts_quiet` (`init/src/bin/suite.rs` about line 399): an over-kick of an idle hart now fails it.

**2. The kick scan loads every hart's `cur_pid` (KSC2/KSC5).** It sends no needless IPI but is O(harts) loads per kill or stop, which at 4096
harts is 4096 cache lines. Decide, with a measurement (instructions per kill at 4 harts and a host model at 4096) and an OD entry: either a
per-process set of the harts running it (the `ran_on` pattern of `kcore::harts::AtomicHartSet`, set at publish, cleared at leave), with
kill scanning only its words, or "O(harts) loads are acceptable for kill/stop, which are rare" with the reason. Build the one chosen.

**3. The attention loom model uses `SeqCst` everywhere (KSC2).** `kcore/tests/attention_concurrency.rs` does not exercise the orderings
the kernel uses. Make the model use the production operations (one shared function or the same constants), and add a fault feature that
weakens one fence (a `Release` that should be `SeqCst`, say) and is caught under loom; add it to the negative controls (with SFU2's build step).

**4. KSC5 nits.** (a) `SchedSmp::begin_offline` (`kcore/src/sched_smp.rs` about line 421): two simultaneous callers can make a third see the
count at 1 and get a spurious `BadState`; it is unreachable because the kernel's CHANGING state excludes concurrent offlines. Either make it
exact (no spurious refusal under any interleaving; a shuttle test) or state the precondition in the function's contract and assert it, with
the reason in the PR. (b) The "reached" count of the shootdown (`kernel/src/smp.rs` about line 486) is recomputed by a second pass over the
harts; store it as the IPIs are issued.

**Acceptance, written first.**
- Suite: `killing_one_process_leaves_other_harts_quiet` without the retry fails on today's code at 2 or 4 harts (one local boot to see it,
  one to see it pass: engineer.md's two boots).
- Loom: the production-ordering model passes; the weakened-fence fault is caught.
- Item 2: the measurement and the OD entry; if the index is built, a host test that kill visits only the process's harts' words.
- Item 4: a shuttle test or the asserted precondition; a unit test of the stored count.

**Review.** **Fable** (attention protocol, IPIs, lock-free orderings). **PR.** One PR into `epic/scans-followup`.
