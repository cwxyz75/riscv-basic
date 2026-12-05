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

## The children, in order

| # | Item | What | Size (lines of diff) | Review | Blocked by |
|---|---|---|---|---|---|
| 1 | SFU1 | CI: a documentation-only change runs only `changes` and a new cheap `docs` job; the rule is guarded by `check_docs.py` and fails closed | 200-400 | Opus | none |
| 2 | SFU2 | Feature-gate guards: `BOOT_THREADS` tied to the boot kernel threads at build/host time; negative controls fail when they do not build; clippy with `latency-trace` | 200-400 | Opus | SFU1 |
| 3 | SFU3 | Attention and hart leftovers (KSC2, KSC5): `cur_pid` cleared at idle and the suite retry removed; the kick scan's cost decided; loom with the real orderings; `begin_offline` and the "reached" statistic | 300-600 | **Fable** | SFU2 |
| 4 | SFU4 | Futex leftovers (KSC3): PI cost-row controls F5/F6; the requeue search bounded against unrelated epoch moves; `Bits` reused across retries; the two UNTESTED SHOULD_WAIT rows tested | 300-600 | **Fable** | SFU3 |
| 5 | SFU5 | Measurement and suite fragility: the syscall number carried per thread in the latency trace (KSC1); a generic settle in `instr_per_op`; `map_fixed_replace_is_atomic`'s margin; the model jobs' times | 300-500 | Opus | SFU4 |
| 6 | SFU6 | Root-cause hunts: `memd_ends_only_a_marked_hog` (CRITICAL expected, got Low) and the `irq::window with a lock held` panic of smoke b (#836) | 100-500 | Fable if the fix is kernel code, else Opus | SFU5 |
| 7 | T342 | `resource_dtb`: one shared read-only retained copy; the cap tied to `MAX_HARTS` (owner's design, 2026-12-05) | 300-600 | Opus (T342 says default) | SFU6 |
| 8 | SFU7 | Collector hardening (OD301 leftovers, owner's decisions): the pressure level lifts the collector and asks for a pass; the five calls that refuse at once ask for a pass on refusal (no new waits); SYSCALLS: those refusals can be transient | 400-800 | **Fable** | T342 |

The chain is for one engineer at a time; only SFU2 truly needs SFU1 (both edit `ci.yml`, the `Makefile` and `check_docs.py`). A manager may
reorder SFU3 to T342 freely if it updates the `blocked_by` fields in a docs-only PR first.

## How each is checked (TESTING rule 8; each written first)

| Item | Host / build time | Suite | QEMU only | On GitHub |
|---|---|---|---|---|
| SFU1 | `check_docs.py --self-test` plants a ci.yml whose tier-0 job runs on doc-only changes, a doc-only rule that admits a non-doc path, and a gated job that skips when `changes` fails | none | none | a throwaway doc-only PR into the epic (tier-0 jobs skip, it is mergeable) and one touching a `.rs` file (everything runs) |
| SFU2 | a build/host check that fails when a boot kernel thread is added without raising `BOOT_THREADS` (mutation: add one); a planted negative control that does not compile fails `make os-models-*` | none | none | the feature gate |
| SFU3 | the attention loom model with the production orderings, and a fault feature that weakens one fence and is caught | `killing_one_process_leaves_other_harts_quiet` with no retry | none | |
| SFU4 | `futex_model`/`futex_requeue_concurrency` for the bounded search; a test that the bitmap is allocated once | PI cost rows with F5/F6 controls; the SHOULD_WAIT rows of `futex_lock_pi`/`futex_unlock_pi` | none | |
| SFU5 | latency-trace unit test for the carried call number | cost rows pass with the #837 nap removed | `map_fixed_replace_is_atomic` timed at 4 harts | the model jobs' times read from CI |
| SFU6 | whatever the cause names | a regression test reproducing it | a reproduction (trace) before the fix | |
| T342 | a `MAX_HARTS` tree fits under the cap | `resource_dtb` on a large tree; two callers share pages | none | |
| SFU7 | the collector model: pressure lifts and asks; each refusal kind sets `wanted` and lifts (mutation caught) | a creation refused for memory with cyclic garbage holding it succeeds on retry after the collector ran | none | |

## Done

Every child is merged into `epic/scans-followup` with its review. SFU1's GitHub checks were run and their outcome is in SFU1's PR. The
epic's smoke is green at one, two and four harts (the kernel-only boots), and its pull request into `main` passes the epic gate. The manager
then closes the children and this item.

## Needs the owner

1. **`Q-CICHECKS`**: which checks each ruleset should require (today `host (rest)` is required by neither; `main gate` lacks `kernel (ktest
   4 GiB, latency)`, `kernel (ktest 4 GiB, threads)`, `kernel (ktest release content)`, `kernel (abi)`; `changes` and SFU1's new `docs` are
   required by neither). The settings are the owner's; SFU1 does not change them.
2. **A possible spec divergence (SFU7):** KERNEL-V1-SPEC's 2026-12-05 replacement of 4.6, item 4, says a creating call short of room
   answers QUOTA/NO_MEMORY only when a finished pass found nothing to free; the owner's decision keeps `vmo_create`, `process_create`,
   `thread_spawn`, `job_create` and the queue-meter channel write answering at once. If those count as creating calls in the spec's sense,
   the owner settles it (an amendment or an OD reading); agents do not edit the spec.
3. Otherwise no spec amendment is needed for this epic as written.
