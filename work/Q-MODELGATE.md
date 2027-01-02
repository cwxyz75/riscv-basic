---
id: Q-MODELGATE
kind: decision
title: The feature gate compiles no loom or shuttle test, so a removed method breaks a model unseen until smoke
area: testing
horizon: long
risk: L
complexity: L
change_risk: L
refs: [OD405]
---

**What.** `compile-tests` builds the host tests with no `--cfg loom`, no `--cfg shuttle` and no `fault-*` feature. A model file is
`#![cfg(any(loom, shuttle))]` (or part of one is), so the gate compiles it to nothing: HR1 (#1695) removed `ObsCounters::room`
and `observer_concurrency`'s `admit_model` kept calling it, found only by a hand-started smoke. The model jobs are the only
builds of that code, and their recipes set `RUSTFLAGS`, which replaces CI's `-Dwarnings` (`ci_deny_warnings.sh`), so warnings
had piled up there too.

**The question.** Should the feature gate (tier 0) also `cargo check --tests` the model crates once under `--cfg loom` and once
under `--cfg shuttle`, with `-Dwarnings` (no test run; the fault features stay unchecked), at the cost of that much gate time? It must name the model tests, not `--tests`: `chain_hold_units`,
`growsdown` and `suspend_model` are host tests that do not build under either cfg.
Or should the model recipes only take `-Dwarnings`, so that the epic gate holds them to it? Or neither?

**Risk of leaving it.** A broken model is found at the epic's smoke, and costs a smoke round.
