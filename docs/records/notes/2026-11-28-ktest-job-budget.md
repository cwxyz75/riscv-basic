# The `kernel (ktest)` job over its budget (2026-11-28)

Red smoke 46168818849 on `epic/stability`: every job green except `kernel (ktest)` (`make os-ktest-small`), cancelled at its
7-minute timeout 2 s after its third boot had passed. Nothing failed. The measurements and the change, as TESTING.md's "Budgets" asks.

## What the target boots

`os-ktest-small`: the harness check, then the kernel-only shard (`OS_SHARD=k`, `OS_KFAST=1`: without the tests tagged `slow`) at one
hart, `kaslr_check.py` (ten short boots), the shard at two harts, and the shard again at two harts with `aslr=off` and every counter
started 16 below 2^32 (AB3, CNT1). Three copies of the 357-test shard.

## Where the job's time went (CI, seconds)

| Phase | main 7ddd7272 (46152024103) | epic (46168818849) |
|---|---|---|
| set-up | 28 | 24 |
| `init` and kernel debug builds | 59 | 63 |
| boot 1 (one hart) | 96 (guest 84) | 113 (guest 96) |
| `kaslr_check` | 2 | 2 |
| boot 2 (two harts) | 94 (guest 81) | 114 (guest 97) |
| boot 3 (two harts, `aslr=off ff=`) | 94 (guest 80) | 110 (guest 93) |
| job | 375 | 427 (cancelled at 420) |

`main` was already within 45 s of the budget. In every one of those six boots the slowest test was
`a_two_gib_sparse_vmo_is_mapped_touched_and_given_back` at 20.1 s; it is 20.1 s in every other kernel-only boot of the same smoke too
(four harts, 4 GiB, release, release content, abi shuffle) and in `smoke a`.

## Local boots, one at a time (ten-core Mac, one hart, kfast, `OS_PROFILE`)

| Boot | main 7ddd7272 | epic e7e95ba3 | epic with this change |
|---|---|---|---|
| one hart, wall | 69.3 s | 78.0 s | 57.4 s |
| suite guest time | 61 s | 69 s | 48 s |

The epic's growth at one hart, by test (+8.7 s, 12.6 %): the new `blk_reports_read_only_io_errors_and_timeouts` +2.7 s (T286, #623),
`smp_churn_stress` +2.2 s (1.9 to 4.1 s; T265 #620, the fixer #625, T259 #632), the new `a_kill_storm_on_a_channel_loses_no_message`
+2.0 s (T266, #618), `a_close_that_frees_a_chain_takes_interrupts_between_its_slices` +0.7 s, `a_thread_killed_before_it_ran_runs_no_user_code`
+0.4 s, `a_kill_storm_on_a_stream_loses_no_range` +0.3 s, the new `threads_until_the_frames_run_out_get_no_memory` +0.3 s (T290, #630).

## The 20 seconds

The test's last wait was `job_use_settles(root, 2, before + 1, 20_000).or_else(|_| job_use_settles(root, 2, before, 20_000))`. The count
always settles at `before` (everything is given back once the mapping is gone), so the first wait spent its whole 20 s bound in every
boot and the second then passed at once. The test now waits for `before` alone, within the same bound: a stricter check (the old one
also passed at `before + 1`), the same coverage, and 0.2 s instead of 20.2 s. The old first wait timing out in every boot, at every
hart count, debug and release, is the evidence that `before + 1` is not where the count stops.

## The third boot

The plain two-hart boot and the AB3 boot were the same shard at the same hart count. Now: one hart under `aslr=off` (HD2's first-fit
placements and `programs_are_placed_at_random`'s `aslr=off` branch), and two harts with the `ff=` counters and random placement on.
Every configuration the three boots covered still runs in smoke: random placement at two and four harts, `aslr=off` at one,
counters across the 32-bit boundaries at two, counters from zero at one and four (and at two in `abi`'s shuffle boot, release, ASLR
on; random placement at one hart also runs in `os-count`, the shard under icount). No test is retagged or leaves smoke: the kill
storms, the frames-run-out test and the block-device errors run in all three kernel-only debug boots (one, two, four harts) as before.

Local, the new target one at a time: 1 min 59.6 s and 1 min 59.9 s warm (boots 57.4 s and 56.7 s, suite guest 48 s and 46 s), all
357 tests passing in both boots; `os-ktest-4` 1 min 41 s, 367 tests, the 2 GiB test no longer among the slowest.

## Expected job times (on the runner of 46168818849)

- `kernel (ktest)`: 24 + 63 + 2 × about 93 + 4 = about 277 s, 4.6 minutes (was 7+).
- `kernel (smoke a)`: 373 s less 20 s, about 5.9 minutes; it was 4.6 and 5.4 minutes on the two runs before (its guest time ranged
  171 to 254 s for the same tests across three runs, all runner variance).
- Every other kernel-only boot (`ktest 4 harts`, `ktest 4 GiB`, `ktest release` twice, `abi`'s shuffle boot) is about 20 s shorter.
- `kernel (shell test)` (5 min 26 s) does not run the test and is unchanged.
