# The `kernel (abi)` job over its budget (2026-11-28)

Red smoke 46165735874 on `epic/stability`: every job green except `kernel (abi)`, which was cancelled at its 7-minute timeout during
post-job cleanup, 4 s after `make os-ktest-shuffle` had passed. Nothing failed. The measurements and the change, as TESTING.md's
"Budgets" asks.

## Where the job's time went (CI, seconds)

| Phase | main b96f | main 7ddd7272 | epic 46162173974 | epic 46165735874 |
|---|---|---|---|---|
| set-up (checkout, toolchain, caches, QEMU) | 20 | 27 | 36 | 29 |
| `init` debug build | 27 | 33 | 43 | 47 |
| kernel debug build (`fault-skip-entry-check`) | 11 | 14 | 20 | 19 |
| **entry-neg boot** (debug, one hart, whole kernel-only shard) | 101 | 126 | 153 | **166** |
| `init` release build (shuffled numbers) | | 30 | 41 | 37 |
| kernel release build | | 17 | 22 | 21 |
| shuffle boot (release, two harts) | 68 | 79 | 91 | 98 |
| job | 268 | 329 | 409 | 421 (cancelled at 422) |

The runner's speed varies by tens of percent (the same builds took 30 to 40 % longer on the epic runs), so the local boots below,
one at a time on a ten-core Mac with nothing else running, are the comparison.

## Local boots, main 7ddd7272 against epic 86ded7ae (`OS_PROFILE`)

| Boot | main | epic | growth |
|---|---|---|---|
| entry-neg (debug, one hart) | 101.5 s, 358 tests | 113.5 s, 367 tests | +12.0 s (+12 %) |
| shuffle (release, two harts) | 67.3 s, suite guest 60 s | 68.8 s, suite guest 63 s | +1.5 s |

The growth of the debug entry-neg boot, by test: `jobs_do_not_leak` +2.9 s (14.5 to 17.3 s; marked `slow`), the new
`blk_reports_read_only_io_errors_and_timeouts` 2.7 s (T286, #623), the new `a_kill_storm_on_a_channel_loses_no_message` 2.1 s (T266,
#618), `smp_churn_stress` +2.1 s, the new `threads_until_the_frames_run_out_get_no_memory` 1.3 s (T290, #630), `two_thousand_threads_live`
+1.0 s (T290's stack poison is on in debug builds: thread creation is dearer). The shuffle boot is a release build, where the poison is
off (`kstack::POISONS`), and it grew only by the new tests.

## What the entry-neg boot was doing

`child_faults_are_contained` is test 116 of 367 and reports FAIL 10.0 s into the 113.5 s boot. The harness's `--neg` ran the other 251
tests anyway and decided only at the end. That is nine tenths of the boot, and two and a half minutes of the job on the runner.

## The change

`--neg` stops QEMU at the first FAIL line of a named test (`stop_at_verdict` in `scripts/os_boot_test.py`); a control whose named test
passes, crashes or hangs runs to the end or the stall as before. No test moves between tiers and no boot is added or removed. Local:
the entry-neg boot 113.5 s to 10.0 s (the make target 14 s warm); against the normal debug kernel (the mechanism present) the control
still runs the whole boot (115 s) and reports `negative control FAILED`, as it must. The shuffle boot is unchanged: its `slow` tests
cost 8.5 s locally and run in every other kernel-only boot of smoke, but the headroom does not need them cut.

Expected `kernel (abi)` on the runner of 46165735874: 421 s less about 150 s, so about 4.5 minutes.
