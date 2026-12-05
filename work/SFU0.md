---
id: SFU0
kind: slice
title: "The scans-followup epic (umbrella): doc-only PRs skip CI's tests, feature-gate guards, kernel-scans review leftovers, two root-cause hunts, resource_dtb's shared copy, collector hardening"
area: kernel
horizon: long
complexity: M
change_risk: M
epic: scans-followup
refs: [KSC0, OD297, OD298, OD299, OD300, OD301, OD302, OD303, OD144, docs/reference/TESTING.md]
---

**Purpose.** A mini epic that ties off what `kernel-scans` (merged into `main` at 07f0c978; record in `docs/records/done.md`, OD298 to OD303)
left loose. First, at the owner's request, CI: a documentation-only pull request (into `main` or into an epic) runs none of the expensive
jobs, which are useless there. Then the guards the epic showed were missing (a `BOOT_THREADS` that only the release smoke checked, negative
controls that pass when they do not build), the review findings its engineers left (KSC1, KSC2, KSC3, KSC5), the test fragility its six
smokes exposed, two failures whose cause is unproven, T342 (decided by the owner), and the collector hardening that KSC6 left (SFU7,
decided by the owner on 2026-12-05: memory pressure is a trigger; the five refusing calls ask for a pass but do not wait). Branch: `epic/scans-followup`, cut from `main`.

**Not in this epic:** T341 (`Arc::new` is infallible) is filed separately and waits for the owner's choice of option.

## The children, in order: five PRs (the owner approved bundling, 2026-12-05)

| PR | Item(s) | What | Size (lines of diff) | Review | Blocked by |
|---|---|---|---|---|---|
| 1 | SFU1 | CI: a documentation-only change runs only `changes` and a new cheap `docs` job; the rule is guarded by `check_docs.py` and fails closed; then `docs` joins both rulesets once it exists on `main` | 200-400 | Opus | none |
| 2 | SFU2 | Test and tooling (absorbed the former SFU5): `BOOT_THREADS` tied to the boot kernel threads; negative controls fail when they do not build; clippy with `latency-trace`; the syscall number carried per thread in the latency trace (KSC1); a generic settle in `instr_per_op`; `map_fixed_replace_is_atomic`'s margin; the model jobs' times | 500-900 | Opus | SFU1 |
| 3 | SFU3 | Kernel-scans review leftovers (absorbed the former SFU4): attention and harts (KSC2, KSC5: `cur_pid` at idle and the suite retry removed, the kick scan's cost, loom with the real orderings, `begin_offline`, the reached count) and futexes (KSC3: PI cost-row controls, the requeue search bounded, `Bits` reused, the two UNTESTED SHOULD_WAIT rows) | 600-1200 | **Fable** | SFU2 |
| 4 | SFU6 | Root-cause hunts: `memd_ends_only_a_marked_hog` (CRITICAL expected, got Low) and the `irq::window with a lock held` panic of smoke b (#836) | 100-500 | Fable if the fix is kernel code, else Opus | SFU3 |
| 5 | T342 + SFU7 | **One PR, one engineer, one Fable review**, T342 first and SFU7 after it: `resource_dtb`'s one shared read-only retained copy with the cap tied to `MAX_HARTS` (owner's design); then the collector hardening (owner's decisions: the pressure level lifts the collector and asks for a pass; the five calls that refuse at once ask for a pass on refusal, no new waits; SYSCALLS: those refusals can be transient) | 700-1400 | **Fable** | SFU6 (both) |

Two ids stay for PR 5 for the bookkeeping (`work.py done` closes both from the one PR). The former SFU4 and SFU5 were never started; their text
is in SFU3 and SFU2, and their files were removed. The chain is for one engineer at a time; only SFU2 truly needs SFU1 (both edit `ci.yml`, the
`Makefile` and `check_docs.py`).

## How each is checked (TESTING rule 8; each written first)

| Item | Host / build time | Suite | QEMU only | On GitHub |
|---|---|---|---|---|
| SFU1 | `check_docs.py --self-test` plants a ci.yml whose tier-0 job runs on doc-only changes, a doc-only rule that admits a non-doc path, and a gated job that skips when `changes` fails; `ci_changes.py --self-test` | none | none | throwaway PRs into the epic: doc-only (tier-0 jobs skip, mergeable), SYSCALLS.md only (`host` runs), `.md` plus `.rs` and `ci.yml` only (everything runs) |
| SFU2 | a build/host check that fails when a boot kernel thread is added without raising `BOOT_THREADS` (mutation: add one); a planted negative control that does not compile fails `make os-models-*`; clippy with `latency-trace` fails before, passes after; a latency-trace unit test for the carried call number | the cost rows pass with the #837 nap removed and the generic settle in place | `map_fixed_replace_is_atomic` timed at 4 harts, before and after | the model jobs' times read from CI |
| SFU3 | the attention loom model with the production orderings, and a fault feature that weakens one fence and is caught; `futex_model`/`futex_requeue_concurrency` for the bounded search with its fault feature; the bitmaps allocated once | `killing_one_process_leaves_other_harts_quiet` with no retry; PI cost row with its two controls; the SHOULD_WAIT rows of `futex_lock_pi`/`futex_unlock_pi` | none | |
| SFU6 | whatever the cause names | a regression test reproducing it | a reproduction (trace) before the fix | |
| T342 | a `MAX_HARTS` tree fits under the cap | `resource_dtb` on a large tree; two callers share pages | none | |
| SFU7 | the collector model: pressure lifts and asks; each refusal kind sets `wanted` and lifts (mutation caught); no new wait or lock hold on the refusal path | a creation refused for memory with cyclic garbage holding it succeeds on retry after the collector ran | none | |

## Done

Every child is merged into `epic/scans-followup` with its review. SFU1's GitHub checks were run and their outcome is in SFU1's PR. The
epic's smoke is green at one, two and four harts (the kernel-only boots), and its pull request into `main` passes the epic gate. The manager
then closes the children and this item, and adds `docs` to both rulesets once the epic is on `main` (SFU1's closing step).

## The owner's answers (2026-12-05)

1. **Required checks (Q-CICHECKS, closed).** Main gate adds `host (rest)`, `kernel (ktest 4 GiB, latency)`, `kernel (ktest 4 GiB, threads)`,
   `kernel (ktest release content)`, `changes` and `docs`; the epic gate adds `changes` and `docs`. The manager applies them for the jobs that
   exist today; `docs` is added to both only once it exists on `main` (a required check that never runs blocks every PR). Recorded in SFU1.
2. **KERNEL-V1-SPEC 4.6.** The owner is amending 4.6 so that SFU7's no-new-wait contract is consistent with the spec; the manager makes the
   amendment, not an engineer, and SFU7 must not edit the spec.
3. No other spec amendment is needed for this epic.
