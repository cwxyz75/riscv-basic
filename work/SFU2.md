---
id: SFU2
kind: slice
title: "scans-followup 2: test and tooling: BOOT_THREADS tied to the boot kernel threads, negative controls that fail when they do not build, clippy with latency-trace, the syscall number carried per thread in the latency trace, a generic settle in instr_per_op, map_fixed_replace_is_atomic's margin, the model jobs' times"
area: testing
horizon: long
complexity: M
change_risk: L
epic: scans-followup
blocked_by: [SFU1]
refs: [SFU0, OD294, OD303, KSC1, KSC2, KSC6, T70, T267, kcore/src/kwindow.rs, kernel/src/latency.rs, init/src/bin/suite.rs, Makefile, docs/reference/TESTING.md]
---

One PR (the owner approved bundling, 2026-12-05; this ticket absorbed the former SFU5). Part A: three checks the kernel-scans epic showed missing, each failing only in a late or no gate today, all tier 0 (build or host time, no QEMU). Part B: measurement and suite fragility.

## Part A: feature-gate guards

**1. `kwindow::BOOT_THREADS` is hand-maintained (OD303).** KSC6 added the collector as a fourth boot kernel thread; the constant stayed 3 and
only the release kernel (which has no 128 self-test slots to hide the shortfall) panicked, in the release smoke (`new_kthread`,
`kernel/src/thread.rs` about line 1010). `kcore/src/kwindow.rs` asserts `BOOT_THREADS == 4`, which pins the number, not the count. Make the
boot kernel threads one list the build can count: e.g. a `BootKthread` enum (idle of the boot hart, the first user thread, the serial
bridge, the collector) whose variant count a `const` assertion ties to `BOOT_THREADS`, every boot-time `new_kthread`/`spawn_free` call
taking a variant, and a source check (`check_docs.py`, like the one that forbids `fdt::parse` in `kernel/src`) that no `spawn_free(` or
`new_kthread(` call outside `smp_tests.rs` and the self-test code is made without one. Also: a test kernel asserts at the first user thread that
the window's kernel slots in use equal `BOOT_THREADS` (so `kernel (ktest)` catches it too, not only the release smoke). Choose the exact
shape; the acceptance is what matters.

**2. Negative controls that do not build pass (KSC2 review).** Most `Makefile` negative controls are `if cargo test ... --features fault-X
... >/dev/null 2>&1; then echo 'not caught'; exit 1; fi` (lines about 153-171, 186, 188): a feature that no longer compiles makes the test
"fail", which reads as "caught". Some (`fault-collect-*`, `fault-hartset-low-word`) already build with `--no-run` first. Give every
negative control the build step (one Make function or a small script, so a new one cannot be written the old way) and stop sending a failing
build's output to `/dev/null`. `check_docs.py` refuses a negative-control line without the build step (plant one in `--self-test`).

**3. `cargo clippy --features latency-trace` fails on `main`** (KSC1 report: a stack-frame lint in `latency::report()`, `kernel/src/latency.rs`
about line 241). Reproduce it first; fix the lint (not an `allow` unless the frame is justified, with a reason); add that clippy run to the
feature gate's `build` job (or `lint-target`), so the feature's code is linted on every PR.

## Part B (formerly SFU5): measurement and suite fragility

**B1. The big-lock share of a blocking syscall is only a lower bound (KSC1).** The latency trace (`kernel/src/latency.rs`, feature
`latency-trace`) attributes lock waits and holds to the syscall the hart is in, but the call number is not carried with the thread across a
context switch, so the time a blocking call spends after it is switched back in is charged to nothing (or to the wrong call). T70's trigger
("30% of syscall time in `OBJ`") is read against these figures. Carry the call number (and its start time) in the thread's record, restore it
on switch-in, and make the per-syscall totals exact. Update KSC1's note wherever it says "lower bound" (the doc comment, TEST-TOOLS or the
records note, in place for reference docs; a new dated note for records).

**B2. The suite's lazy-start artifact.** A thread a row starts gets its first turn at the end of the suite thread's 10 ms slice, so its startup
lands inside a later row's counted window (#837 fixed `shared_pi` with a nap: the suite comment about line 14232 and the nap about 14267, and
the `idle_processes/shared_pi` 44.5x failure of the kernel-scans smoke #4). Fix it once in `instr_per_op` (`init/src/bin/suite.rs` about
line 38977): before the counted window, settle (yield or nap until the threads the row started have run, or until a fresh slice), and remove
the per-row nap.

**B3. `map_fixed_replace_is_atomic` has a thin margin.** It waits 60 s (`wait_ended(p, 60_000)`, suite about line 34986) and took 49 s alone
locally; it timed out in 2 of 3 full 4-hart local runs. Measure it at 4 harts (guest time, in CI's smoke shard and locally); make it cheaper
(fewer rounds for the same claim, an argument in the test's comment) or, if the rounds are the claim, raise the bound with the measurement
written beside it. Do not tag it soak-only without saying why the claim survives elsewhere.

**B4. The model jobs' times.** `models (futex)` was 4m14s-4m43s and `models (shuttle)` 4m03s-4m30s warm in the last runs (6m15s cold reported
during kernel-scans) against a 10-minute budget. Read the last few runs' times (`gh pr checks`), record them in the PR, and split `models
(shuttle)` the way `models (futex)` was split only if a cold run is over 8 minutes (TESTING "Budgets", in order). The `kernel (ktest 4 GiB,
latency)` `rest` half was measured at 175 s guest over 385 tests in run 47547831491 (timeout 300 s): no action, note the figure.

**Acceptance, written first (parts A and B).**
- Mutation: add a fifth boot kernel thread without raising `BOOT_THREADS`: the build or a host test fails (show it in the PR).
- Mutation: break a `fault-*` feature so it does not compile: `make os-models-shuttle` (or the target that runs it) fails with the compiler's
  message visible.
- The clippy step with `latency-trace` fails before the fix and passes after.

- Host: a unit test of the trace's accounting (a call switched out and back in has its whole time charged to it), failing today.
- Suite: with the #837 nap removed and no settle, the `shared_pi` row fails at 4 harts (one local boot); with the generic settle, it passes.
- `map_fixed_replace_is_atomic`: the measurement before and after in the PR.

**Review.** Opus (one review for the PR). **PR.** One PR into `epic/scans-followup`.
