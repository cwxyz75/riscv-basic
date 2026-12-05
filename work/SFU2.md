---
id: SFU2
kind: slice
title: "scans-followup 2: feature-gate guards: BOOT_THREADS tied to the boot kernel threads, negative controls that fail when they do not build, clippy with latency-trace"
area: testing
horizon: long
complexity: M
change_risk: L
epic: scans-followup
blocked_by: [SFU1]
refs: [SFU0, OD294, OD303, KSC1, KSC2, kcore/src/kwindow.rs, Makefile]
---

Three checks the kernel-scans epic showed missing, each failing only in a late or no gate today. All are tier 0 (build or host time, no QEMU).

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

**Acceptance, written first.**
- Mutation: add a fifth boot kernel thread without raising `BOOT_THREADS`: the build or a host test fails (show it in the PR).
- Mutation: break a `fault-*` feature so it does not compile: `make os-models-shuttle` (or the target that runs it) fails with the compiler's
  message visible.
- The clippy step with `latency-trace` fails before the fix and passes after.

**Review.** Opus. **PR.** One PR into `epic/scans-followup`.
