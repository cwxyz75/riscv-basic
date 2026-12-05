---
id: SFU1
kind: slice
title: "scans-followup 1: a documentation-only pull request runs no tests in CI (only `changes` and a cheap `docs` job), guarded by check_docs.py and failing closed"
area: testing
horizon: long
complexity: M
change_risk: M
epic: scans-followup
refs: [SFU0, Q-CICHECKS (answered), OD144, docs/reference/TESTING.md, docs/reference/TEST-TOOLS.md]
---

**Why (the owner, 2026-12-05).** Doc-only pull requests, including those into `main`, must not run the expensive jobs: they are strictly
useless there. Today `ci.yml`'s `changes` job already skips `build`, `build (release)`, `qemu` and every `kernel (...)` job for a change of
only `*.md` files, but `host`, `host (rest)`, `models`, `models (shuttle)` and `models (futex)` have no `needs: changes` and always run
(PR #841, one `work/` file: host 3m33s, host (rest) 3m57s, models (futex) 4m43s, models (shuttle) 4m03s).

**Verified facts to build on.**
- A job skipped by its `if:` reports "skipping", and a required check in that state does not block the merge: #841 merged with `build` and
  `build (release)` (required by both rulesets) and every required `kernel (...)` job skipping.
- `host` runs `cargo fmt --check` and `python3 scripts/check_docs.py`; the docs check must still run on a doc-only change (it is the only
  check such a change needs: links, the append-only records, `work.py check`, the SYSCALLS/INVARIANTS tables against `abi`).
- **Some `.md` files are inputs to code tests**: `kcore/tests/usercopy_status.rs` reads `docs/reference/SYSCALLS.md`'s fault table. A
  change to it alone can break `host`. So "any `*.md`" is not a safe definition.
- If the `changes` job fails, every job that `needs` it is skipped, and skipped counts as passed: today a broken scan would let a code
  change merge unchecked. An empty file list (a failed `git diff`) is today classified as "touches nothing": the same hole.

**What.**
1. **Define doc-only precisely, as an allow-list, in one place** (a small script, e.g. `scripts/ci_changes.py`, that `changes` runs, so it
   is host-testable): a change is doc-only when every path in `git diff --name-only --no-renames origin/<base>...HEAD` (both sides of a rename)
   is a Markdown file under `docs/` or `work/`, or a top-level or `home/` `*.md`, **and** is not a file any code or test reads. Never
   doc-only: anything under `.github/`, `scripts/`, the `Makefile`, any `*.toml`, `Cargo.lock`, `*.tsv`, `*.rs`, `*.py`, `*.c`, `*.S`, any
   non-Markdown file, and the Markdown files code reads (found mechanically: `check_docs.py` scans the Rust, Python and Makefile sources for
   `.md` paths, so a new reader joins the deny-list without anyone remembering). `docs/specs/`, `docs/records/` and `docs/prompts/` are
   doc-only like the rest of `docs/` (only the docs check reads them).
2. **Fail closed.** The scan writes `docs_only=true` only on a successful, non-empty diff in a `pull_request`; any error, an empty list, a
   push or a dispatch gives `docs_only=false`. The gated jobs' `if:` runs them when `changes` did not succeed
   (`!cancelled() && (needs.changes.result != 'success' || needs.changes.outputs.docs_only != 'true')`), so a broken scan runs everything.
3. **Gate the tier-0 jobs**: `host`, `host (rest)`, `models`, `models (shuttle)`, `models (futex)` get `needs: changes` and that `if:`; the
   existing `os`/`home` split of `build`, `build (release)` and the boots stays as it is (but fails closed the same way).
4. **A new `docs` job** (no Rust toolchain: Python only) runs `check_docs.py` and `work.py check` on every pull request and push. Move the
   docs check out of `host` (or keep it in both: say which in the PR). It is cheap, so it never skips.
5. **Guard it in `check_docs.py`** (and plant each failure in its `--self-test`): every tier-0 or tier-1 job of `ci.yml` needs `changes` and
   carries the fail-closed condition; the `docs` job has no `if:`; the doc-only allow-list never admits `.github/`, `scripts/`, `Makefile`,
   `*.toml`, a non-`.md` path, or an `.md` path the source scan found read by code; `ci_changes.py` has a self-test of its own (a table of
   path lists and the expected answer, including a rename, an empty list and a `.github/workflows/ci.yml` change).
6. Update `TESTING.md` ("The gates", "Branches": what a doc-only change runs, and the definition) and `TEST-TOOLS.md` in place.

**Acceptance, written first.**
- `python3 scripts/ci_changes.py --self-test` and `check_docs.py --self-test` with the planted cases above, failing before the change.
- **On GitHub, recorded in the PR description with links:** (a) a throwaway doc-only PR into `epic/scans-followup` (one line in a
  `docs/records/notes` file) shows only `changes` and `docs` running, every tier-0 job "skipping", and GitHub reporting it mergeable under the
  "epic gate" ruleset (`gh pr view --json mergeStateStatus`); close it unmerged. (b) a throwaway PR touching `docs/reference/SYSCALLS.md`
  alone runs `host`. (c) one touching a `.md` and a `.rs` file runs everything. (d) one changing only `ci.yml` runs everything. Close them all.
  The path into `main` is shown by the first doc-only PR into `main` after the epic lands (the manager notes its checks in the epic's report).

**Required checks (the owner's answer to Q-CICHECKS, 2026-12-05).** Main gate: add `host (rest)`, `kernel (ktest 4 GiB, latency)`,
`kernel (ktest 4 GiB, threads)`, `kernel (ktest release content)`, `changes` and `docs`. Epic gate (`epic/**`): add `changes` and `docs`. The
manager applies the rulesets for the jobs that exist today. **SFU1's closing step:** once the `docs` job exists **on `main`** (after the epic
lands), add `docs` to both rulesets (`gh api -X PUT repos/cwxyz75/riscv-basic/rulesets/27730451` and `.../27745614`, keeping the rest of each
list), and not before: a required check that never runs blocks every PR. The manager does this step if the engineer has finished.

**Review.** Opus (CI, not kernel). **PR.** One PR into `epic/scans-followup`.
