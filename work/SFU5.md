---
id: SFU5
kind: slice
title: "scans-followup 5: measurement and suite fragility: the syscall number carried per thread in the latency trace, a generic settle in instr_per_op, map_fixed_replace_is_atomic's margin, the model jobs' times"
area: testing
horizon: long
complexity: M
change_risk: L
epic: scans-followup
blocked_by: [SFU4]
refs: [SFU0, KSC1, KSC6, T70, T267, kernel/src/latency.rs, init/src/bin/suite.rs, docs/reference/TESTING.md]
---

**1. The big-lock share of a blocking syscall is only a lower bound (KSC1).** The latency trace (`kernel/src/latency.rs`, feature
`latency-trace`) attributes lock waits and holds to the syscall the hart is in, but the call number is not carried with the thread across a
context switch, so the time a blocking call spends after it is switched back in is charged to nothing (or to the wrong call). T70's trigger
("30% of syscall time in `OBJ`") is read against these figures. Carry the call number (and its start time) in the thread's record, restore it
on switch-in, and make the per-syscall totals exact. Update KSC1's note wherever it says "lower bound" (the doc comment, TEST-TOOLS or the
records note, in place for reference docs; a new dated note for records).

**2. The suite's lazy-start artifact.** A thread a row starts gets its first turn at the end of the suite thread's 10 ms slice, so its startup
lands inside a later row's counted window (#837 fixed `shared_pi` with a nap: the suite comment about line 14232 and the nap about 14267, and
the `idle_processes/shared_pi` 44.5x failure of the kernel-scans smoke #4). Fix it once in `instr_per_op` (`init/src/bin/suite.rs` about
line 38977): before the counted window, settle (yield or nap until the threads the row started have run, or until a fresh slice), and remove
the per-row nap.

**3. `map_fixed_replace_is_atomic` has a thin margin.** It waits 60 s (`wait_ended(p, 60_000)`, suite about line 34986) and took 49 s alone
locally; it timed out in 2 of 3 full 4-hart local runs. Measure it at 4 harts (guest time, in CI's smoke shard and locally); make it cheaper
(fewer rounds for the same claim, an argument in the test's comment) or, if the rounds are the claim, raise the bound with the measurement
written beside it. Do not tag it soak-only without saying why the claim survives elsewhere.

**4. The model jobs' times.** `models (futex)` was 4m14s-4m43s and `models (shuttle)` 4m03s-4m30s warm in the last runs (6m15s cold reported
during kernel-scans) against a 10-minute budget. Read the last few runs' times (`gh pr checks`), record them in the PR, and split `models
(shuttle)` the way `models (futex)` was split only if a cold run is over 8 minutes (TESTING "Budgets", in order). The `kernel (ktest 4 GiB,
latency)` `rest` half was measured at 175 s guest over 385 tests in run 47547831491 (timeout 300 s): no action, note the figure.

**Acceptance, written first.**
- Host: a unit test of the trace's accounting (a call switched out and back in has its whole time charged to it), failing today.
- Suite: with the #837 nap removed and no settle, the `shared_pi` row fails at 4 harts (one local boot); with the generic settle, it passes.
- `map_fixed_replace_is_atomic`: the measurement before and after in the PR.

**Review.** Opus. **PR.** One PR into `epic/scans-followup`.
