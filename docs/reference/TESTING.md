# Testing

The testing policy: which checks run when, on which branch, and what is deliberately not run. The decisions are OD83 (the
tiers), OD140 (the kernel's regime), OD142 (soak and long runs only when the owner asks), OD144 (epic branches, the
feature gate, the commit hook) and OD405 (the feature gate only builds, and warnings are errors in CI). What each check does and how to run or replay it is in `TEST-TOOLS.md`. Measurements,
profiles and the history of the regime are records (`docs/records/testing-2026-11-20.md` is the first).

**The principle.** The project is in primary development. Test time must be in proportion to the change: a small change
gets a build, and the tests and the boots are paid once per phase (OD405). The cost accepted in return is a longer hunt
now and then when a phase's boots fail; "When an epic's smoke is red" keeps that hunt short.

## Branches

| Branch | What it is | What merges into it | Gate |
|---|---|---|---|
| `main` | Always builds and boots. | An epic branch, when its phase is done; a documentation-only change, directly. | The epic gate (tier 1); for a documentation-only change, only `changes` and `docs` (below). |
| `epic/<name>` | One epic: the children of an umbrella work item (a large one may be cut into two or three epics). Cut from `main`. | Feature branches. | The feature gate (tier 0). |
| a feature branch | One work item, or one named part of one, cut from the epic. | Commits. | The commit hook. |

- A feature branch is **squash-merged** into its epic, so an epic is one commit per piece of work.
- An epic is merged into `main` with a **merge commit**, so those commits survive on `main`; the first-parent history of
  `main` is the history that has booted.
- A tidy item, a fix or a CI change that touches code rides on the open epic. Only documentation-only changes go straight
  to `main` (CI runs no test for them: "A documentation-only change", below).
- When `main` moves under an epic, merge `main` into the epic. Never rebase or force-push an epic.
- A commit on an epic has built and passed the host tests. It has not booted. `main` is the only branch that promises a
  boot.

## The gates

| Tier | Gate | Runs | What | Budget | Make target | CI |
|---|---|---|---|---|---|---|
| | the commit hook | every commit, locally | format, the docs check, the alloc check (FA2: the daemons' dependency closure, manifests only), clippy (which does the whole of `cargo check`); **no tests** | seconds when warm | `make hooks` installs it; it runs `fmt-check`, `docs-check`, `alloc-check`, `lint` | none |
| 0 | the feature gate | every pull request (into an epic, and as part of tier 1) | format, the docs check, the alloc check (`docs/reference/ALLOC-ALLOW.md`: the daemons' dependency closure links no alloc beyond the not-yet list; `make alloc-check`, a step of the `docs` job), clippy on the host crates and on everything built for the target (the user programs' two packages, `init/` and `daemons/`), and a **build** of everything with warnings as errors: the host tests' binaries (built with `cargo test --no-run`, not run), the OS kernel with its user programs (debug) and the optimised system image (release), the home kernel, the kernel against the AArch64 stub; **no test runs and no QEMU** (OD405) | 10 minutes per job | `make feature` | `ci.yml`: `docs` (every change), then `host` and `build`, `build (release)` (each skipped for a documentation-only change); `host (rest)` and the `models` jobs skip |
| 1 | the epic gate (smoke) | a pull request into `main`; a push to `main`; by hand on any branch | tier 0, the host tests of every crate and the loom and shuttle model checkers (`host`, `host (rest)`, the `models` jobs), then the boots: the whole suite on the default machine at four harts (two shards), the kernel-only boot at one, two and four harts and in the optimised build, the instruction counts, the release smoke, the shell test, the home computer's boot | 10 minutes per job, the jobs side by side: **about 12 minutes for the whole gate** | `make smoke` (`make check`) | `ci.yml`: the `kernel (...)` jobs |
| 2 | soak | **only when the owner asks** (OD142) | the full matrix (hart counts, round-robin, release, RVA23, no disk, the serial sessions), every negative control, the benchmarks, Miri | none; a piece, 120 minutes | `make soak` (one target at a time, `SOAK_JOBS=1`), `make soak-piece` | `soak.yml`, manual start only (inputs: one target as a piece) |
| 3 | overnight | **only when the owner asks** (OD142) | the long runs: repeat boots, the checked release kernel, schedule perturbation, mutation testing, coverage, the host fuzzer at length, the persistent allocation-failure sweep | 300 minutes per job; a piece, 120 minutes | `OVERNIGHT_TARGETS`, `make overnight-piece` | `overnight.yml`, manual start only (inputs: one target with its seeds, count or shard) |

**A documentation-only change** (SFU1, owner 2026-12-05) runs `changes` and `docs` and nothing else: `host`, `host (rest)`, the
`models` jobs, `build`, `build (release)` and every boot report "skipping", which does not block a merge, in a pull request into an epic
and one into `main` alike. `docs` is the docs check (`scripts/check_docs.py`: links, the append-only records, `work.py check`, the tables of
SYSCALLS.md and INVARIANTS.md against `abi`, the guards of `ci.yml`) and `work.py check`, Python only, and it runs on every pull request and
push, so it is the one check a documentation change needs; `host` no longer runs it. The definition is one allow-list in
`scripts/ci_changes.py`, which `changes` runs: a change is documentation-only when **every path** of
`git diff --name-only --no-renames origin/<base>...HEAD` (so both sides of a rename) is a Markdown file under `docs/` or `work/`, or a
top-level or `home/` `*.md`, **and** no code reads it. Never documentation-only: anything under `.github/`, `scripts/`, the `Makefile`, a
`*.toml`, `Cargo.lock`, a `*.tsv`, a source file, any file that is not Markdown, and a Markdown file that a source names in a string literal
(`docs/reference/SYSCALLS.md` is one: `kcore/tests/usercopy_status.rs` reads its fault table). The readers are found by scanning the
sources, so a new reader joins the list without anyone remembering. The scan **fails closed**: it writes `docs_only=true` only for a
successful, non-empty diff of a pull request; an error, an empty list, a push or a manual start runs everything, and every gated job also
runs when `changes` did not succeed (a skipped job counts as passed, and so does one whose need failed, so a broken scan would otherwise
let code merge unchecked). The docs check refuses a `ci.yml` in which a job lacks `needs: changes` or that condition, or the `docs` job
skips, and an allow-list that admits any of the above.
A **push to `main`** that changes only such documentation starts no run at all (owner 2026-12-12): the `paths` filter of the push trigger
in `ci.yml` leaves it out and puts back the Markdown that code reads. The docs check holds the list to `push_paths` in
`scripts/ci_changes.py`. So the docs check does not run again on `main` after such a merge: two documentation pull requests that clash
(one decision number taken twice) are seen at the next run.

## Rules

1. **A feature merges on tier 0.** A pull request into an epic runs no test and no boot, whatever it touches: it is
   accepted when everything builds without a warning (OD405). Merge it when the feature gate is green. The host tests and the
   model checkers run in the epic gate, with the boots; a test that a feature broke is found there (`make epic-bisect` with
   `TARGET=test` or a `models` target finds the commit). **Warnings are errors in CI** (`scripts/ci_deny_warnings.sh`: `-Dwarnings`
   for every target, joined to each crate's own flags; local builds are lenient, and the commit hook's clippy refuses a warning at
   commit time). A builder runs the host tests they wrote or changed (rule 4): CI will not run them before the epic merges.
2. **An epic merges on tier 1, and tier 1 is not to grow.** Smoke is the right amount of testing for a phase. Its
   budget is 10 minutes of wall time for the whole gate (7 per job, checked). A new boot, or a longer one, is added to
   smoke only by a decision of the owner; work that outgrows the budget is cut or moved (see "Budgets").
3. **No tests as a routine, locally.** The commit hook runs no tests and nothing is run "before a push": CI is the
   check. Not `make feature`, not `make smoke`, not the host test suite, as a habit.
4. **Experiments are welcome.** The one test being written (`cargo test -p kcore --test X`), one targeted boot to
   watch an acceptance check fail and then pass (`make kquick`, or one shard), a mutation check of a new test, a
   reproduction while debugging, static analysis: all fine, at the builder's judgement. The line is between answering a
   question and running a ritual.

   **Exception: a change that touches kernel locking runs the lock census before its PR is opened** (owner-approved,
   2026-12-10). The reason: the lock census (`scripts/lock_census.py check`, `LOCK-ALLOW.md`) is checked only at the
   epic's smoke, after the feature PR has merged, and each failure then costs a smoke round and triage. A change that
   adds or moves a take of a covered lock class, adds a call path that takes one, or adds or removes an allow-list
   row runs **one** targeted kernel-only boot with the census on (it is on by default in the harness): `make os-ktest-4` (that is
   `OS_KPART=noswap OS_SHARD=k OS_SMP=4`, the kernel shard at four harts), with `OS_CENSUS_OUT=<file>` set, then
   `scripts/lock_census.py check <file>` on that log. (The harness runs the same check, strict, on the boot itself; the file
   gives the list of failures a second time and the census to read.) If the change touches a per-hart or wake path
   (the per-hart caches, the run queues, wakes, timers, idle), it also runs the one-hart boot:
   `OS_SHARD=k OS_KFAST=1 OS_SMP=1 OS_CENSUS_OUT=<file> python3 scripts/os_boot_test.py target/riscv64gc-unknown-none-elf/debug/kernel`
   after `make kernel-main` (the path is the Makefile's `OS_ELF`), and the same `check`. The pull request says so
   (which boots, which hart counts, the check's result). This is not a routine for other changes: a change that
   touches no lock runs no boot, and rule 3 stands.
5. **Smoke on an epic, by hand.** `gh workflow run ci.yml --ref epic/<name>` runs the epic gate on an epic branch. It
   is a checkpoint for a long or risky epic (after the change that reworks a lock, say), started by the owner or by the
   builder, never required and never routine: at most a few per epic.
6. **Soak and overnight run only when the owner asks** (OD142). Nobody else starts them: not `make soak` or one of its
   targets locally, not `soak.yml` or `overnight.yml`, not a schedule, not a label. Running `os-repeat` over a soak
   target is a soak run. Changes do not each record a run as owed: nothing is recorded per change, and one
   run of a tier covers everything merged before it. A red soak or overnight run means "fix next", not "revert".
   `make soak` runs its targets **one at a time** (`SOAK_JOBS=1`, T195): the tests follow the host's clock, so boots
   side by side on one machine fail timing bounds for no fault of the kernel, and a red run must mean a defect. **No boot
   runs with more harts in flight than the host has cores** (OD183): the harness refuses a boot whose harts, added to those of
   the emulators already running on the machine, exceed the cores, before its QEMU starts (exit status 3), and `chaos.py` and
   `os-boot-test-checked` fit their hart counts to the host; `OS_ALLOW_OVERCOMMIT=1` overrides it for an experiment whose
   timing results are not evidence (`TEST-TOOLS.md`, "Running several boots at once"). The
   owner may start either tier as pieces of at most two hours (the workflows' dispatch inputs, `make soak-piece`,
   `make overnight-piece`; `TEST-TOOLS.md`, "Running several boots at once").
7. **A work item closes when its epic's gate is green.** An item's acceptance check is written first, as before. `scripts/work.py done` runs in the epic's closing commit,
   made before the pull request into `main` is opened (a push after a green gate runs it all again), so the record reaches `main`
   only with a green boot behind it. The kernel-only boots of tier 1 are the verification
   at one, two and four harts.
8. **Where a new test goes.** Pure logic (a decision, a data structure, a codec, an accounting rule): a host test in a
   pure crate (`kcore`, `ksys`, `proto`, ...), model-based or property-based where it can be. A syscall or server
   behaviour: the QEMU suite (`init/src/bin/suite.rs`). Only what the machine itself shows (traps, the MMU and TLB, SMP
   races, the interrupt controller, FP state, boot, real drivers) must be in QEMU at all. Long, exhaustive or
   seed-heavy things go to tier 2 or 3, not into smoke.
9. **Negative controls and mutation checks** guard a specific mechanism. A mutation check is run once per new test, by
   hand; the standing negative controls are tier 2.
10. **Independent oracles** (the upstream Lua suite, the C transcript against the host build, the BASIC golden corpus,
    real clients) stay in the suite, in smoke, while smoke fits its budget.
11. **An intermittent failure of a kernel test is a defect until its cause is known** (OD140, OD160). A failure that
    appears is investigated, not re-run and noted: first ask whether the change under test could cause it (if so, it
    is that change's defect, to fix in the same PR), then try to reproduce it. A failure counts as **intermittent**
    only after **five** attempts to reproduce it have failed (the same test, target and hart count, the failing seed
    or a record-and-replay capture where there is one: `os-repeat` loops over a smoke target are ordinary debugging, OD160). Then, and not
    before, it gets a work item (area `testing`) with where and when it was seen, the log, what was tried and how to
    trace it, and the PR it appeared on goes on. The item closes only on a named cause or a demonstrated test race,
    never on a count of green runs (OD160). (A job that fails for infrastructure reasons, such as a package mirror
    timing out, is simply re-run.)
12. **Reviews are separate from tests** and unchanged: a kernel or security slice gets its fresh-context review on its
    own feature pull request, before it merges into the epic.

**Tests that need a fresh machine (2026-12-19).** A test that needs 2 MiB blocks (`a_large_vmo_maps_with_no_level_zero_tables`, `a_jobs_large_page_limit_refuses_one_more`, `vmo_create_takes_windows_in_slices`) depends on a property of the machine that the suite uses up as it goes: the kernel holds frames for good (the object registry's cells, the heap's runs, stacks: by design, T382 Rounds 6 and 7), and the swap tests and `the_object_cap_is_reached_without_a_kernel_panic` run memory down, so after them 5 to 9 blocks are left of 128, scattered. That dependency is declared, not left to the order of the list: `FRESH_MACHINE` in `init/src/bin/suite.rs` names these tests, the runner runs them **first** in every boot and every slice that has them (before the other tests of the suite; the kernel's own tests come before the suite in any case), and `scripts/os_boot_test.py` reads the same list and fails a boot whose log has one of them after a test that consumes the machine (`MACHINE_CONSUMERS`: the object-cap test and every swap test; `--selftest-k` checks the check). A new test with this need is added to `FRESH_MACHINE` and nothing else; it gets no job of its own (the CI queue makes each job cost time). The tests keep their retry for a block (`large_block`).

## Toolchains

Two are pinned (DL2, OD423). The root `rust-toolchain.toml` pins a **stable** (the kernel, the home kernel and every host crate). `init/rust-toolchain.toml`
pins a **nightly** (user space: `init/`'s and `daemons/`'s programs and the crates they link, built for our own target, `targets/riscv64gc-unknown-riscv-os.json`, with
`-Z build-std`; and Miri, which runs on the same nightly). rustup uses the nearest file, so a command run from inside `init/` is on the nightly; the Makefile
reaches it only through `scripts/user_cargo.sh`, which installs the pin when it is missing (CI's jobs install the root file's only) and runs cargo with
`--locked`, so that the nightly cargo never rewrites `Cargo.lock`. User space builds into its own target directory, `target/user/`. Its clippy runs with
`--no-deps`: the shared crates are linted once, by the stable clippy of the host lint. A bump of either pin is a pull request of its own. (An older nightly,
`nightly-2026-08-21`, has an LLVM that reports spurious assembler errors for the C library's `global_asm!` at opt-level 2: pick a nightly no older than the
stable's LLVM.)

## When an epic's smoke is red

The feature that broke the boot is one of the epic's commits, and none of them was booted. Find it mechanically:

1. Read the failing job's log first: the harness names the failing test and the last line printed.
2. `make epic-bisect` (on the epic branch, clean tree) bisects from the epic's fork point on `origin/main` to `HEAD`,
   one kernel-only boot at four harts per step: about four boots for fifteen commits. `make epic-bisect TARGET=<target>`
   bisects with the target that failed (`os-boot-test-smoke-a`, `os-ktest-release`, `os-count`, ...).
3. The fix is a feature branch on the epic like any other. The epic's pull request into `main` reruns the gate.

A failure that does not reproduce is rule 11's business, not a reason to rerun the gate.

## Budgets

Every job of `ci.yml` has a 10-minute timeout, which is its budget (the owner raised it from 7 on 2026-12-02, after the posix-memory
epic's smoke a and release ktest landed at about 7.4 minutes); the jobs run side by side, so the gate's wall time is that of its
slowest job, inside about 12 minutes. A job that outgrows its budget fails loudly. Then, in this order:

1. split a suite shard again (the filter is a name rule in the suite and the harness);
2. tag the slowest tests soak-only (`scripts/profile_check.py` prints them);
3. move the logic of QEMU tests to the host (the syscall layer in `ksys`, server protocols over in-memory channels).

Measure before choosing (`TEST-TOOLS.md`, "Measuring"); do not guess. Raising a budget is a decision recorded here.

Every other job keeps its own budget (20 for the tool-build job, and 20 for `kernel (shell test)`: it ran 7.8 to 8.2 minutes, then OF5's `ctest pshared` and `ctest pts pshared` steps took it past 10 and the job was cancelled, 2026-12-04; the owner's budget decision stands for the rest, and its wall time still sets the gate's).

The 4 GiB kernel-only boot (`kernel (ktest 4 GiB, latency)`) was split the same way (2026-12-05): its 300 s ran out with the kernel-scans epic's added work, and `more_threads_than_the_old_stack_window_held` alone is 98 s of guest time. `OS_KPART=rest` (`make os-ktest-big`) runs every Kernel test but those of `BIG_SECOND_HALF` (that one, and since 2026-12-13 five more: below), `OS_KPART=threads` (`make os-ktest-big-threads`, the job `kernel (ktest 4 GiB, threads)`) runs them after the kernel's own tests; the rule is `kpart=` on the kernel line (`debug_stat` 340) in the suite and the harness.

`models (objects, in flight)` was split the same way (2026-12-17, the libc-limits epic's gate): it ran out of its 10 minutes in four gate runs in a row with every test it had run passing (five recompiles of `kcore`, one for each cfg, at about 27 s each, and `inflight_concurrency` under loom at 223 s; on main it took 400 to 562 s, and the epic made `kcore` larger). The job now runs `inflight_concurrency` and its controls; the new job `models (objects, sweep)` (`make os-models-objects-sweep`) runs `sweep_concurrency` and the controls from ORG3 on. The owner chose the split over raising the budget.

`models (futex, attention and model)` was split the same way (2026-12-18, the io-vmo-async epic's gate, run 50394917376): it was cancelled at its 10 minutes while still running controls (the last log line is `pager_index`'s). The epic had added 37 negative controls to it (the pager's events and index, the read request's models, the swap read's flush and events, the table allocation failures, the pager calls), each a rebuild of `kcore` or `ksys`; the job had 19 on `main`. The job keeps what it had on `main` (the attention word, the clock, the collector, the futex model, the dead-pager scan, the pager wait list and the fence model, the port hook); `models (aread)` (`make os-models-aread`: AVR2's read request, under loom and shuttle, and the controls of the calls over the pagers) and `models (pager, swap)` (`make os-models-pager-swap`: the pager's events and index, the swap read's flush and events, the table allocation failures and the pager calls) run the rest. The gate's next run (50413327280) cancelled that job again at 10 minutes, and `models (shuttle, runs, hot)` too: on the runner each control is a rebuild of `kcore` of about 30 s (10 s on a developer's machine). The dead-pager scan's, the pager wait list's, the fence model's and the port hook's controls, and the hot creation's run and controls, moved to `models (port hook, waits)` (`make os-models-port-waits`); AVR6's two starved-state controls moved the other way, into `models (futex, attention and model)`. **The three new jobs are checks a ruleset must name** (`models (aread)`, `models (pager, swap)`, `models (port hook, waits)`); the text before this sentence names two, the owner added them on 2026-12-18; **the third needs the same**. **A job's budget is about 14 controls on the runner.**

**The jobs that were new before it are checks a ruleset must name** (`models (aread)`, `models (pager, swap)`); `make os-models` runs both, and the smoke gate's `SMOKE_TARGETS` names both.

The model jobs were cut again (2026-12-19, the io-vmo-async epic's gate, runs 50422297362 and 50431842414): `models (aread)` (10 m 15 s) and `models (shuttle, controls)` (10 m 3 s) were cancelled in their controls, and `models (futex, requeue)` (9 m 41 s), `models (loom, observers)` (9 m 23 s), `models (objects, process table)` (9 m 7 s), `models (port hook, waits)` (8 m 33 s) and `models (host, controls)` met the limit within a minute. **The cost of a control is the release build of the crate with its fault feature: about 30 s on the runner (a 4-core machine) and 10 s on a developer's, so a local run of a job is much faster than its CI run and says nothing about the budget; size a job by counting its rebuilds, 13 at most (about 6.5 minutes), and by the loom runs it holds (`observer_concurrency` under loom alone is 6 m 17 s on the runner).** The release profile has one codegen unit; the model targets (`os-models-*`) set `CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16` (the Makefile's pattern-specific export), which compiles `kcore` about 2.3 times as fast on a 10-core machine (5.7 s against 13.3 s) and runs the loom and shuttle tests as fast (`inflight_concurrency` under loom: 107 s against 120 s). The jobs were also split: `models (shuttle, controls, 2)` (`make os-models-shuttle-controls-2`: from TTB2's controls on), `models (host, controls, 2)` (`os-models-host-controls-2`: ODV2's review controls under shuttle), `models (futex, requeue, 2)` (`os-models-futex-requeue-2`: the scheduler, hart set and port host controls), `models (aread, host)` (`os-models-aread-host`: the calls over the pagers), `models (loom, observers, controls)` (`os-models-loom-observers-controls`) and `models (objects, thread table)` (`os-models-objects-ttab`: the thread table's loom run and controls, and the hot creation's shuttle run and controls). **These six are checks a ruleset must name**, like `models (aread)`, `models (pager, swap)` and `models (port hook, waits)`. None of the 222 controls of `make os-models` was removed (`make -n os-models | grep -c neg_control`).

`host (rest)` was cancelled at its 10 minutes (2026-12-19, the io-vmo-async epic's gate, run 50483247698: 10 m 15 s, in the third of its six host controls). It ran the host tests of 39 crates (a 3 m 51 s debug build of `kcore` and `ksys`, then 4 m 40 s of tests), the transcripts of the C library's waiting programs, the six controls of `os-models-host-controls-rest` (about 27 s each on the runner: each a rebuild with its fault feature) and the demo pictures. It is three jobs now, nothing dropped: `host (rest)` (the crates that build `kcore`, with the two self-tests), `host (rest, 2)` (`doofs`, `doofs-tools`, `heapcore`, `waitcore`, `fsfmt`, `fdtable`, `memfs`, `mounts`, `pathres`, `profile`, the home crates, the waiting programs' transcripts and the demo pictures) and `host (controls)` (`make os-models-host-controls-rest`). `models (loom, waits)` ran 540 s of its 600 in the same run, so its fence block and its handle-table block (six builds) are `models (fence, hview)` (`make os-models-fence-hview`), unchanged commands; `make os-models` and the smoke gate's `SMOKE_TARGETS` name it. **The three new jobs are checks a ruleset must name**: `host (rest, 2)`, `host (controls)` and `models (fence, hview)`. Not yet measured on the runner: the new jobs' times (about 3 to 4 minutes each expected, from this run's step times; the first run of the split is the proof).

A control that stops being caught by its known schedules (T346) may still be caught by the random search that follows them, on most runs: `fault-attach-split-takes` was caught on about 5 runs in 6 for several commits, and `models (host, controls)` met the one in 6 that missed (run 50431842414). `scripts/neg_control.sh` can only say "not caught" on that run; to find such controls before they fail, run the control twice and check that the failing seed is one of the file's known seeds (the epic's gate repair did this for every shuttle control).

The four-hart debug kernel-only boot (`kernel (ktest 4 harts)`) was split the same way (2026-12-06): red smoke 47617627701 on the wake-observers epic ran it into its 10 minutes with no test output (no hang: the same commit passes the boot in about 6 minutes on a developer's machine, and the other jobs of that run were 30 to 45 percent slower than in the smoke before it). A good run is about 365 s of boot after a 2.5-minute build, so a slow runner leaves no margin. `OS_KPART=noswap` (`make os-ktest-4`) runs every Kernel test but the three heavy swap tests (`committed_memory_beyond_ram_survives_on_swap`, `swapd_death_fails_only_the_pages_on_swap`, `a_fork_child_on_swap_sees_its_snapshot`: 134 s of guest time between them), `OS_KPART=swap` (`make os-ktest-4-swap`, the job `kernel (ktest 4 harts, swap)`) runs those three alone after the kernel's own tests (and, since OMM4, `passes_take_no_global_lock`, which attaches a swap area too); the rule is `kpart=` on the kernel line (`debug_stat` 340). The harness also prints a progress line every 30 s (host seconds, tests done, the last one), so a job cancelled at its limit says where it was.

Smoke a was split the same way (2026-12-06): the epic gate on the wake-observers epic's pull request cancelled it at its 10 minutes with 577 of 607 tests done (450 s of boot on a slow runner, no failure; the job's build and set-up take about 2.5 minutes before the boot). Measured on one machine, one boot each of the three builds, per-test host seconds (`OS_PROFILE`): the whole shard took 268 s at `main`, 267 s at the epic's WOB2 and 265 s at its head, so the epic's changes did not make the guest's work dearer (the 607 tests are 5 more than at `main`, 0.8 s together); the one test that varies is `map_fixed_replace_is_atomic` (a 100-round race of a replacing `process_map` against two spinning readers, its time set by how often the call answers RETRY): 46, 45 and 44 s at the three, 36 to 59 s in other boots (two of those boots were of mixed builds, an incremental build that kept an older kernel). The shard was simply at the edge, with 126 s of its 265 s in fifteen tests. Shard `c` (`make os-boot-test-smoke-c`, the job `kernel (smoke c)`) runs those fifteen (`SHARD_C_TESTS` in the harness, the same list in the suite) with the kernel's own self-tests; shard `a` runs the rest. Booted on the same machine after the split: `a` 140 s and `c` 125 s of boot (265 s before), so on the slow runner of the red gate (1.8 times that machine) each is about 4 minutes of boot after the 2.5 of set-up, 6.5 to 7 minutes of the 10. The new job's name is `kernel (smoke c)` (a required-check ruleset needs it).

Smoke a outgrew its budget again (2026-12-16, the kernel-limits epic's gate: 9 minutes 8 seconds in the first run, cancelled at 10 minutes in the second, with 675 of about 713 tests done at 390 s of boot; `main`'s smoke a ran 5.5 to 9.2 minutes over its last six runs, 694 tests). The epic added 19 tests and made some dearer (`mappings_per_process_are_bounded` runs 65,530 regions since KLIM3: 12.5 s on the CI runner). The five slowest tests left in shard `a` (`a_c_program_uses_eventfd_timerfd_and_signalfd`, `mappings_per_process_are_bounded`, `a_c_program_waits_for_200_children_by_events`, `process_clone_handles_takes_windows_in_slices`, `a_fork_with_100000_handles_works`: 59 s of the 356 s the shard's tests took in the first run) moved to shard `c`, which had run 7 minutes 35 seconds in that run (smoke c), the list in `SHARD_C_TESTS` and in the suite. `kernel (smoke b)` ran 9 minutes 9 seconds in the same run: it is the next one at its limit.

The 4 GiB latency boot (`kernel (ktest 4 GiB, latency)`) outgrew its 300 s again (2026-12-17, the combined libc-limits epic's gate, run 49958590208: 512 of about 625 tests done at 300 s, no failure and no hang; `main` ran its 612 tests in about 255 s). The epic added `a_c_program_passes_linux_sized_arguments` (27.9 s on the CI runner: 100,000 arguments and 2 MiB of strings) and `a_programs_heap_grows_to_its_jobs_limit` (5.9 s), and the boot runs with `OS_KFAST=1`, which skips the Kernel tests marked `slow` in `init/ktests.txt`. The four slowest tests that are not about a 4 GiB machine (those two, `a_c_program_uses_eventfd_timerfd_and_signalfd` at 20.9 s and `mappings_per_process_are_bounded` at 14.5 s: 69 s together) are marked `slow`; they still run at four harts (`kernel (ktest 4 harts)`) and in smoke a and c, and are skipped only by the one-, two- and 4 GiB boots. The budget is unchanged.

The kernel-only boots outgrew their 10 minutes (2026-12-18, the io-vmo-async epic's gate, run 50394917376: `kernel (ktest)`, `(ktest release)`, `(ktest release content)`, `(abi)` and `(smoke a)` cancelled, `(ktest 4 harts)` and `(home computer)` at 9 minutes with 3 failures; every one of them 460 to 600 s on `main`). The epic's `fsd_maps_more_than_1024_files` makes 1030 files through `fsd` one after another (`doofs`'s create is 0.7 ms of host time and 23 to 55 ms of guest time: 90 to 115 s of the CI runner's guest time), the one test that cost a minute and a half more than any other. It is a member of `SWAP_HALF_ONLY` (in the suite and in `scripts/os_boot_test.py`), which runs in the swap half of the four-hart boot (`OS_KPART=swap`, 308 s on `main`) and in no other boot; the host's `doofs` tests (`doofs/tests/cache.rs`) pin the cache's lack of a count of files. `SWAP_HALF_ONLY` also holds seven of AVR6's swap tests (`av_s4_setup`: the ones that need every slot of two areas in use): in every boot with the Kernel tests before them (smoke a, release, release content, abi) the fill swapped out 750 to 4,250 pages fewer than the 5,000 slots (T382, still open: the frames came from somewhere the room measure does not see, and three rebuilds of the rig do not change it), each failing test cost 5 to 10 s, and the four jobs ran out of their 10 minutes; in the swap half, which has nothing before them, they pass. The 4 GiB latency boot (300 s) also ran out of its time with no failure (591 of about 650 tests; the epic's launches are dearer, D22): seven of its slowest tests (`a_c_program_waits_for_200_children_by_events`, `process_clone_handles_takes_windows_in_slices`, `a_fork_with_100000_handles_works`, `memory_calls_take_no_global_lock`, `a_c_program_polls_1000_pipes_at_a_constant_cost`, `killing_a_job_of_200_processes_tears_them_all_down`, `diagnostics_take_no_global_lock`: 57 s on the CI runner) are marked `slow`, which the one-, two- and 4 GiB boots skip; they still run at four harts.

The 4 GiB latency boot ran out of its 300 s a third time (2026-12-24, the streams epic's gate, PR #1421, run 51393896489: the boot was cut at its timeout with about 676 tests done and no failure; the same job on the two earlier gate runs failed the same way; `main` ran 638 tests in about 230 s). The epic added the stream, record-lock and full-disk tests, and the tests' own times (the suite's `tt:` lines) summed to 286 s. Ten more tests that are not about a 4 GiB machine are marked `slow` (`a_full_disk_is_enospc_at_the_write_never_after_it` 16.3 s, `two_sqlite_writers_keep_the_database_whole` 13.9 s, `record_locks_and_flock_between_processes_match_the_host` 12.2 s, `a_mapped_store_on_a_full_disk_is_sigbus` 10.6 s, `pi_lock_and_unlock_against_a_word_that_keeps_changing_finish_and_a_deadline_ends_the_lock` 7.0 s, `a_kill_storm_on_a_stream_loses_no_range` 4.7 s, `two_writers_over_the_limit_and_the_volume_both_finish` 4.6 s, `a_writer_at_its_jobs_limit_copies_a_file_larger_than_the_limit` 4.0 s, `a_store_through_a_shared_mapping_reaches_the_disk` 3.8 s, `two_writers_asking_together_over_the_limit_both_finish` 3.6 s: 81 s together), for about 205 s of tests. They still run at four harts and in the smoke shards. The budget is unchanged (owner's decision). It was not enough (2026-12-24, the same gate, run 51634856833: the runner was slower, `a_two_gib_vmo_committed_whole_stays_within_the_latency_bound` took 28.3 s where it took 18.7 s before, and the boot was cut at 300 s with 606 of about 666 tests done; the `tt:` lines of the 522 that printed one summed to 280 s, so about 313 s of tests with the rest). The latency test stays: it commits a 2 GiB VMO whole and the harness checks its `latency: window:` lines in this boot only (it needs the 4 GiB machine and the `latency-trace` kernel). The 44 slowest other tests of the boot are marked `slow` too (the lines of `init/ktests.txt` that now end in `slow` and were not tagged before; 1.8 to 5.8 s each, from `a_thread_spawned_during_a_process_channel_install_is_covered` down to `a_launcher_started_program_may_fork_and_its_children_end_with_it`: 129 s together), for about 185 s of tests on that runner, a margin of over 100 s. They too still run at four harts (`os-ktest-4`, `os-ktest-4-2`, which are not `kfast`) and in the smoke shards; the one and two hart boots skipped `slow` already. The budget (`OS_BOOT_TIMEOUT` 300) is still unchanged.

Seven kernel jobs were still at 475 to 600 s on the same epic's next gate (2026-12-19, run 50431842414: `kernel (smoke c)` and `(abi)` cancelled at 10 minutes, `(smoke a)` 570 s, `(ktest release content)` 565 s, `(smoke b)` 500 s, `(ktest)` 510 s, `(ktest 4 harts)` 470 s; the runner's speed varies by about 20 percent, so a job under 450 s is the one with the 150 s of slack that a slow runner needs). Where the time went: each job pays about 190 s before its boot (the set-up and two builds) and then boots; so splitting a boot is what shortens a job, and a split does not repeat the boot. Two ways were added. **A slice of a kernel-only boot** (`OS_KSLICE=<i>/<n>`, `kslice=<i>/<n>` on the kernel line, `debug_stat` 440; `scripts/os_boot_test.py` and the suite's `slice_hash`): the boot runs the Kernel tests whose name hashes (32-bit FNV-1a) to `i` of `n`, and the tests that fetch images (`fetch_...`), so the slices together are the boot, a test added later lands in one of them, and they stay about as long as each other (the hash splits the measured times within 10 percent). The harness requires of a slice what the rule says it runs, reports a test of another slice that ran, and keeps the checks that need a test's marker (the interrupt object, the block driver, the fault disks, the disk's content) for the slice that has the test; `--selftest-k` checks that the slices of 2 and of 3 are the whole list, and that the harness's hash is the suite's. It is used on halves: `kernel (ktest)` / `kernel (ktest, part 2)` (`make os-ktest-small`, `os-ktest-small-2`: the one-hart boot), `kernel (ktest 4 harts)` / `(ktest 4 harts, part 2)` (`os-ktest-4`, `os-ktest-4-2`, after `OS_KPART=noswap`), `kernel (abi)` / `(abi, part 2)` (`os-ktest-shuffle`, `os-ktest-shuffle-2`) and `kernel (ktest release content)` / `(ktest release content, part 2)` (`os-ktest-release-content`, `os-ktest-release-content-2`; the checks of the images stay in the first). **Shard d** is shard c's way, for the system boot: 21 of the slowest tests that were left of shard a (133 of its 294 s of guest time, none of them one whose marker a boot of shard a looks for) and `a_fork_child_on_swap_sees_its_snapshot` from shard b (52 of its 273 s: `kernel (smoke b)` ran 500 s), `make os-boot-test-smoke-d`, the job `kernel (smoke d)`; and `make os-ktest-entry-neg` is a job of its own, `kernel (entry neg)`, as it was too much for `kernel (smoke c)` with the boot. New required jobs: `kernel (ktest, part 2)`, `kernel (ktest 4 harts, part 2)`, `kernel (abi, part 2)`, `kernel (ktest release content, part 2)`, `kernel (smoke d)`, `kernel (entry neg)`.

The epic's gate of 2026-12-19 (run 50497388016) had two more jobs at the limit with no failing test: `kernel (ktest 4 harts, swap)` finished its boot at 606 s and was cancelled in the same second (394 s of guest time: `fsd_maps_more_than_1024_files` 126 s, `a_fork_child_on_swap_sees_its_snapshot` 60 s, `committed_memory_beyond_ram_survives_on_swap` 57 s), and `kernel (ktest release)` was cancelled at 579 of about 678 tests (the runner's speed varied by 20 percent against 495 s on the earlier runs). Both are split in halves with `OS_KSLICE`: `kernel (ktest 4 harts, swap)` / `kernel (ktest 4 harts, swap, part 2)` (`make os-ktest-4-swap`, `os-ktest-4-swap-2`: `OS_KPART=swap` with `OS_KSLICE=0/2` and `1/2`; the hash puts `fsd_maps_more_than_1024_files` and `committed_memory_beyond_ram_survives_on_swap` in the first, 130 s of suite guest time, and `a_fork_child_on_swap_sees_its_snapshot` with the lifecycle tests in the second, 92 s; the swap rigs still run after the fetch only, as the swap half needs) and `kernel (ktest release)` / `kernel (ktest release, part 2)` (`os-ktest-release`, `os-ktest-release-2`). The disk check of a slice is the slice-aware one of `disk_owner`. New required jobs (the main gate, as the others of the split): `kernel (ktest 4 harts, swap, part 2)`, `kernel (ktest release, part 2)`. Every kernel job of that run is under 510 s except these two and `kernel (shell test)` (889 s of its 20 minutes); `kernel (ktest 4 GiB, threads)` is at 505 s and `(smoke a)` at 493 s, the next ones to split. A job within 90 s of its 600 s is split.

The shuttle models were split the same way (2026-12-07): `models (shuttle)` (`make os-models-shuttle`, mostly rebuilds of `kcore` for its
negative controls, 15 to 30 s each) ran 7.5 to 8.5 minutes and met its 10 on slow runners (epic gate 47882776391, twice). It is now
`models (shuttle, controls)` (`make os-models-shuttle-controls`) and `models (shuttle, runs)` (`make os-models-shuttle-runs`), about 4 minutes of
make each on the green run 47880649327, with the same commands in the same order; `make os-models-shuttle` is their union.

`models (shuttle, controls)` was split again (2026-12-09): TTB2 added six controls (the donation graph's three faults, under loom and shuttle) and the job was
cancelled at its 10 minutes on the thread-tables epic gate (48388744066); the epic's smoke 48383449903 had it at about 7 minutes and the pull request run
48386681150 at 8 minutes 5 seconds (27 controls at 16 to 20 s of `kcore` rebuild each, and about 1.5 minutes of set-up). The 12 controls that run on the host with
no model checker (OSP3's sweep, the scheduler, SC2, KSC5's hart set, OF3's port and channel models) are now `models (host, controls)`
(`make os-models-host-controls`, about 4 minutes of make); `models (shuttle, controls)` keeps the 15 loom and shuttle controls (about 5). The same commands in
the same order, none weakened; `make os-models-shuttle` is the union of the three targets. The new job's name is `models (host, controls)` (a required-check
ruleset needs it). `models (shuttle, runs)` ran 7 minutes 43 seconds in that run and 9 minutes 13 seconds on that split's own pull request gate (#957), so it was split too (2026-12-09): `models (shuttle, runs)` (`make os-models-shuttle-runs`: the `klock` runs and their controls, the handle table's published copy, the doorbell, the latch, the job heads, and the frame, stop, ticket, futex, idle and run-queue models; about 4 minutes of make) and `models (shuttle, runs, hot)` (`make os-models-shuttle-runs-hot`: the CPU clock, page, VMO and swap models, the IOMMU and port models, the hot lists and OSP5's hot creation, with their controls; about 4 minutes of make). The same commands in the same order, none dropped (the split is at the `fcache_concurrency` line); `make os-models-shuttle` is the union of the four targets. The new job's name is `models (shuttle, runs, hot)` (a required-check ruleset needs it).
`models (futex)` (`make os-models-futex`, 25 rebuilds of `kcore`) was split the same way in the same change: it ran 7.5 to 10 minutes and met its
10 in that change's own gate (run 47887355924). It is now `models (futex, attention and model)` (`make os-models-futex-model`) and
`models (futex, requeue)` (`make os-models-futex-requeue`), about 4 and 5 minutes of make on that slow runner; `make os-models-futex` is their union. It was moved from again on 2026-12-11: ODV2 added two controls (23 in all, 25 s of `kcore` rebuild each) and the job ran 572 s on the obj0-devices smoke and was cancelled at its 10 minutes on the next pull request (48784782724); three of OF3's port controls and three more are now in `models (host, controls)`, which ran 551 s with all six (the first split), so three of the six went back: the job times were 367 s and 551 s, about 440 and 480 expected. `models (host, controls)` was cancelled at its 10 minutes on the epic's second smoke (run 48833193399), in its last control (it ran 8 minutes 21 seconds on ODV4's own gate): its last ten controls (SC2's scheduler masks, KSC5's five hart-set controls, OF3's three port-model and one channel-model controls), unchanged and in their order, now run at the end of `models (futex, requeue)` (`make os-models-futex-requeue`), which ran about 4 minutes there; about 3 minutes of the one job moved to the other. `models (shuttle, controls)` was cancelled at its 10 minutes on the obj0-memory epic's smoke (run 48891454581, 615 s; 429 s and 586 s on OMM3's two pull request gates): OMM1 and OMM2 had added six shuttle controls (the dead-pager scan, the pager wait list's three, the fence model's two, about 20 to 25 s of `kcore` rebuild each). Those six, unchanged and in their order, now run at the end of `models (futex, attention and model)` (`make os-models-futex-model`), the shortest models job (219 to 253 s on those three runs): about 2.5 minutes moved.

The one- and two-hart kernel-only boot (`kernel (ktest)`, `make os-ktest-small`) was split the same way (2026-12-11): on the obj0-memory epic's smokes it ran 9 minutes 50 seconds (48900714316) and was then cancelled at its 10 minutes twice (48918287557, and the epic gate 48924104648, in its second boot). On the last, the job's set-up took about 0.5 minutes, the build 2, the one-hart boot 4 minutes 40 seconds (3 minutes 51 seconds on 48900714316, so the runner was about 1.2 times slower) and the two-hart boot was still running at the limit (3 minutes 12 seconds on 48900714316). The one-hart boot's suite guest time was 214 s over 446 tests on 48900714316 and 259 s over 449 on 48924104648 (the epic's slowest there: `killed_fence_sleeper_leaves_the_family_list` 12.5 s, `fenced_writers_wake_at_the_walks_end_on_four_harts` 10.2 s). The two-hart boot with the counters near 2^32 (AB3) is now `make os-ktest-2`, unchanged, run as the second step of `kernel (ktest 4 harts, swap)` (its own step runs when the swap half failed too), which took 3 minutes 55 seconds to 4 minutes 44 seconds on the epic's runs (1.75 minutes of boot). Expected on a runner 1.2 times slower than 48900714316's: `kernel (ktest)` about 7.3 minutes (0.5 of set-up, 2 of build, 4.7 of boot), and the swap job its 3:55 to 4:44 plus the two-hart boot's 3:12 times 1.2, about 3:50: 7.7 to 8.6 minutes. `make os-ktest` is the union of the four targets; no job was added, so no required-check ruleset changes.

`models (host, controls)` was moved from again (2026-12-14, SIO5's epic): it ran 9 minutes 38 seconds on #1097's gate and had been cancelled once at
10 minutes 15; over the 24 runs before the change it took 385 to 615 s (median 462), runners differing by as much as 1.6 times. The four last controls
of ODV2's block (`fault-work-take-before-flag`, the two `wants_concurrency` ones, `fault-fault-clear-plain`; about 25 s of `kcore` rebuild each) run,
unchanged, at the end of `models (loom, observers)` (258 to 437 s; the first and the last of the four, and the shuttle build the job did not have
before, about 90 s) and of `models (objects, process table)` (295 to 484 s; the two `wants_concurrency` ones, about 50 s). Expected on the slowest
runner seen: 515, 530 and 535 s. The `os-models` union is the same set; no job was added.

Three jobs were cancelled at their 10 minutes on the obj0-lifecycle epic's gate (run 49050913462, 2026-12-12), and the 4 GiB boot passed
the harness's 300 s: the epic's lifecycle tests added 45 to 90 s of guest time to each full boot. Five of them are tagged `slow` in
`init/ktests.txt` (`lifecycle_calls_take_no_global_lock`, `a_thread_runs_only_after_its_record_is_complete`,
`process_calls_take_no_global_lock`, `a_spawn_racing_the_last_thread_exit_is_refused_or_counted`,
`a_thread_made_suspended_and_resumed_at_once_is_never_left_parked`): they are counting and race tests that the boots at four harts and the
shuffled boot still run, and the `OS_KFAST` boots (one hart, two harts, 4 GiB, fail-demo) skip, so none of the five runs at one hart or with
the counters near 2^32 (`os-ktest-2`). The fail-demo target builds only the fail-demo kernel (`make kernel-fail`), not the two others, and
`make os-ktest-entry-neg` moved from `kernel (abi)` to `kernel (smoke c)`: it took 2 minutes 42 seconds there, and `kernel (smoke c)` ran 4
minutes 37 seconds on the same run, so about 7.4 minutes together. No job was added.

The host tests were split the same way (2026-12-01): one `host` job outgrew its then budget of 7 minutes (kcore's tests about 127 s, every other crate's about
96 s, each with its build), so `host` runs kcore's and `host (rest)` the others', side by side.

The release-content job (`kernel (ktest release content)`) gave up its second step the same way (2026-12-12): on the obj0-lifecycle epic's checkpoint smoke (49003932294) it was cancelled at its 10 minutes in `make os-ktest-window-neg`, which takes about 2 minutes; on `main` the job had taken 9 minutes 18 seconds (48937637314). The control is unchanged and now runs as the second step of `kernel (ktest 4 GiB, threads)` (3 minutes 27 to 29 seconds before; it runs when the threads boot failed too). No job was added. The same smoke's other time failures (the two-hart boot and the 4 GiB boot) were the epic's new suite tests, and were cut at the source: the spawn race (15 to 37 s a boot) does 200 rounds that each race instead of 1,000 that mostly did not; `process_calls_take_no_global_lock` (up to 30 s) does 50 rounds of its take count instead of 200; and the backstop test leaves its thread half out where the backstop is above 16,384 threads (65,536 on the 4 GiB machine, 80 s on a runner).

Jobs near the limit were given room on the obj0-lifecycle epic's second gate (2026-12-12). `kernel (ktest 4 harts, swap)` was cancelled
at its 10 minutes in its second boot (run 49063501978: 612 s; the same code took 402 s on 49061779910), as it had been on the first gate
(49050913462). The rule used: a job whose worst time on the current tests was 500 s or more gets room. Nothing was dropped, no budget was
raised, no test newly tagged `slow`, and no job added or renamed. The boots and the lock census of each are unchanged.

| job | worst before (s) | change | expected, fast to slow runner (s) |
|---|---|---|---|
| `kernel (ktest 4 harts, swap)` | 616 | `os-ktest-2` leaves; `LIFECYCLE_HEAVY` (five lifecycle tests, 80 to 95 s of guest time on a slow runner) arrives | 270 to 420 |
| `kernel (home computer)` | 78 | runs `os-ktest-2` too, when the OS changed (a cold build of the kernel and the boot) | 300 to 470 |
| `kernel (ktest 4 harts)` | 513 | `LIFECYCLE_HEAVY` leaves (`OS_KPART=noswap`) | 340 to 420 |
| `kernel (smoke a)` | 545 | `LIFECYCLE_HEAVY` moves to shard `b` | 390 to 460 |
| `kernel (smoke b)` | 415 | gets them | 370 to 510 |
| `models` | 584 | ODV3's loom block to `os-models-ledger` | 310 to 480 |
| `models (ledger)` | 372 | gets it | 370 to 480 |
| `models (shuttle, controls)` | 551 | its last four controls to `os-models-shuttle-runs-hot` | 340 to 450 |
| `models (shuttle, runs, hot)` | 344 | gets them | 320 to 450 |
| `models (futex, requeue)` | 549 | OF3's four host controls to `os-models-objects-slots` | 350 to 470 |
| `models (objects, slots)` | 403 | gets them | 370 to 480 |
| `models (shuttle, runs)` | 559 | OSP3's published copy under shuttle (three commands) to `os-models-loom-observers` | 310 to 480 |
| `models (loom, observers)` | 402 | gets them | 300 to 490 |

The expected times are sums of measured step times, not measurements of these jobs. `LIFECYCLE_HEAVY` includes `lifecycle_calls_take_no_global_lock`
and `process_calls_take_no_global_lock`, so `make os-ktest-4` (the census boot of rule 4) no longer runs them: `make os-ktest-4-swap` does. Under the limit but within a fifth of it, and left
as they are: `kernel (ktest release)` (498), `models (host, controls)` (496), `models (loom, waits)` (481, once), `kernel (ktest 4 GiB,
latency)` (474), `kernel (counts)` and `kernel (abi)` (464). The shell test has its own 20 minutes (682).

`models (shuttle, runs)` met its 10 minutes again on IPF3's pull request gate (run 49098687238: 10 m 0 s, its make step 581 s; 2026-12-13): IPF2 had
added the port hook's shuttle checks and their controls. That block (six commands, about 180 s), unchanged, is now in two jobs: its three shuttle
commands at the end of `models (objects, process table)` (`make os-models-objects-ptab`, which ran 247 to 281 s without them: expected about 400 s) and
its three host controls at the end of `models (futex, requeue)` (`make os-models-futex-requeue`, 319 to 390 s: expected about 420 s);
`models (shuttle, runs)` without it ran 384 and 475 s on PR 1047. Each took the whole block first and was left too near the limit (551 s and 555 s: the
runners vary by a third and more). Nothing dropped, no job added or renamed; `make os-models` is the union as before (`make os-models-shuttle` alone no
longer runs that block).

`models (loom, observers)` was cancelled at its 10 minutes on PR 1047 (run 49111980593; `observer_concurrency` alone took 325 s, 203 s on the run
before). OSP3's shuttle block (`hview_concurrency` and its two controls, about 80 s), unchanged, now runs at the end of `models (loom, waits)`
(`make os-models-loom-waits`, which ran 323 to 393 s: expected about 450 s).

The 4 GiB kernel-only boot passed the harness's 300 s again on the ipc-fast epic's gate (run 49120817534, 2026-12-13): 559 tests done, the
progress lines steady, no failure. The guest had not got slower: one boot each of `main` and the epic (`OS_PROFILE`, one machine) gave 144.8 s
and 145.6 s of guest time over the 581 tests both have, and 6.3 s over the epic's 13 new tests. The boot had no room left: its suite guest
time was 164 to 175 s on a fast runner and 264 to 267 s on a slow one, on `main` (49069244398, 49061779910) as on the epic (49115340300,
49118886182), and the slow ones passed at 284 and 287 s. Five more of the slowest tests now run in the second half (`OS_KPART=threads`,
`BIG_SECOND_HALF` in the harness and the suite), after the image fetch three of them launch children from:
`the_process_backstop_is_exact_with_stock_on_other_harts`, `cost_does_not_grow_with_the_number_of_objects`,
`many_processes_and_the_calls_that_once_locked_every_space`, `channel_call_takes_two_sections` and
`fenced_writers_wake_at_the_walks_end_on_four_harts` (45 s of guest time on a fast runner, 74 s in the red run). All still run at 4 GiB and four
harts with the same checks. On one machine the first half went from 164 to 128 s of boot and the second is 63 s; `kernel (ktest 4 GiB,
threads)` ran 257 to 365 s before, so about 440 s at most is expected. No job was added.

The same day three models jobs were at or near their 10 minutes (run 49120817534: `models (objects, slots)` 581 s, `models (loom, waits)` 544 s,
`models (loom, observers)` 533 s). The runners vary by up to 1.9 times, so room was judged over 30 runs of each job, not one. Commands moved,
unchanged, so `make os-models` and `make os-models-futex` together are the same set:

| what | from | to | about (s, slow runner) |
|---|---|---|---|
| OF3's four host controls of the port and channel models | `os-models-objects-slots` | `os-models-host-controls-rest`, a step of `host (rest)` (a job of its own, `host (controls)`, since 2026-12-19) | 85 |
| ODV4's two host controls | `os-models-loom-observers` | the same | 30 |
| the port hook's loom run and its two controls | `os-models-loom-observers` | `os-models-futex-model` | 60 |
| `cmdq_seen`, `iodomain_cells` and their two loom controls | `os-models-loom-waits` | `os-models-ledger` | 60 |

The longest run in those 30 of `host (rest)` was 341 s, of `models (futex, attention and model)` 465 s and of `models (ledger)` 470 s. A first
placement put 100 to 140 s into `models (machine)`, whose longest run had been 447 s: it was cancelled at its 10 minutes on the pull request's
gate (run 49124613335), its own steps having taken 436 s there.

**The one exception: the tool-build job** (2026-11-26). CI's QEMU is built from its release tarball and cached (`TEST-TOOLS.md`,
"CI's QEMU"), because the distribution's QEMU is too old for the IOMMU. The `qemu` job of `ci.yml` looks the cache entry up and, only
when it is missing, builds it before the boots start. Its timeout is 20 minutes, not 7: a cold build does not fit the gate's budget,
and a build must never land inside a job that boots. On a warm cache it is a lookup, and the boots start after it: the gate's wall time grows
by that job (tens of seconds, mostly the runner's start), and by the build (about 3 minutes) only for the first smoke in a cache
scope. The exception is for building a tool into the cache and nothing else: the job runs no
make target, no test and no boot, and every job that boots restores the entry and fails on a miss rather than building it. No rule
about tests or boots changes.

SIO1 (2026-12-14): the shuttle run of `ring_concurrency` and its two controls are in `models (machine)` (`make os-models-machine`, 295 s on #1086's
first run), not in `models (shuttle, runs)` beside the other `rt::ring` and netring runs: that job ran 465 s there and has reached 532 s. The loom
run and controls are in `models` (400 s with them).

The kernel-limits epic's models (2026-12-16): `models (machine)` was cancelled at its 10 minutes on the epic's gate (run 49796941961; its make took 9 m 58 s there and would have taken about 10 m 55 s; 8 m 38 s and 8 m 49 s on the two runs before, `main` 5 m 47 s to 8 m 27 s), and `models (ledger)` ran 9 m 36 s to 9 m 55 s on all three of the epic's runs (`main` 6 m 49 s to 8 m 19 s). The runner's speed varied by about 1.2 times between the runs (the same 20 rebuilds of `kcore` at 21.4 s in one and 25.6 s in the other). What the epic added, at a rebuild of about 21 s each: to the ledger job KLIM1's `job_closed_stack` and `job_listed_index` with three loom controls and KLIM13's `job_unlink_consumers` with one shuttle control (about 100 s); to the machine job KLIM7's `swapmap_loom` (10 to 19 s) and two controls (about 50 s), beside SIO1's ring (about 50 s) and the older `swapmap_concurrency` run and control (about 40 s). No job had 3 minutes of room over the epic's three runs (`models (objects, slots)` 5 m 48 s to 6 m 58 s, 581 s on 2026-12-13, `models (host, controls)` up to 8 m 28 s), so the nine controls and six runs are one new job, `make os-models-jobs-swap`, `models (jobs, swap)`: unchanged flags and controls, none dropped, the runs merged into one loom and one shuttle line (`make os-models` and the epic gate list it). Expected, from the logs of run 49796941961 and the one before: `models (jobs, swap)` about 5 minutes (9 rebuilds, the loom and shuttle compiles and about 25 s of runs, after 0.5 minutes of set-up); `models (machine)` about 6 m 20 s at the earlier runner's speed and 7 m 40 s at the later one's (from 8 m 49 s and 10 m 55 s); `models (ledger)` about 8 minutes at the speed it ran (from 9 m 36 s). Not measured: the new job's own time, which only its first run shows. The new job's name is `models (jobs, swap)` (a required-check ruleset needs it: the owner adds the name to the epic gate and the main gate rulesets). Still near the limit on the epic's runs and not moved: `models (shuttle, runs)` 9 m 45 s once (7 m 23 s and 9 m 03 s on the others; the epic did not change its commands, `main` 8 m 23 s at most), `models (futex, attention and model)` 9 m 17 s and 9 m 18 s (`main` 9 m 26 s), `models (loom, waits)` 9 m 18 s once (`main` 9 m 17 s), `models (loom, observers)` 9 m 24 s once (5 m 18 s and 6 m 4 s on the others), `kernel (smoke b)` 9 m 9 s once, and `harness (fail-demo)` 9 m 27 s.

**Jobs shown as `cancelled` are jobs cut at their 10 minutes (2026-12-25, the streams epic's gate, run 51729329263).** A job that the gate's log lists as `cancelled` is not "cancelled by an earlier failure": when no job failed, it ran out of its `timeout-minutes` (10 m 15 s from its start in all five below), so the epic's gate had never been green in several runs (51698769791, 51682867590, 51663105807, 51634856833, 51719543091 show the same jobs). Read a cancelled job's start and end times first. The five, with the step that took the time (the job's make step, epic against `main`'s run 50739302367 of 2026-12-21):
- `models (objects, thread table)`, 593 s against 158 s: STR14 had added `holdtab_concurrency` (a 161 s loom run, and three controls at about 50 s each), `hold_loom`, `hold_prio_loom` and the shuttle runs with their six controls to the job's `ttab_concurrency` (60 s on the runner, 39 s on `main`'s). `os-models-objects-holds` (the job `models (objects, holds)`, **a check the epic gate and main gate rulesets must name**) now runs `holdtab_concurrency` under loom and its three loom controls (about 330 s expected); the thread table keeps the rest (about 260 s).
- `models (objects, in flight)` (592 s against 367) and `models (loom, observers)` (596 against 355) ran their loom runs (`inflight_concurrency`, `observer_concurrency`; 260 and 322 s on `main`) past the limit, and `hot_concurrency` took 22.8 s against 6 s. `git bisect` over the epic's 97 commits with `hot_concurrency` as the test (2.3 s good, 13.5 s bad) found STR6's follow-up (3421ce0d): `Jobs::new` made one loom-tracked `AtomicU32` for **every hart the machine can have** (`MAX_HARTS`, 4,096) for the refused level's cells, where it had made one per hart counted, and every model that makes a `Jobs` pays for each object in each of its schedules. The cells are one hart's, written and read in one non-preemptible stretch, so they are plain `core` atomics now (which loom and shuttle do not track); `hot_concurrency` takes 2.4 s again on a developer's machine (13.2 s before; `main` 1.9 s), `inflight_concurrency` under loom 164 s against 141 s on `main` (it had not finished when it was stopped, several minutes past the 570 s the CI job gave it), `observer_concurrency` 255 s (`main` 238 s, the same two runs side by side). The shuttle run and the two shuttle controls of `inflight_concurrency` moved to `os-models-objects-sweep` (the job `models (objects, sweep)`, 3.7 minutes before), so the in-flight job is its loom run and its loom control.
- `kernel (smoke a)` (581 s of its make step against 456) and `kernel (ktest release, part 2)` (578 against 325): both were stopped in `a_full_volume_of_promises_does_not_refuse_a_rename_an_unlink_or_an_attribute` (STR10: 400 files, a volume filled by stream writers and a rename, an attribute and a cut after each write: 32 to 36 s of guest time on a developer's machine, 79 s on the runner in `kernel (ktest release content, part 2)`, where it is the slowest test of 394 by 58 s; the progress lines stood still at it for more than 60 s). It is a member of `SWAP_HALF_ONLY` now (the swap half of the four-hart boot, the part-2 slice, and no other boot). Smoke a had 959 tests against 794 on `main` (a developer's machine, one boot, `OS_PROFILE`: 379 s of guest time, 788 tests done at 293 s, the runner's progress line saying 390 s: the runner is about 1.3 times that). Six more of its slowest tests moved to shard `c` (`a_shell_call_waits_past_30_seconds_for_its_reply` 31 s, `a_replace_over_a_killed_unmappers_regions_takes_them_over`, `a_shared_pi_lock_passed_among_three_processes_never_refuses`, `a_writer_is_measured_while_another_reads_uncached_data`, `two_writers_over_the_limit_and_the_volume_both_finish`, `a_holder_of_a_range_runs_at_its_waiters_priority`: 48 s) and four to shard `d` (`record_locks_and_flock_between_processes_match_the_host`, `a_full_disk_is_enospc_at_the_write_never_after_it`, `a_mapped_store_on_a_full_disk_is_sigbus`, `record_locks_through_fsd_match_the_host`: 30 s), shards `c` and `d` having run 6.2 and 7.0 minutes in this run (`main` 8.1 and 9.2); about 80 and 40 s of the runner's time moved into them, and about 60 s of the runner's guest time out of every kernel-only boot with the swap half left out.
The runner of this run was slower than `main`'s by 1.1 to 1.6 times on code the epic did not touch (`klock`'s slot pool loom run 132 s against 85 s, the thread table's 60 against 39), so a job at 8 minutes here is one at 6 on the other: the table of the run's jobs over 8 minutes follows, with the cut that was made. `models (ledger)` 9.2 (`main` 5.2: the epic added six controls; they moved to `os-models-fence-hview`, 24 s before), `models (loom, waits)` 9.2 (8.4; STR7's `holders_loom` and its three controls moved to `os-models-loom-observers-controls`, 1.6 minutes before), `models (futex, attention and model)` 8.3 (6.4; STR15's two `vmofamily_model` controls moved to `os-models-host-controls-2`, 3.1 minutes before; `make os-models-futex` no longer holds them, `make os-models` does), `models (objects, slots)` 8.5 (5.5; no code of the epic: its controls are loom runs that take 40 to 60 s each on this runner; not changed), `kernel (smoke b)` 9.7 (6.5: the same 39 tests, every one 1.6 to 2.1 times as long as on `main`, `ten_thousand_threads_leak_nothing` 39 s against 19: a slow runner or the epic's kernel, not told apart by the logs, which do not print the CPU; not changed, the next gate says), `kernel (ktest release content, part 2)` 9.9 (4.9: the 79 s test, moved), `kernel (ktest release)` 9.2 and `kernel (abi)` 9.1 (6.2, 7.4: 381 tests against 305 and `a_full_disk_is_enospc_at_the_write_never_after_it` at 20 s; the 79 s test's move is the cut here, the rest not changed), `harness (fail-demo)` 8.6 and `kernel (ktest 4 GiB, latency)` 8.4.

## What enforces this

`scripts/check_docs.py` (part of the commit hook and of tier 0) refuses:

- a feature-gate target that starts QEMU, directly or through anything it depends on;
- a job of `ci.yml` that starts QEMU and is not limited to the epic gate;
- a `make` target in `ci.yml` that is not a smoke target, a job timeout over the budget, or a build matrix;
- a tool-build job (`qemu`) that does more than fill the cache, is not limited to the epic gate, or exceeds its own 20 minutes; a
  job (in `ci.yml`, `soak.yml` or `overnight.yml`) that boots without CI's QEMU, or uses it without needing the `qemu` job;
- a commit hook that runs a test or a boot;
- `make check` being anything but `smoke`;
- a soak or overnight target that its workflow does not run, or that a lower tier does; a `ksys` or `iommucore` test file in no Miri
  shard or in two, or a Miri shard that is not a soak piece or that soak.yml does not run (Miri runs as six pieces, T283);
- a schedule, push or pull-request trigger on `soak.yml` or `overnight.yml`, or any trigger there but a manual dispatch; a dispatch
  input that is not a piece input; a piece job without its 120-minute limit, its guard or `make soak-piece` / `make
  overnight-piece` (which refuse a target outside the tier), and a whole-tier job that would also run in a piece
  (`check_docs.py --self-test` plants each of these);
- (SFU2) a negative control in the `Makefile` (a `cargo test --features fault-...` that must fail) that does not go through `scripts/neg_control.sh`,
  which builds it first with the compiler's output shown (a feature that no longer compiles is an error, not a "caught"); and a kernel thread made
  in `kernel/src` outside `thread.rs` and the self-test files without a `kcore::kwindow::BootKthread` (`thread::spawn_boot`), the list whose length is
  the window's kernel slots, `BOOT_THREADS` (OD303; the kernel also checks at boot that the kernel stacks in use are exactly the boot's own).
