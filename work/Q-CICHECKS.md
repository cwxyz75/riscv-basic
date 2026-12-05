---
id: Q-CICHECKS
kind: decision
title: Which CI checks should the "epic gate" and "main gate" rulesets require?
area: testing
horizon: long
refs: [SFU0, SFU1, OD144, docs/reference/TESTING.md]
---

The rulesets are the owner's settings (`gh api repos/cwxyz75/riscv-basic/rulesets/27745614` for `epic/**`, `27730451` for `main`). As read
on 2026-12-05:

- **epic gate** requires `host`, `models`, `models (futex)`, `models (shuttle)`, `build`, `build (release)`. Not `host (rest)` (every
  crate's host tests but kcore's), not `changes`.
- **main gate** requires those plus `harness (fail-demo)`, `kernel (smoke a)`, `kernel (smoke b)`, `kernel (ktest)`, `kernel (ktest 4
  harts)`, `kernel (ktest release)`, `kernel (counts)`, `kernel (release smoke)`, `kernel (home computer)`, `kernel (shell test)`. Not `host
  (rest)`, `kernel (ktest 4 GiB, latency)`, `kernel (ktest 4 GiB, threads)`, `kernel (ktest release content)`, `kernel (abi)`, `changes`.

A required check that a job's `if:` skipped counts as passed (#841 merged with its required `build` and boot jobs skipping), so requiring a
job costs nothing on a pull request it does not apply to. A job that is not required can be red and the PR still merges (auto-merge does not
wait for it).

**Questions.**
1. Require `host (rest)` in both rulesets? (Recommended: yes; it is the host tests of 40 crates.)
2. Require the four unrequired `kernel (...)` jobs in the main gate? (Recommended: yes; they are part of tier 1 per TESTING.md.)
3. After SFU1: require `changes` and the new `docs` job in both? (Recommended: yes. SFU1 makes the gated jobs run when `changes` fails, so the
   rulesets are a second line, not the only one; `docs` is the one check a doc-only PR runs.)
4. Or replace the list by one aggregate job (`ci ok`, `if: always()`, failing unless every needed job succeeded or was skipped by its own
   rule), so the rulesets name one check and a new job cannot be forgotten? That is a ci.yml change SFU1 could carry if the owner prefers it.
