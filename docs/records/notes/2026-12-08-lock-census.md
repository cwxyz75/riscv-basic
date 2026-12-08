# The lock census (LA7)

**Record** (`docs/records/`, append-only). Written for the owner and the fix plan, from the census of the epic `lock-audit`'s own gate.
Documentation only: no code, no spec and no allow-list row is changed here (`docs/reference/LOCK-ALLOW.md` is read, not edited).

- **What it measures.** `epic/lock-audit` (LA1 the per-path census, LA2 the allow-list) is on `main` as merge `5ddf40f2` (PRs #910,
  #912 to #915). Its epic gate was green in run `47982348379` (pull request event, head `e1b30be3`, which the merge carries): eleven
  kernel jobs, twelve boots with `census=on` (the suite and the kernel-only tests, at one, two and four harts, release and debug
  kernels), so the census is that of the whole feature-complete test mix, not of a benchmark.
- **How it was made.** `gh run download 47982348379 --pattern 'census-*'` (11 artifacts), then `python3 scripts/lock_census.py merge` over
  the eleven files: one table of 1,364 cells (class, path, takes outside refills, takes in refills, entries), 24 classes, 166
  paths. The same run's `lock_census.py check` passed, so every cell of a covered class is in the allow-list (re-checked here: none
  is missing). The downloaded files were used as data only.
- **The sections.** 1 the matrix; 2 every class with one instance or a fixed handful, judged; 3 the four existing epics checked
  against the matrix; 4 the `OBJ0` rows by the inventory that owns their path; 5 the open questions the four inventories raised.
  Section 2.7 files the findings; the decision items are `work/Q-TAILDRAIN.md` and the decision-log row OD329.

## 0. How to read the numbers

- **Per entry.** A path's `entries` is how often the census saw it entered (a call, a trap, a thread's loop); a cell's rate is its
  takes divided by the path's entries. The merge **sums twelve boots of different tests**, so a rate is the suite's mix and not a
  program's: `HANDLE_DUPLICATE` is 1.9 million entries because one test hammers it. A rate says how many takes a call makes **when it
  is made in this suite**; it does not say how often a real program makes it. Where the mix matters it is said.
- **The refill column.** A take made by a per-hart cache's refill or drain (exception 1 of SCHED-SMP-SPEC amendment 2026-12-06 (e))
  is counted apart and written `(+x r)`; the allow-list does not check it. A cell with `0 (+x r)` took the lock only in refills.
- **Paths that are not calls.** `boot` has no entries (the numbers are raw takes). `idle`, `collector` have 12 entries: one per boot, so
  their rates are takes per boot. `other_kernel_thread` is the self-tests' own threads. `path_200` and `path_201` belong to the kernel
  test `census_path_survives_a_switch`. `SYSCALL_n` is an unassigned call number that the suite probes (51 numbers; each takes
  `OBJ0` and `TT` on its error path). `switch_reap` and `call_tail_drain` are the two shared-work paths of PRs #913 and #914.
- **Whole-suite size.** 151 call paths (the 100 named calls and 51 unassigned numbers) with 16.8 million call entries; 1,244,148 quiet page
  faults, 138,151 full ones, 1,014,754 device interrupts, 488,518 timer interrupts, 301,125 returns that ended in the tail,
  4,738,448 switch-reap passes. 1,301 cells have takes outside refills; 63 have refill takes only.
- **Which classes.** The sixteen classes of LA2's list are the ones judged in section 2. The per-instance classes (`HT`, `OBJ`, `PORTQ`,
  `TIMERQ`, `AS`, `FUTEX`, `VMO`, `RQ`) are in the matrix and not judged.

## 1. The matrix

Sorted by entries, so the top is the steady state. Each line is one path: its entries, then every class that took a lock on it, with takes per entry
(outside refills), highest first. Read `TT 4.00` as "four takes of the thread-table lock for every entry of this path".

**What the top of the table says.** The steady state is dominated by the per-instance classes (`RQ`, `OBJ`, `HT`, `AS`), which are not
the audit's business, and by a layer of single-instance takes that the suite measures on every call:

- `TT` is **four takes for every full-path call** (87 of the 100 named calls take it at 1.0 or more per entry), and 2.4 for `event_signal`,
  1.5 for `channel_write`, 0.98 per switch-reap pass.
- `OBJ0` is on all 100 named calls, at 1.0 or more per entry on 79 of them (the "about 79 of 100" of OD326, confirmed); only
  `switch_reap` among the paths with 1,000 or more entries has none. Weighted over the twenty hot-path calls it is 0.20 per entry, and
  22.4 million takes in all, 5.9 million of them (26 percent) by `boot`, `idle`, `collector` and the self-tests.
- `JOBS` is on 80 of the 100 named calls (52 at 1.0 or more); `FRAME` on 64 (30); `VMOSTORE` on 56 (28); `PALLOC` on 58 (18); `HEAP` on 55 (9);
  `PI` on 31 (6); `AIA` on 16 (6); `IOMMU` on 19 (6); `KSTACK` on 3 (2).

| Path | Entries | Takes per entry by class (outside refills; `(+x r)` = in refills) |
|---|---:|---|
| `switch_reap` | 4 738 448 | TT 0.98, RQ 0.80, KSTACK 0.030, HEAP 0 (+0.004 r), PALLOC 0 (+0.0002 r) |
| `THREAD_YIELD` | 2 297 272 | RQ 9.64, OBJ 0.005, PALLOC 0.002 (+3.0e-06 r), FRAME 0.001, VMOSTORE 0.0006, JOBS 0.0005, VMO 0.0003, TT 0.0002, OBJ0 0.0002, HEAP 0.0002 (+0.0006 r), HT 4.8e-05, PI 4.3e-05, AS 1.6e-05, SLOTLIST 0 (+6.2e-05 r) |
| `HANDLE_DUPLICATE` | 1 870 877 | TT 4.00, OBJ0 1.09, HT 1.09, OBJ 1.01, JOBS 0.093, PALLOC 0.0006 (+1.0e-05 r), HEAP 0.0004 (+4.9e-05 r), RQ 0.0003, FRAME 0.0003, VMO 3.8e-05, VMOSTORE 2.9e-05, PI 6.4e-06, AS 3.2e-06, SLOTLIST 0 (+0.0001 r) |
| `CHANNEL_READ` | 1 712 963 | OBJ 2.88, JOBS 0.89, FRAME 0.46, AS 0.45, PORTQ 0.061, PALLOC 0.034 (+9.4e-05 r), HEAP 0.026 (+0.014 r), HT 0.025, PI 0.022, RQ 0.006, TT 0.005, OBJ0 0.004, VMO 0.001, VMOSTORE 0.0009, IOMMU 1.8e-06, AIA 1.2e-06 |
| `DEBUG_STAT` | 1 558 960 | TT 4.00, OBJ0 1.00, OBJ 1.00, VMOSTORE 0.013, VMO 0.005, PALLOC 0.005, HEAP 0.003 (+1.3e-06 r), FRAME 0.003, KSTACK 0.003, JOBS 0.002, AIA 0.002, IOMMU 0.001, AS 0.0004, RQ 0.0002, PORTQ 5.1e-06, UART 3.2e-06, SLOTLIST 0 (+1.3e-06 r) |
| `OBJECT_SIGNALS` | 1 414 251 | TT 4.00, OBJ 3.95, OBJ0 1.00, PALLOC 8.4e-05, FRAME 8.3e-05, RQ 6.4e-05, PORTQ 6.4e-05, JOBS 3.3e-05, VMO 2.4e-05, VMOSTORE 1.7e-05, HT 3.5e-06, PI 2.8e-06, HEAP 2.1e-06 (+8.5e-06 r), AS 1.4e-06, SLOTLIST 0 (+2.1e-06 r) |
| `HANDLE_CLOSE` | 1 410 179 | OBJ 4.98, HT 1.05, JOBS 0.78, OBJ0 0.65, TT 0.40, VMOSTORE 0.38, VMO 0.15, FRAME 0.13, PALLOC 0.12 (+0.002 r), PORTQ 0.084, HEAP 0.044 (+0.036 r), TIMERQ 0.035, RQ 0.023, AS 0.016, AIA 0.002, IOMMU 0.001, PI 2.8e-06, SLOTLIST 0 (+0.035 r) |
| `page_fault_quiet` | 1 244 148 | VMO 0.92, AS 0.90, PALLOC 0.71 (+0.001 r), FRAME 0.71, HEAP 0.050 (+0.0004 r), VMOSTORE 0.038, JOBS 0.012, OBJ0 0.011, RQ 0.0003, TT 6.9e-05 |
| `OBJECT_WAIT` | 1 072 603 | RQ 8.16, OBJ 6.25, TT 2.49, OBJ0 0.53, FRAME 0.14, PALLOC 0.12 (+0.001 r), VMOSTORE 0.069, VMO 0.064, JOBS 0.064, HT 0.044, AIA 0.039, PI 0.017, HEAP 0.016 (+0.027 r), AS 0.001, IOMMU 0.0009, PORTQ 7.2e-05, SLOTLIST 0 (+2.9e-05 r) |
| `device_interrupt` | 1 014 754 | RQ 10.3, AIA 3.16, OBJ0 1.44, OBJ 0.13, TT 0.12, IOMMU 0.021, PORTQ 0.002, UART 0.002, HEAP 0 (+0.014 r), PALLOC 0 (+0.0003 r) |
| `EVENT_CREATE` | 769 499 | OBJ 4.00, JOBS 3.08, HT 1.88, TT 0.79, OBJ0 0.22, HEAP 0.012 (+0.002 r), PALLOC 0.011 (+0.0003 r), SLOTLIST 0.007 (+0.051 r), SLOTGROW 0.007, VMOSTORE 0.006, VMO 0.002, RQ 0.0007, FRAME 0.0005, AS 4.9e-05, COLLECTOR 3.1e-05, PI 5.2e-06 |
| `FUTEX_UNLOCK_PI` | 562 502 | TT 4.00, OBJ0 1.00, AS 1.00, FRAME 1.00, FUTEX 1.00, JOBS 1.00, PI 1.00, RQ 0.002 |
| `VMO_WRITE` | 500 004 | VMOSTORE 6.11, TT 4.00, FRAME 3.55, PALLOC 3.42 (+0.0005 r), VMO 2.98, OBJ0 2.27, JOBS 1.64, HEAP 1.59 (+0.008 r), OBJ 1.37, AS 1.02, RQ 0.016, HT 2.4e-05, PI 2.4e-05 |
| `timer_interrupt` | 488 518 | RQ 10.3, TT 0.003, OBJ 0.0005, TIMERQ 0.0003, OBJ0 0.0003, PORTQ 8.2e-05, HEAP 0 (+0.016 r), PALLOC 0 (+0.0002 r) |
| `VMO_READ` | 462 565 | VMOSTORE 6.73, OBJ0 5.71, RQ 5.35, TT 4.26, OBJ 3.62, VMO 2.65, JOBS 2.22, FRAME 2.20, PALLOC 2.04 (+9.3e-05 r), HEAP 1.77 (+0.001 r), AS 1.00, PORTQ 0.005, PI 0.001, HT 2.2e-05, SLOTLIST 0 (+2.2e-06 r) |
| `CHANNEL_WRITE` | 443 132 | OBJ 7.69, RQ 6.72, JOBS 2.05, TT 1.50, AS 1.08, FRAME 1.07, HT 1.01, PALLOC 0.40 (+0.005 r), HEAP 0.40 (+0.11 r), PORTQ 0.23, OBJ0 0.008, PI 0.0008, VMO 0.0005, VMOSTORE 0.0005 |
| `SWAP_DONE` | 425 752 | TT 4.65, OBJ 4.48, RQ 2.76, OBJ0 2.33, VMOSTORE 2.00, FRAME 1.33, JOBS 1.02, VMO 1.00, PALLOC 0.67 (+4.7e-06 r), HEAP 6.8e-05 (+0.002 r), HT 1.4e-05, PI 1.4e-05, AS 7.0e-06 |
| `return_tail` | 301 125 | RQ 6.04, TT 3.09, JOBS 0.63, OBJ0 0.56, PALLOC 0.52 (+0.0007 r), FRAME 0.52, OBJ 0.33, VMOSTORE 0.17, VMO 0.11, HEAP 0.036 (+0.071 r), PI 0.033, HT 0.013, AS 0.006, PORTQ 0.002, IOMMU 6.6e-05, AIA 3.0e-05, TIMERQ 2.7e-05, SLOTLIST 0 (+0.004 r) |
| `PROCESS_MAP` | 261 300 | OBJ 14.0, VMOSTORE 6.09, JOBS 4.06, TT 4.00, VMO 3.03, AS 3.01, OBJ0 2.05, PALLOC 1.30 (+0.006 r), HT 1.01, FRAME 0.44, ENTROPY 0.14, HEAP 0.022 (+0.19 r), RQ 0.001, PI 1.5e-05 |
| `FUTEX_WAKE` | 258 026 | RQ 1.23, FUTEX 1.00, TT 0.33, OBJ0 0.003, AS 0.003, JOBS 0.0001, PI 7.8e-05, HEAP 6.2e-05 (+0.003 r), PALLOC 6.2e-05 (+6.2e-05 r), HT 3.9e-05, OBJ 3.9e-05 |
| `VMO_CREATE` | 177 183 | JOBS 4.39, OBJ 4.13, VMOSTORE 3.68, HT 2.18, VMO 1.23, HEAP 1.06 (+0.13 r), PALLOC 0.33 (+0.004 r), FRAME 0.32, TT 0.29, OBJ0 0.28, AS 0.018, RQ 0.009, SLOTLIST 5.6e-05 (+0.014 r), SLOTGROW 5.6e-05 |
| `CHANNEL_CREATE` | 159 100 | OBJ 10.0, JOBS 3.08, HT 2.05, TT 0.13, OBJ0 0.054, PALLOC 0.003 (+0.004 r), HEAP 0.002 (+0.15 r), FRAME 0.001, RQ 0.001, VMOSTORE 0.0007, SLOTLIST 0.0003 (+0.067 r), SLOTGROW 0.0003, VMO 0.0002, AS 0.0002, COLLECTOR 0.0002 |
| `page_fault_full` | 138 151 | TT 3.68, RQ 1.43, VMO 1.18, OBJ0 1.15, HEAP 1.12 (+0.071 r), FRAME 1.05, PALLOC 0.97 (+0.042 r), AS 0.91, OBJ 0.80, VMOSTORE 0.62, JOBS 0.20, KSTACK 0.086, PI 0.016, HT 0.002, PORTQ 0.001, IOMMU 2.2e-05, SLOTLIST 0 (+7.2e-06 r) |
| `THREAD_SPAWN` | 135 063 | RQ 16.2, JOBS 10.4, TT 8.65, OBJ 7.20, KSTACK 3.15, PALLOC 2.69 (+0.038 r), FRAME 2.59, AS 2.49, PI 2.00, VMOSTORE 1.48, OBJ0 1.28, HT 1.26, HEAP 0.59 (+1.00 r), VMO 0.49, SLOTLIST 0.004 (+0.050 r), SLOTGROW 0.004 |
| `THREAD_EXIT` | 123 093 | RQ 30.6, TT 6.24, OBJ 3.52, JOBS 2.75, PI 2.02, PALLOC 1.79 (+0.035 r), OBJ0 1.02, VMOSTORE 0.94, HEAP 0.71 (+0.63 r), FRAME 0.53, AS 0.48, VMO 0.47, FUTEX 0.012, HT 0.004, SLOTLIST 0 (+5.7e-05 r) |
| `SOCKET_READ` | 118 313 | OBJ 4.78, JOBS 1.20, AS 0.60, FRAME 0.60, HEAP 0.030 (+0.015 r), PALLOC 0.030 (+5.1e-05 r), PORTQ 0.017, TT 0.001, RQ 0.0010, HT 0.0003, OBJ0 0.0003, VMO 0.0003, VMOSTORE 0.0003 |
| `PORT_WAIT_MANY` | 110 798 | PORTQ 15.0, OBJ 11.9, RQ 8.74, FRAME 2.59, JOBS 2.29, TT 2.19, AS 1.88, PALLOC 0.99 (+0.003 r), HEAP 0.42 (+0.11 r), OBJ0 0.38, VMO 0.29, VMOSTORE 0.11, HT 0.030, PI 0.029, IOMMU 0.0005, AIA 0.0003, SLOTLIST 0 (+0.001 r) |
| `fp_trap` | 108 374 | TT 5.01, OBJ0 2.01, JOBS 1.02, FRAME 0.077, PALLOC 0.076 (+0.029 r), RQ 0.071, OBJ 0.020, VMO 0.012, VMOSTORE 0.009, PI 0.003, HT 0.002, HEAP 0.001 (+0.19 r), AS 0.001, PORTQ 9.2e-06, SLOTLIST 0 (+3.7e-05 r) |
| `SOCKET_WRITE` | 70 255 | OBJ 3.28, JOBS 3.14, FRAME 1.16, AS 1.09, TT 0.42, PALLOC 0.32 (+0.002 r), RQ 0.28, HEAP 0.25 (+0.050 r), OBJ0 0.079, HT 0.074, PORTQ 0.025, VMO 0.011, VMOSTORE 0.008, PI 0.002 |
| `INTERRUPT_ACK` | 69 344 | TT 4.00, OBJ 3.00, AIA 1.75, HT 1.41, OBJ0 1.41, PORTQ 0.029, FRAME 0.002, IOMMU 0.002 |
| `PORT_BIND` | 65 721 | OBJ 7.40, TT 4.00, PORTQ 3.98, JOBS 2.03, OBJ0 1.03, HT 1.01, PALLOC 0.020 (+0.005 r), FRAME 0.011, HEAP 0.010 (+0.10 r), VMOSTORE 0.006, VMO 0.002, AS 0.002, RQ 0.0002 |
| `FUTEX_WAIT` | 59 561 | RQ 13.0, FUTEX 5.70, TT 1.89, FRAME 1.80, JOBS 1.31, OBJ0 1.20, AS 1.07, PALLOC 0.71 (+0.011 r), VMO 0.41, VMOSTORE 0.34, OBJ 0.32, PI 0.078, HEAP 0.060 (+0.15 r), HT 0.016, SLOTLIST 0 (+0.0002 r) |
| `PORT_CREATE` | 53 953 | JOBS 3.20, OBJ 3.00, HT 2.12, PORTQ 1.99, TT 0.33, OBJ0 0.14, PALLOC 0.003 (+0.001 r), FRAME 0.003, VMOSTORE 0.002, HEAP 0.001 (+0.015 r), VMO 0.0005, AS 0.0005, SLOTLIST 0 (+0.021 r) |
| `EVENT_SIGNAL` | 53 703 | RQ 8.35, TT 2.40, OBJ 1.00, PORTQ 0.26, OBJ0 0.002, HEAP 0 (+0.020 r), PALLOC 0 (+0.0009 r) |
| `PROCESS_CREATE` | 51 485 | FRAME 257, OBJ 10.7, JOBS 7.95, TT 4.00, OBJ0 1.11, HT 1.05, PALLOC 1.03 (+0.003 r), ENTROPY 0.91, VMOSTORE 0.017, RQ 0.009, AS 0.006, VMO 0.006, HEAP 0.003 (+0.10 r), SLOTLIST 0.0008 (+0.012 r), SLOTGROW 0.0008 |
| `OBJECT_GET_INFO` | 49 922 | TT 4.10, OBJ 2.55, JOBS 1.19, RQ 1.19, FRAME 1.03, OBJ0 1.01, HT 1.00, AS 0.97, VMOSTORE 0.73, VMO 0.36, PALLOC 0.061 (+2.0e-05 r), PI 0.040, PORTQ 0.0006, HEAP 0.0004 (+0.004 r), AIA 2.0e-05, IOMMU 2.0e-05, SLOTLIST 0 (+0.0002 r) |
| `PROCESS_UNMAP` | 49 457 | TT 4.00, JOBS 3.66, OBJ0 3.37, AS 3.32, FRAME 2.80, PALLOC 2.59 (+0.0005 r), OBJ 2.04, VMO 1.98, VMOSTORE 0.98, HEAP 0.024 (+0.045 r), HT 0.012, RQ 0.002 |
| `TIMER_CREATE` | 48 882 | OBJ 5.00, TIMERQ 4.33, JOBS 3.01, HT 2.00, TT 1.03, RQ 1.01, HEAP 0.007 (+0.001 r), PALLOC 0.007 (+0.0001 r), OBJ0 0.005, SLOTLIST 0 (+0.034 r) |
| `PROCESS_MAP_INFO` | 38 991 | TT 4.00, OBJ0 3.00, OBJ 2.00, AS 2.00, FRAME 1.00, JOBS 1.00, VMOSTORE 0.35, VMO 0.17, HEAP 0 (+5.1e-05 r) |
| `CHANNEL_CALL` | 38 658 | RQ 20.9, OBJ 8.69, JOBS 5.62, TT 5.10, AS 3.70, FRAME 3.65, PI 2.09, HT 1.27, PORTQ 0.72, OBJ0 0.53, HEAP 0.41 (+0.039 r), PALLOC 0.41 (+0.005 r) |
| `VMO_COMMIT` | 31 236 | PALLOC 65.9 (+0.009 r), FRAME 64.8, TT 4.00, VMOSTORE 2.01, HEAP 1.17 (+0.058 r), OBJ0 1.01, VMO 1.00, OBJ 1.00, JOBS 0.37 |
| `JOB_CREATE` | 23 400 | JOBS 7.39, OBJ 4.94, TT 4.00, OBJ0 1.02, HT 1.02, AS 0.99, FRAME 0.99, RQ 0.004, HEAP 0.0007 (+0.005 r), PALLOC 0.0007 (+0.0007 r), SLOTLIST 0 (+0.004 r) |
| `SOCKET_CREATE` | 23 391 | OBJ 9.93, TT 4.00, JOBS 3.12, OBJ0 1.18, HT 1.12, PALLOC 0.024, FRAME 0.019, VMOSTORE 0.011, HEAP 0.007 (+0.004 r), AS 0.004, VMO 0.004, RQ 0.0003, SLOTLIST 8.6e-05 (+0.035 r), SLOTGROW 8.6e-05 |
| `VMO_DECOMMIT` | 19 799 | PALLOC 48.8 (+0.002 r), FRAME 48.8, VMOSTORE 16.7, VMO 8.36, OBJ0 7.96, TT 4.01, AS 1.08, OBJ 1.02, JOBS 0.38, RQ 0.052, HEAP 0.002 (+0.070 r), HT 0.002, PI 0.002 |
| `PROCESS_SELF` | 17 774 | TT 4.00, OBJ 3.44, OBJ0 1.25, HT 1.25, JOBS 0.73, PALLOC 0.023 (+0.002 r), FRAME 0.022, RQ 0.021, VMO 0.004, VMOSTORE 0.003, PI 0.002, HEAP 0.001 (+0.028 r), AS 0.0003, SLOTLIST 0.0001 (+0.002 r), AIA 0.0001, IOMMU 0.0001, SLOTGROW 0.0001 |
| `PORT_QUEUE` | 14 864 | OBJ 2.02, PORTQ 2.01, JOBS 1.00, TT 0.055, HT 0.013, OBJ0 0.013, HEAP 0.013 (+6.7e-05 r), PALLOC 0.013, RQ 0.006 |
| `PROCESS_KILL` | 14 525 | PALLOC 39.4 (+0.011 r), FRAME 39.2, OBJ 18.7, RQ 9.00, OBJ0 7.80, TT 6.29, JOBS 5.91, VMOSTORE 4.65, HT 1.89, VMO 1.64, PORTQ 1.63, HEAP 1.32 (+0.34 r), AS 0.61, IOMMU 0.002, AIA 0.0008 |
| `PORT_UNBIND` | 13 151 | TT 4.01, OBJ 3.99, PORTQ 3.94, JOBS 1.99, OBJ0 1.02, HT 1.00, FRAME 0.13, PALLOC 0.13, RQ 0.047, VMO 0.020, VMOSTORE 0.020, HEAP 0.003 (+0.007 r), IOMMU 0.002, AIA 0.002, PI 0.002, AS 0.0008, SLOTLIST 0 (+0.001 r) |
| `TIMER_SET` | 12 960 | RQ 5.18, OBJ 1.82, TT 1.61, AS 1.27, FRAME 1.27, JOBS 1.27, TIMERQ 0.98, HT 0.29, OBJ0 0.29, PORTQ 0.002, HEAP 0 (+0.0002 r) |
| `DEBUG_WRITE` | 12 087 | TT 4.00, OBJ0 1.28, OBJ 1.00, AS 0.99, UART 0.99, JOBS 0.99, FRAME 0.99, HEAP 0.001 (+0.026 r), PALLOC 0.001 (+0.001 r), HT 0.001, VMO 0.001, VMOSTORE 0.001 |
| `PROCESS_CLONE_REGION` | 11 814 | VMOSTORE 15.8, OBJ 10.0, VMO 7.88, OBJ0 7.34, AS 7.21, JOBS 4.00, TT 4.00, PALLOC 2.12 (+0.017 r), HT 1.00, HEAP 0.84 (+0.43 r), FRAME 0.70, RQ 0.030 |
| `PAGER_SUPPLY` | 10 848 | VMOSTORE 12.7, RQ 8.32, OBJ0 6.80, VMO 6.35, TT 5.72, OBJ 3.00, FRAME 2.36, JOBS 2.36, AS 0.006, HEAP 0 (+0.037 r), PALLOC 0 (+0.001 r) |
| `VMO_CREATE_CHILD` | 9 634 | VMOSTORE 9.98, VMO 4.98, TT 4.14, OBJ 3.30, OBJ0 3.08, JOBS 2.81, AS 1.56, HT 1.01, HEAP 0.67 (+0.097 r), RQ 0.61, PI 0.036, PALLOC 0.006 (+0.004 r), SLOTLIST 0 (+0.049 r) |
| `call_tail_drain` | 8 480 | FRAME 1714, IOMMU 1487, PALLOC 227 (+0.039 r), VMOSTORE 16.5, JOBS 4.45, VMO 4.44, HEAP 3.70 (+0.42 r), OBJ0 0.95, AIA 0.93, HT 0.87, RQ 0.28, OBJ 0.24, TT 0.049, PORTQ 0.041 |
| `PROCESS_START` | 7 981 | RQ 8.14, TT 6.99, JOBS 6.64, OBJ 4.55, VMOSTORE 3.79, AS 2.89, PALLOC 2.56 (+0.036 r), KSTACK 2.07, HT 1.99, PI 1.95, VMO 1.90, FRAME 1.84, OBJ0 1.00, ENTROPY 0.84, HEAP 0.026 (+0.98 r), SLOTLIST 0 (+0.0009 r) |
| `VMO_SET_SIZE` | 6 651 | VMOSTORE 5.16, TT 4.00, VMO 2.58, OBJ0 2.29, OBJ 1.00, JOBS 0.33, AS 0.31, FRAME 0.022, PALLOC 0.022, HEAP 0.001 |
| `VMO_CREATE_PHYSICAL` | 6 287 | OBJ 4.68, TT 4.00, JOBS 3.82, VMOSTORE 2.77, HT 1.13, OBJ0 1.13, VMO 0.92, HEAP 0 (+0.65 r), PALLOC 0 (+0.010 r), SLOTLIST 0 (+0.001 r) |
| `other_kernel_thread` | 5 342 | RQ 141, FRAME 25.2, TT 14.8, PALLOC 13.3 (+0.009 r), OBJ 4.24, VMOSTORE 2.45, OBJ0 2.03, VMO 1.79, JOBS 1.52, HEAP 0.83 (+0.29 r), ENTROPY 0.18, KSTACK 0.15, HT 0.099, AS 0.049, PI 0.049, TIMERQ 0.023, SLOTLIST 0 (+0.0007 r) |
| `JOB_KILL` | 5 012 | OBJ 24.2, OBJ0 21.1, JOBS 18.8, FRAME 9.26, PALLOC 9.24 (+0.0002 r), HT 5.60, VMOSTORE 5.56, TT 4.05, RQ 3.00, AS 1.87, VMO 1.85, HEAP 0.46 (+0.76 r) |
| `IODOMAIN_FAULT_READ` | 4 565 | TT 4.00, OBJ 1.97, HT 1.00, OBJ0 1.00, FRAME 0.97, IOMMU 0.97 |
| `VMO_CREATE_DMA_IN` | 4 489 | PALLOC 59.2 (+0.024 r), JOBS 5.93, OBJ 5.19, VMOSTORE 4.89, TT 4.00, FRAME 2.62, OBJ0 2.08, HT 2.08, VMO 1.95, HEAP 0.0002 (+0.76 r), SLOTLIST 0 (+0.024 r) |
| `FUTEX_LOCK_PI` | 3 667 | RQ 7.27, TT 3.96, AS 3.48, OBJ0 2.96, FUTEX 2.67, FRAME 2.49, JOBS 2.48, VMO 1.66, PI 1.49, HEAP 0.015 (+0.38 r), PALLOC 0.011 (+0.031 r) |
| `IODOMAIN_MAP` | 2 700 | FRAME 8.78, VMOSTORE 6.16, TT 4.00, VMO 3.08, IOMMU 2.92, JOBS 2.89, OBJ 1.99, HT 1.00, OBJ0 1.00, PALLOC 0.63 (+0.0007 r), HEAP 0 (+0.058 r) |
| `HANDLE_REPLACE` | 2 615 | TT 4.01, OBJ 1.87, OBJ0 1.01, HT 1.00, PORTQ 0.034, RQ 0.031, JOBS 0.007, HEAP 0 (+0.002 r), PALLOC 0 (+0.0004 r) |
| `OBJECT_SET_NAME` | 2 410 | TT 4.02, OBJ 2.23, HT 1.00, OBJ0 1.00, AS 0.83, FRAME 0.78, JOBS 0.78, VMOSTORE 0.066, VMO 0.037, HEAP 0 (+0.002 r) |
| `INTERRUPT_CREATE` | 1 970 | OBJ 4.73, TT 4.00, JOBS 2.80, AIA 1.86, HT 1.00, OBJ0 1.00 |
| `PROCESS_EXIT` | 1 938 | FRAME 86.3, PALLOC 84.8 (+0.067 r), OBJ 54.5, RQ 49.0, JOBS 22.6, VMOSTORE 18.6, VMO 17.6, TT 10.3, OBJ0 8.48, PORTQ 5.28, HEAP 4.37 (+6.97 r), PI 2.02, HT 1.98, AS 0.83, TIMERQ 0.012, FUTEX 0.008, IOMMU 0.008, AIA 0.004, SLOTLIST 0 (+0.34 r) |
| `PROCESS_CLONE_HANDLES` | 1 859 | OBJ 69.4, TT 4.00, HT 1.97, OBJ0 1.00, JOBS 0.96, HEAP 0.60 (+0.95 r), PALLOC 0.60 (+0.045 r) |
| `IODOMAIN_GRANT_VECTOR` | 1 399 | JOBS 24.2, OBJ0 16.3, HT 16.3, AIA 15.9, FRAME 15.0, IOMMU 15.0, OBJ 4.43, TT 4.00, PALLOC 0.56 (+0.001 r), VMOSTORE 0.004, VMO 0.002, HEAP 0 (+0.032 r), SLOTLIST 0 (+0.010 r) |
| `PROCESS_PROTECT` | 1 364 | JOBS 4.68, TT 4.00, OBJ0 3.58, AS 2.63, OBJ 1.98, VMO 1.97, FRAME 1.88, VMOSTORE 0.82, HEAP 0 (+0.0007 r) |
| `RESOURCE_DTB` | 1 232 | OBJ 4.69, TT 4.00, JOBS 2.98, VMOSTORE 1.86, HT 1.21, OBJ0 1.21, VMO 0.93, SLOTLIST 0 (+0.0008 r) |
| `IODOMAIN_UNMAP` | 1 037 | FRAME 13.6, VMOSTORE 4.26, TT 4.00, IOMMU 3.88, VMO 2.13, HT 1.00, OBJ0 1.00, OBJ 0.97, JOBS 0.94, PALLOC 0.029, HEAP 0 (+0.039 r) |
| `JOB_SET_LIMITS` | 1 005 | TT 4.00, JOBS 1.67, HT 1.00, OBJ0 1.00, OBJ 0.95, AS 0.87, FRAME 0.86, HEAP 0.016 (+0.013 r), PALLOC 0.016 (+0.004 r) |
| `IODOMAIN_CREATE` | 1 003 | JOBS 7.12, OBJ 5.12, FRAME 4.43, IOMMU 4.43, PALLOC 4.31 (+0.008 r), TT 4.00, HT 2.96, OBJ0 2.96, HEAP 2.57 (+0.14 r), SLOTLIST 0 (+0.002 r) |
| `PROCESS_EXCEPTION_CHANNEL` | 904 | OBJ 15.0, TT 4.00, JOBS 3.80, HT 1.00, OBJ0 1.00, HEAP 0.93 (+0.13 r), PALLOC 0.93, SLOTLIST 0 (+0.11 r) |
| `PORT_REARM` | 873 | TT 4.02, OBJ 2.73, PORTQ 2.05, HT 1.00, OBJ0 1.00, JOBS 0.85, RQ 0.094 |
| `FUTEX_REQUEUE` | 806 | TT 4.02, FUTEX 1.80, AS 1.00, OBJ0 1.00, FRAME 0.92, JOBS 0.91, VMO 0.44, RQ 0.10, HEAP 0.051 (+0.076 r), PALLOC 0.047 (+0.027 r) |
| `PAGER_CREATE` | 783 | OBJ 16.5, JOBS 4.96, TT 4.00, HT 1.11, OBJ0 1.11, HEAP 0.031 (+0.22 r), PALLOC 0.031, SLOTLIST 0 (+0.12 r) |
| `IODOMAIN_DESTROY` | 688 | FRAME 17.9, PALLOC 11.5, VMOSTORE 7.47, IOMMU 4.46, TT 4.41, OBJ0 3.59, HT 3.52, RQ 3.39, JOBS 3.38, VMO 2.81, AIA 2.51, OBJ 1.97, HEAP 1.91 (+0.92 r), PORTQ 0.031, PI 0.015, AS 0.007, SLOTLIST 0 (+0.004 r) |
| `CHANNEL_READ_TXID` | 664 | OBJ 1.83, TT 0.19, JOBS 0.14, AS 0.072, FRAME 0.072, OBJ0 0.048 |
| `PAGER_QUERY_DIRTY` | 649 | TT 4.00, VMOSTORE 3.88, HEAP 3.26 (+0.003 r), PALLOC 3.26, OBJ 1.95, VMO 1.94, AS 1.59, FRAME 1.59, JOBS 1.59, OBJ0 1.00 |
| `PAGER_CREATE_VMO` | 552 | OBJ 4.38, JOBS 4.35, TT 4.00, VMOSTORE 2.52, HT 1.13, OBJ0 1.13, VMO 0.84, HEAP 0 (+0.053 r) |
| `TIMER_CANCEL` | 544 | TT 4.01, OBJ0 1.00, OBJ 0.97, TIMERQ 0.93, RQ 0.015 |
| `THREAD_RESUME` | 481 | RQ 7.87, TT 5.54, OBJ 1.90, OBJ0 1.11, HEAP 0 (+0.12 r) |
| `THREAD_SET_SCHED` | 453 | RQ 15.1, TT 7.15, OBJ0 1.13, JOBS 0.93, PI 0.88, OBJ 0.24, HT 0.035, HEAP 0 (+0.004 r) |
| `HART_INFO` | 437 | TT 4.00, OBJ0 1.00, OBJ 0.96 |
| `PAGER_WRITEBACK_BEGIN` | 415 | VMOSTORE 51.7, VMO 25.9, OBJ0 16.2, AS 11.5, TT 4.00, OBJ 1.96 |
| `PAGER_WRITEBACK_DONE` | 407 | TT 4.00, OBJ 1.94, VMOSTORE 1.88, OBJ0 1.00, VMO 0.94 |
| `JOB_EXCEPTION_CHANNEL` | 288 | OBJ 17.5, JOBS 7.78, TT 4.00, HT 1.00, OBJ0 1.00, HEAP 0.97 (+0.049 r), PALLOC 0.97, SLOTLIST 0 (+0.10 r) |
| `THREAD_READ_STATE` | 288 | TT 4.78, OBJ0 0.92, OBJ 0.86, AS 0.83, FRAME 0.81, JOBS 0.81, HEAP 0 (+0.066 r) |
| `PROCESS_SYNC_ICACHE` | 272 | TT 4.00, HT 1.00, OBJ0 1.00, OBJ 0.91 |
| `SOCKET_SHUTDOWN` | 268 | OBJ 2.06, PORTQ 0.38, RQ 0.22, TT 0.17, OBJ0 0.030 |
| `PROCESS_SUSPEND` | 252 | TT 4.10, OBJ 1.65, OBJ0 1.06, RQ 0.65 |
| `HART_SET_ONLINE` | 220 | RQ 13.4, TT 4.00, OBJ0 3.69, AIA 1.94, HT 1.59, FRAME 1.23, IOMMU 1.23, OBJ 0.93 |
| `TIMER_TAKE` | 208 | TT 4.38, RQ 3.04, OBJ0 1.00, OBJ 0.88, TIMERQ 0.46 |
| `THREAD_WRITE_STATE` | 192 | TT 4.39, OBJ0 1.20, JOBS 0.92, OBJ 0.92, AS 0.83, FRAME 0.83 |
| `SYSCALL_3` | 182 | TT 4.00, HT 1.00, OBJ0 1.00 |
| `JOB_SET_SCHED` | 171 | TT 4.19, JOBS 3.61, OBJ0 1.00, OBJ 0.81, RQ 0.48, PI 0.047 |
| `THREAD_SUSPEND` | 160 | TT 4.92, OBJ0 1.75, OBJ 1.01, RQ 0.75 |
| `PROCESS_RESUME` | 157 | RQ 32.1, TT 12.7, OBJ0 2.75, OBJ 1.69, HEAP 0 (+0.051 r), PALLOC 0 (+0.006 r) |
| `SWAP_ATTACH` | 151 | VMOSTORE 162, VMO 54.2, TT 4.00, OBJ 2.73, OBJ0 1.00, FRAME 0.90, JOBS 0.15, HEAP 0 (+0.026 r), PALLOC 0 (+0.020 r) |
| `RESOURCE_SWAP` | 143 | TT 4.00, OBJ 2.15, HT 1.01, OBJ0 1.01, JOBS 0.66 |
| `MEMORY_PRESSURE_CREATE` | 136 | TT 4.00, OBJ 3.18, JOBS 2.35, HT 1.24, OBJ0 1.24 |
| `THREAD_INTERRUPT` | 128 | TT 5.46, RQ 5.12, OBJ0 1.00, OBJ 0.88 |
| `EXCEPTION_RESUME` | 112 | RQ 6.09, TT 5.29, OBJ 2.64, OBJ0 2.36, JOBS 1.21, SLOTLIST 0 (+0.009 r) |
| `SYSCALL_124` | 112 | TT 4.00, HT 1.00, OBJ0 1.00 |
| `SYSCALL_28` | 112 | TT 4.00, HT 1.00, OBJ0 1.00 |
| `SYSCALL_46` | 112 | TT 4.00, HT 1.00, OBJ0 1.00 |
| `SYSCALL_94` | 112 | TT 4.00, HT 1.00, OBJ0 1.00 |
| `SYSCALL_98` | 112 | TT 4.00, HT 1.00, OBJ0 1.00 |
| `SYSCALL_5` | 105 | TT 4.00, HT 1.00, OBJ0 1.00 |
| `SYSCALL_14` | 98 | TT 4.00, HT 1.00, OBJ0 1.00 |
| `SYSCALL_15` | 98 | TT 4.00, HT 1.00, OBJ0 1.00 |
| `SYSCALL_16` | 98 | TT 4.00, HT 1.00, OBJ0 1.00 |
| `SYSCALL_17` | 98 | TT 4.00, HT 1.00, OBJ0 1.00 |
| `SYSCALL_18` | 98 | TT 4.00, HT 1.00, OBJ0 1.00 |
| `SYSCALL_19` | 98 | TT 4.00, HT 1.00, OBJ0 1.00 |
| `SYSCALL_25` | 98 | TT 4.00, HT 1.00, OBJ0 1.00 |
| `SYSCALL_26` | 98 | TT 4.00, HT 1.00, OBJ0 1.00 |
| `SYSCALL_27` | 98 | TT 4.00, HT 1.00, OBJ0 1.00 |
| `SYSCALL_29` | 98 | TT 4.00, HT 1.00, OBJ0 1.00 |
| `SYSCALL_43` | 98 | TT 4.00, HT 1.00, OBJ0 1.00 |
| `SYSCALL_45` | 98 | TT 4.00, HT 1.00, OBJ0 1.00 |
| `SYSCALL_56` | 98 | TT 4.00, HT 1.00, OBJ0 1.00 |
| `SYSCALL_6` | 98 | TT 4.00, HT 1.00, OBJ0 1.00 |
| `SYSCALL_62` | 98 | TT 4.00, HT 1.00, OBJ0 1.00 |
| `SYSCALL_66` | 98 | TT 4.00, HT 1.00, OBJ0 1.00 |
| `SYSCALL_7` | 98 | TT 4.00, HT 1.00, OBJ0 1.00 |
| `SYSCALL_8` | 98 | TT 4.00, HT 1.00, OBJ0 1.00 |
| `SYSCALL_9` | 98 | TT 4.00, HT 1.00, OBJ0 1.00 |
| `SYSCALL_92` | 98 | TT 4.00, HT 1.00, OBJ0 1.00 |
| `SYSCALL_95` | 98 | TT 4.00, HT 1.00, OBJ0 1.00 |
| `JOB_SET_NONPAGED` | 95 | TT 4.00, OBJ 1.33, HT 1.00, OBJ0 1.00, JOBS 0.33 |
| `INTERRUPT_DELIVER_HERE` | 79 | TT 4.00, AIA 1.85, HT 1.85, OBJ0 1.85, OBJ 1.09, FRAME 0.35, IOMMU 0.35 |
| `PAGER_FAIL` | 64 | RQ 6.44, TT 5.33, OBJ0 2.62, OBJ 1.75, VMOSTORE 1.75, VMO 0.88 |
| `SYSTEM_SET_PLACEMENT` | 56 | TT 4.00, HT 1.00, OBJ0 1.00, OBJ 0.71 |
| `SYSTEM_SUSPEND` | 40 | TT 4.00, OBJ0 1.00, OBJ 0.60 |
| `SYSCALL_2` | 26 | TT 4.00, HT 1.00, OBJ0 1.00 |
| `other_exception` | 24 | TT 4.00, HT 1.00, OBJ0 1.00 |
| `SYSCALL_101` | 15 | TT 4.00, HT 1.00, OBJ0 1.00 |
| `SYSCALL_103` | 14 | TT 4.00, HT 1.00, OBJ0 1.00 |
| `SYSCALL_105` | 14 | TT 4.00, HT 1.00, OBJ0 1.00 |
| `SYSCALL_11` | 14 | TT 4.00, HT 1.00, OBJ0 1.00 |
| `SYSCALL_111` | 14 | TT 4.00, HT 1.00, OBJ0 1.00 |
| `SYSCALL_113` | 14 | TT 4.00, HT 1.00, OBJ0 1.00 |
| `SYSCALL_115` | 14 | TT 4.00, HT 1.00, OBJ0 1.00 |
| `SYSCALL_121` | 14 | TT 4.00, HT 1.00, OBJ0 1.00 |
| `SYSCALL_123` | 14 | TT 4.00, HT 1.00, OBJ0 1.00 |
| `SYSCALL_125` | 14 | TT 4.00, HT 1.00, OBJ0 1.00 |
| `SYSCALL_126` | 14 | TT 4.00, HT 1.00, OBJ0 1.00 |
| `SYSCALL_13` | 14 | TT 4.00, HT 1.00, OBJ0 1.00 |
| `SYSCALL_38` | 14 | TT 4.00, HT 1.00, OBJ0 1.00 |
| `SYSCALL_40` | 14 | TT 4.00, HT 1.00, OBJ0 1.00 |
| `SYSCALL_48` | 14 | TT 4.00, HT 1.00, OBJ0 1.00 |
| `SYSCALL_50` | 14 | TT 4.00, HT 1.00, OBJ0 1.00 |
| `SYSCALL_58` | 14 | TT 4.00, HT 1.00, OBJ0 1.00 |
| `SYSCALL_60` | 14 | TT 4.00, HT 1.00, OBJ0 1.00 |
| `SYSCALL_63` | 14 | TT 4.00, HT 1.00, OBJ0 1.00 |
| `SYSCALL_78` | 14 | TT 4.00, HT 1.00, OBJ0 1.00 |
| `SYSCALL_88` | 14 | TT 4.00, HT 1.00, OBJ0 1.00 |
| `SYSCALL_99` | 14 | TT 4.00, HT 1.00, OBJ0 1.00 |
| `collector` | 12 | OBJ 113411, OBJ0 6471, RQ 5710, COLLECTOR 2453, TT 596, JOBS 333, HT 164, FRAME 112, VMOSTORE 67.7, PALLOC 57.5, AS 54.8, PI 27.5, VMO 3.67, HEAP 3.17 (+1103 r), SLOTLIST 0 (+480 r) |
| `idle` | 12 | VMOSTORE 840237, RQ 773542, OBJ0 464722, VMO 387069, JOBS 241507, FRAME 172278, TT 71479, OBJ 51616, PALLOC 25679 (+1733 r), KSTACK 8060, AS 2954, FUTEX 48.0, HEAP 46.2 (+417 r), UART 44.2, TIMERQ 31.7, HT 7.17, SLOTLIST 0 (+0.75 r) |
| `boot` | 0 | RQ 1 751 099, FRAME 913 833, PALLOC 438 948 (+2 930 r), TT 375 315, OBJ0 253 290, OBJ 131 594, VMOSTORE 126 600, VMO 91 667, JOBS 71 176, HEAP 51 917 (+57 894 r), KSTACK 29 455, ENTROPY 8 194, HT 5 018, AS 2 103, PORTQ 2 079, PI 2 074, UART 1 976, FUTEX 768, TIMERQ 707, IOMMU 587, AIA 276, SLOTLIST 13 (+728 r), SLOTGROW 13 |
| `path_200` | 0 | RQ 9 046, TT 1 042 |
| `path_201` | 0 | RQ 2 149, TT 253 |

## 2. Every class with one instance or a fixed handful

The sixteen classes of LA2's list. SCHED-SMP-SPEC amendment 2026-12-06 (e) allows a single-instance lock on a steady-state path only
under exception 1 (a per-hart cache's refill or drain), 2 (a background kernel thread's own state, and a creating call that helps it
only when short of room), 3 (a lock per hardware unit) and 4 (administrative calls). `docs/prompts/lock-audit.md` rule 3 adds: a
lock with one instance on a per-call, per-event or per-fault path goes back **even when exception 3 seems to allow it**. OD312 is
where the exceptions were decided (it names "the collector, reclaim, swap, the drain", "an IOMMU's command queue, the UART" and "hart
online and offline, suspend, resource minting, placement").

### 2.1 The verdicts

"Rows" is the number of (class, path) pairs with takes outside refills in the gate run, and, in brackets, the number of rows the allow-list holds for the class.

| Class | Instances | Rows | Verdict | Under, or removed by |
|---|---|---|---|---|
| `OBJ0` | 1 | 163 (163) | **goes**, everywhere | OD326 (1). No item exists yet: the fix plan's epics (registry, memory, the lifecycle epic, `thread-tables` for `UserState::threads`, and the last epic, which also takes OSP7 and IPF4's whole-system test, OD326 (7)) |
| `AIA` | 1 | 20 (27) | **splits.** Stays on the route-changing and administrative calls (`interrupt_create`, `interrupt_deliver_here`, `hart_set_online`, `iodomain_grant_vector`, `iodomain_destroy`, `debug_stat`) and at `boot`: exception 4 as OD328 labels them (OD312 (4) names only "hart online and offline, suspend, resource minting, placement"; the other labels rest on OD329 below). **Goes** on `device_interrupt` (3.16 takes per interrupt), `interrupt_ack` (1.75), `object_wait` (0.039) and the shared-work paths | OD326, rule 3 above, and LA4's section 5a. No item exists yet: the fix plan's device epic |
| `IOMMU` | 1 | 24 (30) | **splits.** Stays on `iodomain_create`, `_map`, `_unmap`, `_destroy`, `_fault_read`, `_grant_vector` and on the IOMMU's own fault interrupt (0.021 per `device_interrupt`): exception 3 (OD312 (3) names it). **Goes** on every other path (`call_tail_drain` 1,487 per entry; the cleanup's takes on closes, `object_wait`, `process_exit`...: shared work, 2.3) | OD312 (3) for what stays; the fix plan's device epic and the decision on the drain (2.5, `Q-TAILDRAIN`) for what goes |
| `UART` | 1 | 5 (5) | **stays**: exception 3 (OD312 (3) names the UART). `debug_write` takes it once per call (0.99): kept as a debug facility, and whether it counts as administrative is the owner's (section 5, Q-b9) | OD312 (3) |
| `COLLECTOR` | 1 | 3 (7) | **stays**: exception 2 (the collector's own thread, 29,435 takes in 12 boots; a creating call short of room: `channel_create` and `event_create`, 24 takes each in 159,100 and 769,499 entries, 0.0002 and 0.00003 per entry) | OD312 (2), OD316, OD324 (2) |
| `SLOTGROW` | 1 | 8 (19) | **stays**: exception 1, once per chunk of 64 slots (highest rate 0.0069 on `event_create`, under 1/64) | OD323 (1), OD312 (1) |
| `SLOTLIST` | 1 | 8 (19) | **stays**: exception 1, a leaf (the refill column holds 123,214 takes against 5,966 outside it; the highest outside rate is 0.0069) | OD323 (1), amendment 2026-12-07 (f) |
| `ENTROPY` | 1 | 5 (5) | **goes** | MLK4 (a generator per hart; the pool taken to rekey) |
| `KSTACK` | 1 (and the `KPT` and `KASPACE` locks it names) | 8 (29) | **goes** | MLK4 (the slot cache). `thread_spawn` 3.15 and `process_start` 2.07 per entry are the calls' own takes |
| `HEAP` | 1 | 64 (69) | **goes** | MLK4 (runs up to 64 KiB) and LGS2 (the headroom). A gap in both: finding G1 (3.6) |
| `PALLOC` | 1 | 67 (67) | **goes** | MLK2 (user frames from the caches) and MLK4 (kernel runs). The contiguous requests that MLK2 leaves on the leaf are not settled: finding G5 (3.6) |
| `FRAME` | 1 | 73 (73) | **goes** | MLK1 |
| `VMOSTORE` | 1 | 65 (66) | **goes** | MLK3 |
| `JOBS` | 1 | 89 (92) | **goes** | LGS3 (LGS2 for the machine-wide state) |
| `PI` | 1 | 37 (39) | **goes** | TTB2 |
| `TT` | 2 (the thread table and the scheduler's table) | 166 (166) | **goes** | TTB1 |

**No class is left that is on a hot path, is covered by no exception and has no item**, with one exception that is not a class: the
**call-tail drain** (2.5). Its locks are each allowed or removed somewhere, and it is still wrong as a whole, because it runs them on
whichever call is current: that is the finding `Q-TAILDRAIN`. `OBJ0`, `AIA` and the hot-path part of `IOMMU` have no item yet: they wait
for the fix plan that this record feeds (OD326 (7)); that is the plan's input and not a finding.

### 2.2 What each class costs, from the matrix

Rates are takes per entry; every number is in section 1's table.

- **`OBJ0`**: 1.0 or more on `handle_duplicate` (1.09), `debug_stat`, `object_signals` (1.00), `futex_unlock_pi` (1.00), `vmo_read` (5.71),
  `vmo_write` (2.27), `process_map` (2.05), `swap_done` (2.33), `thread_spawn` (1.28), `page_fault_full` (1.15), `fp_trap` (2.01),
  `device_interrupt` (1.44), `job_kill` (21.1); and, among the twenty hot-path calls, 0.65 on `handle_close`, 0.53 on `object_wait` and
  on `channel_call`, 0.38 on `port_wait_many`, 0.29 on `timer_set`, 0.28 on `vmo_create`, 0.22 on `event_create`, and under 0.1 on the rest.
  Section 4 has every row.
- **`TT`**: exactly 4.00 per entry on 53 of the 100 named calls (`object_signals`, `handle_duplicate`, `debug_stat`, `process_map`, `vmo_write`...) **and on all 51 unassigned numbers**, whose
  only code is the dispatcher's entry and return, so the four takes are in the sequence common to every call that goes through the dispatcher's one section (LA4 S11, LA3 A1), before any call-specific code; more on
  lifecycle calls (`process_exit` 10.3, `thread_spawn` 8.65, `thread_exit` 6.24); 0.98 on each switch-reap pass; 2.4 on `event_signal` and 1.5 on
  `channel_write` (the waiter's wake: `home_of`, `pick_next`). The four are not pinned to a site (open, 3.6 G2).
- **`JOBS`**: 24.2 on `iodomain_grant_vector`, 22.6 on `process_exit`, 10.4 on `thread_spawn`, 3.1 on each of `event_create` and `channel_create` (a charge
  and a credit and the creation's `settle`), 2.05 on `channel_write`, 0.89 on `channel_read` (the user copy's `take_tail`).
- **`FRAME`**: every user copy and fault (1.07 on `channel_write`, 0.46 on `channel_read`, 0.71 on a quiet fault), 2.2 to 3.5 on `vmo_read` and `vmo_write`, tens per
  entry on the calls that free or commit pages (`process_exit` 86, `vmo_commit` 65, `vmo_decommit` 49), 1,714 per `call_tail_drain` entry.
- **`PALLOC`** follows `FRAME` for pages (0.71 on a quiet fault, 3.4 on `vmo_write`, 59 on `vmo_create_dma_in`) and adds kernel runs.
- **`VMOSTORE`**: 6.7 on `vmo_read`, 6.1 on `vmo_write` and on `process_map`, 3.7 on `vmo_create`, 0.62 on a full and 0.038 on a quiet fault, 0.38 on `handle_close`;
  162 on `swap_attach` and 52 on `pager_writeback_begin` (per-page loops).
- **`HEAP`**: about one take per call on `vmo_read` (1.77), `vmo_write` (1.59), `vmo_create` (1.06) and the full fault (1.12), 0.4 on `channel_write` and `channel_call`,
  4.37 on `process_exit`; the refill column adds 739,964 takes, unchecked.
- **`PI`**: 2.09 per `channel_call` and 1.0 per `futex_unlock_pi`; 2.0 on each of `thread_spawn`, `thread_exit`, `process_start`, `process_exit`; the rest are rare (2.3).
- **`AIA`**: 3.16 per device interrupt (3.2 million takes, 94 percent of the class), 1.75 per `interrupt_ack`, 15.9 per `iodomain_grant_vector`.
- **`IOMMU`**: 12.6 million of its 12.7 million takes are on `call_tail_drain`; the fence polls of a domain's map, unmap, destroy and grant take it once per poll.
- **`KSTACK`**, **`ENTROPY`**, **`UART`**, **`COLLECTOR`**, **`SLOTGROW`**, **`SLOTLIST`**: see the verdict table; none is above 3.2 per entry on any path, and
  only `thread_spawn` (3.15), `process_start` (2.07), `process_create` (0.91, `ENTROPY`) and `debug_write` (0.99, `UART`) are above 1.

### 2.3 Own take, or shared work charged to the call

The census charges a take to the path of the **thread that made it**. Two kinds of shared work have a path of their own since PRs
#913 and #914 (`switch_reap`, `call_tail_drain`). **A row of a class below that is not named in this section is the call's own take**:
its site is in the call's own sections (`with_caller`, `bkl::section`, the call's memory session or ledger take, the call's own
lock), by the take-site list (`lock_census.py sites --list`) and the inventories' sections 1. The rows named here are the exceptions, with the evidence.

**Shared work still charged to a call (the census does not split it):**

| Rows | Judgement | Evidence |
|---|---|---|
| `VMOSTORE`, `OBJ0`, `AIA`, `IOMMU`, `JOBS`, `FRAME`, `HEAP`, `PALLOC` on `IODOMAIN_GRANT_VECTOR` (e.g. `VMOSTORE` 6 takes in 1,399 entries, `AIA` 15.9 and `IOMMU` 15.0 per entry) | **Mixed, the split is open.** The call's own takes are its sections and its retries (`grant_in`, `grant_written` per retry, fence polls). The tail is shared: the call ends in `settle_vectors` (which begins with `drain_destructions`), and `resettle` runs `settle_moves` | `ksys/src/iodomain.rs`: `iodomain_grant_vector` ends `settle_vectors(e)`; `settle_vectors` starts `drain_destructions(e)` and loops over every revoking vector; `resettle` calls `settle_moves`. The `VMOSTORE` takes (`Kenv::mem` → `vmofam::Session::call`) are the shared part: other domains' `finish_destroy` |
| the same classes on `IODOMAIN_DESTROY` (`VMOSTORE` 7.47, `FRAME` 17.9, `PALLOC` 11.5 per entry, `AIA` 2.51) and `IODOMAIN_CREATE` (`drain_destructions` first) | **Mixed, the split is open.** The call's own `finish_destroy` is its own; `settle_destructions` and `settle_vectors` after it finish any domain's pending destruction | `ksys/src/iodomain.rs` about lines 984 to 998 (`finish_destroy`, then `settle_destructions`, `settle_vectors`); `iodomain_create` begins with `drain_destructions` |
| `AIA` and `IOMMU` on `HANDLE_CLOSE` (2,950 and 1,896 takes), `PORT_UNBIND`, `PROCESS_EXIT`, `PROCESS_KILL`, `PROCESS_SELF`, `OBJECT_GET_INFO`, `CHANNEL_READ`, `return_tail` (1 to 30 takes each) | **Shared** (the rows of 30 takes or fewer), **mixed** for `HANDLE_CLOSE`. The takes are `bury`'s arms for a device domain (`iommu::closed`), a vector (`iommu::vector_closed`, `aia::with_irq`) and a wired interrupt (`aia::release`), which `cleanup_dead` runs at the tail of whichever call finds dead objects (`CLEANUP_HINT`). A close of a domain's or an interrupt's last handle is the closer's own; the rows with a handful of takes on calls that close nothing are other threads' deaths | `kernel/src/user/wake.rs`: `cleanup_dead` (line 299), `bury` (342; `iommu::closed` 352, `vector_closed` 371, `aia::release` 383); LA4 S13 to S15 |
| `FRAME`, `PALLOC`, `VMOSTORE`, `JOBS`, `HEAP` on `HANDLE_CLOSE` (0.13, 0.12, 0.38, 0.78, 0.044 per entry) and on `PORT_UNBIND`, `PROCESS_*`... | **Mixed.** The same `cleanup_dead` and `finish_full` (the hot close's remainder) free memory and credit jobs for objects that other calls closed. It is **not on `call_tail_drain`**: a third path would split it (a recommendation, not done here) | `wake.rs:cleanup_dead`; LA3 section 1.3 (group C) and pair P23 |
| `JOBS`, `FRAME`, `PALLOC`, `VMOSTORE`, `HEAP`, `OBJ0`, `AIA`, `IOMMU`, `TT` on `call_tail_drain` | **Shared by definition** (`iommu::drain`, `cow_sync`'s `drain_dying` and `send_notices`) | `kernel/src/arch/riscv64/iommu.rs:drain`; `kernel/src/user/calls.rs` about lines 1529 to 1537; judged in 2.5 |
| `HEAP` and `JOBS` on `device_interrupt` and `timer_interrupt` | **Shared** (the trap tail's `heap::service`), but **absent from this run** (2.4) | `kernel/src/heap.rs:service`, `rebalance_headroom` |
| `PI` on `EVENT_CREATE` (4 takes in 769,499 entries), `HANDLE_CLOSE` (4 in 1.4 M), `OBJECT_SIGNALS` (4), `HANDLE_DUPLICATE` (12), `VMO_WRITE` (12), `PROCESS_MAP` (4), `SWAP_DONE` (6), `VMO_READ` (678), `CHANNEL_READ`, `CHANNEL_WRITE`, `SOCKET_WRITE`, `PORT_WAIT_MANY`, `OBJECT_WAIT` | **The call's own wait, probable, not pinned by an experiment.** The candidate that fits is a **fence wait inside the call's user copy**: `waits.rs:pager_wait` (the `FENCE_PAGER` branch) calls `fence::wait`, which takes `PI` to lend the walker the thread's priority (`enter`) and to take the lend back (`fence_leave`), two takes per wait; 4 or 12 takes are two or six waits, and every call that copies to or from user memory can wait there. The other candidate named in the allow-list, a thread's removal from the graph at a section's end (`pi_thread_gone`), is called only from `lifecycle.rs` (a thread's teardown, line 803), so it can sit on `PROCESS_KILL` and `PROCESS_EXIT` and not on these calls. The donating and spawning sites (`pi_donate_for_call`, `pi_reserve_thread`, `pi_register`, `set_priority_held`) are not reachable from them either | `kernel/src/user/fence.rs:wait`, `enter`, `ended`; `waits.rs:717`; `trap.rs:1667` and `2049`; `lifecycle.rs:803`; the `PI` take-site list |
| `PI` on `THREAD_YIELD` (98 takes in 2.3 M entries) | **Open.** No donating site is reachable from `thread_yield` by reading. A donation chain or a PI futex that the yield's switch ends is the candidate | none found |

**Own takes that look odd and are not shared:** `ENTROPY` on `PROCESS_MAP` (0.135; `process_map` draws its placement offset, `entropy::placement_below` in `calls.rs` about line 312), `PALLOC` 59 per `VMO_CREATE_DMA_IN` (contiguous DMA runs
are asked of the leaf), `VMOSTORE` 162 per `SWAP_ATTACH` and 52 per `PAGER_WRITEBACK_BEGIN` (the call walks the families, a take per family), `UART` 0.99 per `DEBUG_WRITE`, `KSTACK` on `THREAD_SPAWN`
and `PROCESS_START` (the stack slot), and on `switch_reap` (0.030: `Drop for KStack`, the reap's own free).

**Open:** `KSTACK` on `page_fault_full` (11,927 takes in 138,151 entries, 0.086). `page_fault_full` is the only call-like path with the class that is not a creation or a reap.
The class's sites include `KASPACE.lock` in `vmofam.rs:take_tail` (`Session::kernel_as`, which its comment says is the kernel's page-fault handler; the only callers found by grep are the self-tests) and `KPT.lock`;
which one a user's full fault reaches is not settled by reading. `TT`: the four per full-path call (3.6 G2) is not pinned to a site either.

### 2.4 Allow-list rows that the green run never shows

The gate's census (run `47982348379`) shows no take outside refills for 71 of the 876 rows. Candidates for removal by the fix plan (not edited here):

- **Stale: 21 `KSTACK` rows**, all `to go: MLK4`: `CHANNEL_CALL`, `CHANNEL_WRITE`, `EVENT_CREATE`, `FUTEX_LOCK_PI`, `FUTEX_UNLOCK_PI`, `FUTEX_WAIT`, `HANDLE_CLOSE`,
  `IODOMAIN_DESTROY`, `JOB_KILL`, `OBJECT_WAIT`, `PORT_WAIT_MANY`, `PROCESS_KILL`, `PROCESS_MAP`, `THREAD_EXIT`, `THREAD_SET_SCHED`, `VMO_CREATE_CHILD`, `collector`, `device_interrupt`, `fp_trap`,
  `return_tail`, `timer_interrupt`. They come from the first list (run 47959426214), made when the reap was charged to the resumed thread's path (run 47968164690 showed it); the reap is on `switch_reap` since #913, and the run shows
  `KSTACK` only on `boot`, `idle`, `THREAD_SPAWN`, `PROCESS_START`, `other_kernel_thread`, `page_fault_full`, `switch_reap` and `DEBUG_STAT`. Safe to remove now: the take is gone, not rare.
- **Not shown in this run (24 rows).** Two groups, by what the allow-list's own notes say of each.
  *Seen in an earlier run, so a take the code makes and a mix sometimes misses: keep until the mix is understood.* `HEAP` and `JOBS` on `device_interrupt` (run 47968164690: the trap tail's `heap::service`); `HEAP` on `IODOMAIN_UNMAP` and
  `VMOSTORE` on `IODOMAIN_CREATE` (run 47978350237: 1 take in 21 entries and 6 in 128); `PI` on `VMO_CREATE` (run 47975120325's `ktest` job: 2 takes in 18,801 entries; this run shows `PI` on `PROCESS_MAP` but not on `VMO_CREATE`).
  *Written from the checkpoint list (47959426214) or from reading the code and not seen in any gate run: the first to prune.* `AIA` on `HANDLE_DUPLICATE`, `JOB_KILL`, `OBJECT_SIGNALS`, `PORT_CREATE`, `PROCESS_MAP`, `collector`, `page_fault_full`
  and `IOMMU` on the same paths but the last (the cleanup's arms, 2.3: a test that closes a domain or a vector at the wrong moment); `HEAP` on `IODOMAIN_GRANT_VECTOR`, `IODOMAIN_MAP` and `timer_interrupt`; `JOBS` on `timer_interrupt`
  and on `PAGER_WRITEBACK_BEGIN`; `PI` on `PORT_CREATE`. A row leaves the list in the PR whose change removes the take, so the fix plan decides per ticket; the 21 stale `KSTACK` rows are the exception, because no change is left to make.
- **Kept by design (11 `SLOTGROW`, 11 `SLOTLIST`, 4 `COLLECTOR` rows)**: every creating call that the code lets reach the slot pool's growth and list and the collector's help (`LOCK-ALLOW.md`'s note), whether or not a run reached it.

### 2.5 The call tail's drain, judged against amendment (e)

`iommu::drain` runs on the tail of **any** call or fault whenever `UNFINISHED` or `VECTORS_DUE` is set, and `calls::cow_sync` runs `drain_dying` and `send_notices` there too. In the gate run it was entered
8,480 times (0.05 percent of the 16.8 million call entries), and each entry took on average: `OBJ0` 0.95, `AIA` 0.93, `JOBS` 4.45, `VMOSTORE` 16.5, `FRAME` 1,714, `PALLOC` 227,
`HEAP` 3.7 and **`IOMMU` 1,487** (12.6 million takes: `settle_destructions` and `settle_vectors` poll a hardware fence, and every poll takes the lock).

- **Exception 3 covers only the `IOMMU` lock**, and only for the unit's own work: not `OBJ0`, `JOBS`, `VMOSTORE` or `FRAME`, and not on a call that has nothing to do with a device. Rule 3 of `lock-audit.md` takes `AIA` out of exception 3 on a per-event path as well.
- **Exception 2 is the nearest**: OD312 (2) names "the drain" among the background kernel threads' own state. But it says a creating call may help such a thread "only when short of room". The tail drain is run by every call
  that finds work pending, short of room or not, so it is not that.
- **Exception 4 does not apply**: the callers are not administrative calls; they are whichever call comes next (a `vmo_read`, a `channel_write`).
- **It is rare per call, and a program that uses no device or teardown never sees it** (two atomic loads). But amendment (e)'s rule is about *paths* a program's steady-state work reaches, not rates, and a
  program that closes a device domain makes every other program's next call pay four global locks, with the polling loop under one of them.

**Verdict: goes.** The work is allowed in a background kernel thread (exception 2) or in the administrative calls that begin it (exception 4), and not on the tail of an unrelated call. Where it moves is a design choice with
consequences for the closing call's latency and for what "a domain is destroyed" means when the close returns: `work/Q-TAILDRAIN.md` asks the owner. The same question covers `cow_sync`'s `drain_dying` and
`send_notices` (here `VMOSTORE` 16.5 per entry) and, by 2.3, `cleanup_dead`.

### 2.6 Stays, and the decision-log row

The verdicts that "stay" are all covered by OD312's exceptions as written, except the labels of exception 4 on `AIA` (`interrupt_deliver_here`, `iodomain_grant_vector`, `iodomain_destroy`, `debug_stat`) and `IOMMU`'s
fault-interrupt row, which rest on OD328's reading. **OD329** (proposed) records the verdicts of 2.1 in one row, so that the allow-list's `Allowed by` column has an OD for each.

### 2.7 Findings

1. **The call-tail drain** is on every call, takes four single-instance classes plus `FRAME`, `PALLOC`, `VMOSTORE` and `HEAP`, and has no exception and no item: **`work/Q-TAILDRAIN.md`** (a `kind: decision` item).
2. Gaps in the existing tickets (3.6) are for the fix plan to fold in; none is a new item (OD326 (5): the plan revises the ticket).
3. The `cleanup_dead` tail (2.3) and the settle tails of the device-domain calls are shared work still charged to the current call: giving them a path of their own is a small code change that the owner can ask for
   (the allow-list's note asked LA7 to weigh it for `VMOSTORE` on `IODOMAIN_GRANT_VECTOR`: **yes, it should have the drain's path** for its `settle_*` tail, with the call's own `finish_destroy` left on the call).
4. 21 `KSTACK` rows are stale and can go now (2.4).

## 3. The existing epics checked against the matrix

The four epics are chained by their umbrellas: `ledger-scale` (LGS0, blocked by OSP0 and LA0), then `mem-locks`, `thread-tables`, `ipc-fast`. The allow-list's `to go: <item>` column is the measure of what
each ticket promises (its rows, by class); the matrix says how much each row costs. "Named" means the ticket's text or acceptance names the take.

### 3.1 `ledger-scale` (LGS1 to LGS3): `JOBS`

- **Rows it removes:** LGS3, 92 `JOBS` rows (89 with takes in the run). LGS1 is a model and LGS2 moves the machine-wide state; neither has rows of its own.
- **Named:** every caller of `Jobs::charge`/`credit` (IPC bytes, creation charges, thread and process charges, the page reservation, kernel stacks, page tables), the memory session's `take_tail`, the JOB topic's reads.
  The census matches this: creations (3 to 4.4 per entry), `thread_spawn` (10.4), process lifecycle (22.6 on `process_exit`), user copies (`channel_write` 2.05, `futex_wait` 1.31), faults (0.2 per full fault).
- **Gaps:** (a) the acceptance counts `channel_write`/`channel_read` pairs and creates and closes only; the matrix's biggest `JOBS` costs are on `iodomain_grant_vector` (24.2), `process_exit` (22.6),
  `job_kill` (18.8), `thread_spawn` (10.4): the whole-class deletion removes them, but nothing measures them before IPF4 (or its replacement in the last epic). (b) `JOBS` on `idle` (2.9 million takes in 12 boots)
  is the reclaim and swap passes' charges: LGS2 names the swap slot maps and the pressure cell; the passes' own credits fall under LGS3's "credits are immediate". (c) `JOBS` on `fp_trap` (1.02 per trap) is the FP buffers' kernel-byte
  charge (`arch/riscv64/fp.rs` about lines 792 to 811): named as a "kernel-byte charge", and worth a line in the ticket.

### 3.2 `mem-locks` (MLK1 to MLK4): `FRAME`, `PALLOC`, `VMOSTORE`, `HEAP`, `KSTACK`, `ENTROPY`

- **Rows it removes:** MLK1 73 `FRAME`; MLK2 67 `PALLOC`; MLK3 66 `VMOSTORE` (65 with takes); MLK4 69 `HEAP`, 29 `KSTACK`, 5 `ENTROPY` (3 are boot or self-test rows under OD328).
- **Named and matching:** user copies and faults for `FRAME`; user pages and page-table frames for `PALLOC`; `lookup`, `unpin`, `new_family` and the section's end queue for `VMOSTORE`; `large_alloc`/`large_free`, the two `thread_spawn` takes of `KSTACK` 0 and process creation's entropy.
- **Gaps (each belongs to the ticket named):**
  - **MLK4 or LGS2 (G1): `HEAP` at the end of every memory session.** `heap::at_section_end` and `at_section_end_unledgered` take `HEAP` once per session (`set_promised_in` reads the families' totals); `at_jobs` takes it under every `JOBS` take. LGS2 names
    `at_jobs` and `service`; MLK4 names `large_alloc` and `large_free`; neither names the session's end. The census shows about one `HEAP` take per call on `vmo_read` (1.77), `vmo_write` (1.59), `vmo_create` (1.06), the full fault (1.12), 0.4 on
    `channel_write` and `channel_call`, which fits the session's end better than 64 KiB runs (the sizes the suite uses are not in the census): **open which site, and both tickets must name both.**
  - **MLK4 acceptance (G4):** `ENTROPY` on `process_map` (0.135 per entry, 35,345 takes) is not in the acceptance (process creation only). The per-hart generator covers it by design; add `process_map` to the test.
  - **MLK4 (G3):** `KSTACK` on `page_fault_full` (0.086) and the class's `KASPACE` and `KPT` locks are not named (2.3, open).
  - **MLK2 (G5):** "contiguous and higher-order requests still go to the leaf" leaves `PALLOC` on whatever allocates runs. `vmo_create_dma_in` takes it 59 times per entry, `iodomain_create` 4.3 and `iodomain_map` 0.63; whether these are the contiguous
    requests the ticket leaves, or per-page allocations that the caches cover, the matrix does not say (open). Amendment (e) allows a refill or a drain only, so a request left on the leaf is allowed only on an administrative call: whether a driver's DMA setup is one is the owner's (section 5, Q-b8).
    `vmo_commit` (66 per entry), `process_exit` (85) and `process_unmap` (2.6) are user pages and page tables, and not in doubt.
  - **MLK3:** no gap found; `swap_attach` (162 per entry) and `pager_writeback_begin` (52) are per-family loops that an epoch lookup removes. `VMOSTORE` on `handle_close` (0.38), `page_fault_quiet` (0.038) and `thread_spawn` (1.48) are the section end's queue take and the
    `new_family`/pager-need takes the ticket names.

### 3.3 `thread-tables` (TTB1, TTB2): `TT` and `PI`

- **Rows it removes:** TTB1 166 `TT` rows (the class's two instances); TTB2 39 `PI` rows (37 with takes).
- **Named:** switch, reap, wake, `home_of`, `user_binding`, `bind_user`; the donation graph's edges, PI futexes, `set_priority`, the thread's reserve, register and gone work.
- **Gaps:** (a) **TTB1 (G2): four `TT` takes on every full-path call** (87 of 100 named calls at 1.0 or more; exactly 4.00 on about sixty of them) and 2.4 per `event_signal`, 1.5 per `channel_write`. The ticket removes the
  table's lock whatever the caller, so the takes go with it, but **its acceptance (futex ping-pong) would pass with the four still there** if a per-call lookup stayed on another lock: add a per-call zero check (`object_signals`, `handle_duplicate`).
  The sites of the four are not pinned: `thread::user_binding` through `user::current_pid`, `obs_rec`, `user_name` and the wait path are the candidates (`kernel/src/thread.rs`; the take-site list has 37 `TT` sites).
  (b) The ticket's own text says the fix plan rewrites it with the design from LA6's inventory before it starts: the matrix is that input; the user thread records (`UserState::threads`) are the part that changes it.
  (c) **TTB2:** `PI` on the fence wait (2.3) is named ("the walks' fence of OD284"); `PI` on `thread_yield` (98 takes) is open.

### 3.4 `ipc-fast` (IPF1 to IPF4): no allow-list rows of its own

- **Rows it removes:** none are labelled `to go: IPF*`. IPF1 (`channel_call` in two sections: the census shows `OBJ` 8.7 per call, so "about ten" holds), IPF2 (a port's waiters and limit) and IPF3 (shared futexes) work on per-instance classes (`OBJ`, `PORTQ`, `FUTEX`) that the allow-list does not cover.
- **Gaps:** (a) **IPF3 states "after obj-split there is no `OBJ0`"**; the matrix shows `OBJ0` on `futex_wait` (1.20 per entry), `futex_lock_pi` (2.96), `futex_unlock_pi` (1.00), `futex_requeue` (1.00), `futex_wake` (0.003). The ticket's acceptance is for the SHARED flag only; the private path's `OBJ0` is
  LA6's B7a and the fix plan's. (b) IPF4's matrix test asserts zero takes of every single-instance class: it cannot pass until the fix plan's last epic removes `OBJ0`; OD326 (7) already folds it into that epic. (c) `PORTQ` at 15.0 per `port_wait_many` and 2.0 per `port_queue`,
  and `OBJ` at 11.9 per `port_wait_many`: per-instance classes outside this audit, but IPF2 is where a port's lock count would be cut if the owner wants it.

### 3.5 Summary

| Epic | Rows labelled | Gaps found |
|---|---|---|
| `ledger-scale` | 92 `JOBS` | acceptance too narrow (a), nothing missing from the scope |
| `mem-locks` | 73 `FRAME`, 67 `PALLOC`, 66 `VMOSTORE`, 69 `HEAP`, 29 `KSTACK`, 5 `ENTROPY` | G1 `HEAP` at a session's end, G3 `KSTACK` on faults, G4 `process_map` entropy, G5 contiguous `PALLOC` |
| `thread-tables` | 166 `TT`, 39 `PI` | G2 the four per-call `TT` (acceptance), `PI` on `thread_yield` open |
| `ipc-fast` | none | IPF3's `OBJ0` premise; IPF4 waits for the last epic |

### 3.6 The gaps, numbered

G1 `HEAP` at a session's end (MLK4 or LGS2). G2 `TT` four per full-path call (TTB1 acceptance). G3 `KSTACK` on `page_fault_full` (MLK4). G4 `ENTROPY` on `process_map` (MLK4 acceptance). G5 contiguous `PALLOC` (MLK2). The fix plan revises the ticket
named in each; nothing is filed as a new item (OD326 (5)).

## 4. The `OBJ0` rows by the inventory that owns their path

The ownership is LA0's table (every system call belongs to exactly one inventory); the paths that are not calls are placed by the inventory
sections that name them (LA4: device interrupts and the drain; LA5: faults and the reclaim and swap passes; LA6: the tick, the slow return, FP and other traps; LA3: the collector and boot). 163 paths take
`OBJ0`: 100 named calls, 51 unassigned numbers, and 12 other paths. Within each group the order is by takes, which is the cost the fix plan weighs. **All 163 rows of the allow-list appear below.**
`switch_reap` is the only path with 1,000 or more entries that never takes it.

**Totals by owner.** LA5 memory 11.7 million takes (52 percent, of which `idle`'s passes are 5.6 million and `vmo_read` 2.6 million); LA3 registry and handles 5.5 million (25 percent, `handle_duplicate`, `debug_stat`
and `object_signals` are 5.0 million of it); LA6 lifecycle 1.7 million (7.5 percent, `futex_unlock_pi` 0.56 million and the slow return 0.17 million); LA4 devices 1.6 million (7.2 percent, `device_interrupt` 1.46 million);
the twenty hot-path calls 1.8 million (8.1 percent: `handle_close` 0.92 million, `object_wait` 0.57 million).

#### The hot-path calls (LA0's owner "none"; their fall-backs to the full path are LA3's)

1 808 435 takes, 8.1 percent of the matrix's 22 406 264.

| Path | Entries | `OBJ0` takes | Per entry | Share of all `OBJ0` takes |
|---|---:|---:|---:|---:|
| `HANDLE_CLOSE` | 1 410 179 | 918 937 | 0.65 | 4.10% |
| `OBJECT_WAIT` | 1 072 603 | 572 982 | 0.53 | 2.56% |
| `EVENT_CREATE` | 769 499 | 166 247 | 0.22 | 0.74% |
| `VMO_CREATE` | 177 183 | 49 863 | 0.28 | 0.22% |
| `PORT_WAIT_MANY` | 110 798 | 42 636 | 0.38 | 0.19% |
| `CHANNEL_CALL` | 38 658 | 20 527 | 0.53 | 0.09% |
| `CHANNEL_CREATE` | 159 100 | 8 600 | 0.054 | 0.04% |
| `PORT_CREATE` | 53 953 | 7 351 | 0.14 | 0.03% |
| `CHANNEL_READ` | 1 712 963 | 6 450 | 0.004 | 0.03% |
| `SOCKET_WRITE` | 70 255 | 5 526 | 0.079 | 0.02% |
| `TIMER_SET` | 12 960 | 3 744 | 0.29 | 0.02% |
| `CHANNEL_WRITE` | 443 132 | 3 694 | 0.008 | 0.02% |
| `FUTEX_WAKE` | 258 026 | 852 | 0.003 | 0.00% |
| `THREAD_YIELD` | 2 297 272 | 370 | 0.0002 | 0.00% |
| `TIMER_CREATE` | 48 882 | 264 | 0.005 | 0.00% |
| `PORT_QUEUE` | 14 864 | 200 | 0.013 | 0.00% |
| `EVENT_SIGNAL` | 53 703 | 120 | 0.002 | 0.00% |
| `CHANNEL_READ_TXID` | 664 | 32 | 0.048 | 0.00% |
| `SOCKET_READ` | 118 313 | 32 | 0.0003 | 0.00% |
| `SOCKET_SHUTDOWN` | 268 | 8 | 0.030 | 0.00% |

#### LA3: the registry and handles

5 534 184 takes, 24.7 percent of the matrix's 22 406 264.

| Path | Entries | `OBJ0` takes | Per entry | Share of all `OBJ0` takes |
|---|---:|---:|---:|---:|
| `HANDLE_DUPLICATE` | 1 870 877 | 2 045 347 | 1.09 | 9.13% |
| `DEBUG_STAT` | 1 558 960 | 1 562 486 | 1.00 | 6.97% |
| `OBJECT_SIGNALS` | 1 414 251 | 1 414 269 | 1.00 | 6.31% |
| `boot` (group G, boot and test sites) | 0 | 253 290 | n/a (not a call) | 1.13% |
| `collector` (background; group D) | 12 | 77 649 | 6 471 per boot | 0.35% |
| `PORT_BIND` | 65 721 | 67 596 | 1.03 | 0.30% |
| `OBJECT_GET_INFO` | 49 922 | 50 172 | 1.01 | 0.22% |
| `SOCKET_CREATE` | 23 391 | 27 648 | 1.18 | 0.12% |
| `DEBUG_WRITE` | 12 087 | 15 515 | 1.28 | 0.07% |
| `PORT_UNBIND` | 13 151 | 13 376 | 1.02 | 0.06% |
| `HANDLE_REPLACE` | 2 615 | 2 633 | 1.01 | 0.01% |
| `OBJECT_SET_NAME` | 2 410 | 2 410 | 1.00 | 0.01% |
| `PORT_REARM` | 873 | 873 | 1.00 | 0.00% |
| `TIMER_CANCEL` | 544 | 544 | 1.00 | 0.00% |
| `TIMER_TAKE` | 208 | 208 | 1.00 | 0.00% |
| `MEMORY_PRESSURE_CREATE` | 136 | 168 | 1.24 | 0.00% |

#### LA4: devices

1 619 679 takes, 7.2 percent of the matrix's 22 406 264.

| Path | Entries | `OBJ0` takes | Per entry | Share of all `OBJ0` takes |
|---|---:|---:|---:|---:|
| `device_interrupt` (trap; S2 and S3) | 1 014 754 | 1 457 544 | 1.44 | 6.51% |
| `INTERRUPT_ACK` | 69 344 | 97 516 | 1.41 | 0.44% |
| `IODOMAIN_GRANT_VECTOR` | 1 399 | 22 822 | 16.3 | 0.10% |
| `VMO_CREATE_DMA_IN` | 4 489 | 9 348 | 2.08 | 0.04% |
| `call_tail_drain` (iommu::drain; LA5 owns the cow_sync part) | 8 480 | 8 032 | 0.95 | 0.04% |
| `VMO_CREATE_PHYSICAL` | 6 287 | 7 076 | 1.13 | 0.03% |
| `IODOMAIN_FAULT_READ` | 4 565 | 4 565 | 1.00 | 0.02% |
| `IODOMAIN_CREATE` | 1 003 | 2 968 | 2.96 | 0.01% |
| `IODOMAIN_MAP` | 2 700 | 2 700 | 1.00 | 0.01% |
| `IODOMAIN_DESTROY` | 688 | 2 467 | 3.59 | 0.01% |
| `INTERRUPT_CREATE` | 1 970 | 1 970 | 1.00 | 0.01% |
| `RESOURCE_DTB` | 1 232 | 1 488 | 1.21 | 0.01% |
| `IODOMAIN_UNMAP` | 1 037 | 1 037 | 1.00 | 0.00% |
| `INTERRUPT_DELIVER_HERE` | 79 | 146 | 1.85 | 0.00% |

#### LA5: memory

11 744 243 takes, 52.4 percent of the matrix's 22 406 264.

| Path | Entries | `OBJ0` takes | Per entry | Share of all `OBJ0` takes |
|---|---:|---:|---:|---:|
| `idle` (background: the idle loop's reclaim and swap passes (M33); LA6 owns hart_idle_step) | 12 | 5 576 660 | 464 722 per boot | 24.89% |
| `VMO_READ` | 462 565 | 2 643 286 | 5.71 | 11.80% |
| `VMO_WRITE` | 500 004 | 1 133 561 | 2.27 | 5.06% |
| `SWAP_DONE` | 425 752 | 990 696 | 2.33 | 4.42% |
| `PROCESS_MAP` | 261 300 | 535 221 | 2.05 | 2.39% |
| `PROCESS_UNMAP` | 49 457 | 166 604 | 3.37 | 0.74% |
| `page_fault_full` (faults) | 138 151 | 158 325 | 1.15 | 0.71% |
| `VMO_DECOMMIT` | 19 799 | 157 608 | 7.96 | 0.70% |
| `PROCESS_MAP_INFO` | 38 991 | 116 797 | 3.00 | 0.52% |
| `PROCESS_CLONE_REGION` | 11 814 | 86 732 | 7.34 | 0.39% |
| `PAGER_SUPPLY` | 10 848 | 73 752 | 6.80 | 0.33% |
| `VMO_COMMIT` | 31 236 | 31 532 | 1.01 | 0.14% |
| `VMO_CREATE_CHILD` | 9 634 | 29 634 | 3.08 | 0.13% |
| `VMO_SET_SIZE` | 6 651 | 15 243 | 2.29 | 0.07% |
| `page_fault_quiet` (faults) | 1 244 148 | 13 600 | 0.011 | 0.06% |
| `PAGER_WRITEBACK_BEGIN` | 415 | 6 730 | 16.2 | 0.03% |
| `PROCESS_PROTECT` | 1 364 | 4 884 | 3.58 | 0.02% |
| `PAGER_CREATE` | 783 | 868 | 1.11 | 0.00% |
| `PAGER_QUERY_DIRTY` | 649 | 649 | 1.00 | 0.00% |
| `PAGER_CREATE_VMO` | 552 | 624 | 1.13 | 0.00% |
| `PAGER_WRITEBACK_DONE` | 407 | 407 | 1.00 | 0.00% |
| `PROCESS_SYNC_ICACHE` | 272 | 272 | 1.00 | 0.00% |
| `PAGER_FAIL` | 64 | 168 | 2.62 | 0.00% |
| `SWAP_ATTACH` | 151 | 151 | 1.00 | 0.00% |
| `RESOURCE_SWAP` | 143 | 144 | 1.01 | 0.00% |
| `JOB_SET_NONPAGED` | 95 | 95 | 1.00 | 0.00% |

#### LA6: lifecycle, threads, futexes and the trap paths

1 685 656 takes, 7.5 percent of the matrix's 22 406 264.

| Path | Entries | `OBJ0` takes | Per entry | Share of all `OBJ0` takes |
|---|---:|---:|---:|---:|
| `FUTEX_UNLOCK_PI` | 562 502 | 562 518 | 1.00 | 2.51% |
| `fp_trap` (trap; F7, the FP bookkeeping) | 108 374 | 217 562 | 2.01 | 0.97% |
| `THREAD_SPAWN` | 135 063 | 172 371 | 1.28 | 0.77% |
| `return_tail` (trap; F1, the slow return) | 301 125 | 169 195 | 0.56 | 0.76% |
| `THREAD_EXIT` | 123 093 | 125 403 | 1.02 | 0.56% |
| `PROCESS_KILL` | 14 525 | 113 285 | 7.80 | 0.51% |
| `JOB_KILL` | 5 012 | 105 749 | 21.1 | 0.47% |
| `FUTEX_WAIT` | 59 561 | 71 533 | 1.20 | 0.32% |
| `PROCESS_CREATE` | 51 485 | 57 356 | 1.11 | 0.26% |
| `JOB_CREATE` | 23 400 | 23 769 | 1.02 | 0.11% |
| `PROCESS_SELF` | 17 774 | 22 213 | 1.25 | 0.10% |
| `PROCESS_EXIT` | 1 938 | 16 443 | 8.48 | 0.07% |
| `FUTEX_LOCK_PI` | 3 667 | 10 839 | 2.96 | 0.05% |
| `PROCESS_START` | 7 981 | 7 981 | 1.00 | 0.04% |
| `PROCESS_CLONE_HANDLES` | 1 859 | 1 859 | 1.00 | 0.01% |
| `JOB_SET_LIMITS` | 1 005 | 1 005 | 1.00 | 0.00% |
| `PROCESS_EXCEPTION_CHANNEL` | 904 | 904 | 1.00 | 0.00% |
| `HART_SET_ONLINE` | 220 | 811 | 3.69 | 0.00% |
| `FUTEX_REQUEUE` | 806 | 806 | 1.00 | 0.00% |
| `THREAD_RESUME` | 481 | 536 | 1.11 | 0.00% |
| `THREAD_SET_SCHED` | 453 | 512 | 1.13 | 0.00% |
| `HART_INFO` | 437 | 437 | 1.00 | 0.00% |
| `PROCESS_RESUME` | 157 | 431 | 2.75 | 0.00% |
| `JOB_EXCEPTION_CHANNEL` | 288 | 288 | 1.00 | 0.00% |
| `THREAD_SUSPEND` | 160 | 280 | 1.75 | 0.00% |
| `PROCESS_SUSPEND` | 252 | 268 | 1.06 | 0.00% |
| `EXCEPTION_RESUME` | 112 | 264 | 2.36 | 0.00% |
| `THREAD_READ_STATE` | 288 | 264 | 0.92 | 0.00% |
| `THREAD_WRITE_STATE` | 192 | 231 | 1.20 | 0.00% |
| `JOB_SET_SCHED` | 171 | 171 | 1.00 | 0.00% |
| `THREAD_INTERRUPT` | 128 | 128 | 1.00 | 0.00% |
| `timer_interrupt` (trap; E1 and E2) | 488 518 | 124 | 0.0003 | 0.00% |
| `SYSTEM_SET_PLACEMENT` | 56 | 56 | 1.00 | 0.00% |
| `SYSTEM_SUSPEND` | 40 | 40 | 1.00 | 0.00% |
| `other_exception` (trap; F4) | 24 | 24 | 1.00 | 0.00% |

#### Unowned paths

14 067 takes, 0.1 percent of the matrix's 22 406 264.

| Path | Entries | `OBJ0` takes | Per entry | Share of all `OBJ0` takes |
|---|---:|---:|---:|---:|
| `other_kernel_thread` (the self-tests' own kernel threads; LA3 open question O1) | 5 342 | 10 827 | 2.03 | 0.05% |
| `SYSCALL_n` (51 unassigned numbers the suite probes; each path is one number) | 3 240 | 3 240 | 1.00 | 0.01% |

### 4.1 Cross-check against LA3 to LA6

Only the claims named below were compared with the census; the inventories were not re-read line by line.

- **Matches.** LA5: `process_map` takes `OBJ0` twice (2.05), `process_unmap` and `process_protect` at least three times (3.37, 3.58), the full fault holds it for its whole length (1.15 per full fault), and the quiet fault takes
  it only for a fault that logged a copy (0.011 per quiet fault: 13,600 takes in 1.24 million faults, a hot path for a SNAPSHOT workload and rare in this mix). LA4: a device interrupt takes it once per MSI notice or IOMMU fault (1.44 per
  `device_interrupt`) and a wired `interrupt_ack` once in `object_call` and more in the re-enable (1.41); `resource_dtb` and `iodomain_*` are rare (0.05 percent of all call entries together). LA6: the tick's two sections are rare (124 takes in
  488,518 timer interrupts), `exception_resume` and the teardown calls take it several times (2.36, 7.8 on `process_kill`, 21.1 on `job_kill`).
- **A path called rare that the census shows frequent.** LA3's O5 says it does not know how often the hot calls fall back; the answer in this mix: `handle_close` 0.65 per entry (65 percent of closes reach the full path), `object_wait` 0.53 and `channel_call` 0.53 (the
  blocking path's `bkl::ensure`), `port_wait_many` 0.38, `timer_set` 0.29, `vmo_create` 0.28, `event_create` 0.22, `port_create` 0.14, `socket_write` 0.08. A candidate that rests on "not hot" for `handle_close`'s fall-back (A2, B1) does not hold in this mix.
  LA6's Q9 (is the SHARED futex or a non-quiet return hot?): `futex_wait` 1.20 and `return_tail` 0.56 per entry, so B1 to B5 are hot here.
- **The reverse (called frequent, rare here).** None found among the claims compared.
- **Two inventories name one site.** `thread.rs:wait_deadline_registered` is LA3's B5 and LA6's B7b (and LA5's waits reach it through `wait_deadline_private`): one design covers it, and the four totals count it more than once.
- **Not covered by any inventory.** `idle` (5.6 million takes, 25 percent of `OBJ0`'s) is LA5's M33 and LA6's `hart_idle_step`, background work under exception 2 by its own state and under `OBJ0` by its lock: it goes with `OBJ0`. `boot` (1.1 percent),
  `other_kernel_thread` (LA3's O1) and the 51 unassigned numbers (an error path that takes `OBJ0` once and `TT` four times) are the fix plan's to sweep.

## 5. The open questions of the four inventories

36 questions: LA3 8 (O1 to O8), LA4 7 (numbered 1 to 7 in its section 6), LA5 11 (O1 to O11), LA6 10 (Q1 to Q10). Two groups. The names `LA3 O1`, `LA4 Q5`, `LA5 O3`, `LA6 Q9` are the inventories' own.

### 5.1 (a) Answerable from the code or the census

**Answered here (13).**

| Question | Answer |
|---|---|
| LA3 O1: who owns the boot, test and diagnostic sites G1 to G12 and the self-tests | LA0's table assigns calls only. By the census they are not steady state: `boot` 253,290 takes (1.1 percent of `OBJ0`'s), `other_kernel_thread` 10,827 (0.05 percent). They stay LA3's group G; the fix plan sweeps them when `OBJ0` goes. |
| LA3 O5: how often do `handle_close`'s fall-back, the section-end reads and the collector run | Section 4.1: `handle_close` falls back on 65 percent of entries in this mix; the rest of the table is there. The section-end reads (`CLEANUP_HINT`) are per call by LA3's own tables; the collector's `OBJ0` is 6,471 takes per boot. |
| LA3 O6: whose is `wait_deadline_registered`'s `bkl::ensure` (B5) | Both LA3's (B5) and LA6's (B7b), and LA5's waits reach it. It is one site and one design: the wait protocol. Counted once by the fix plan. |
| LA4 Q6: does exception 3 stand for `AIA` on the device-interrupt path | **No**, by rule 3 of `docs/prompts/lock-audit.md` (the owner's lesson of 2026-12-07: a one-instance lock on a per-event path goes back although a "lock per hardware unit" seems to allow it). The census: 3.16 `AIA` takes per device interrupt, 94 percent of the class. The choice that remains (writers' lock only, or one lock held shorter) is the fix plan's design (LA4 5a). |
| LA5 O5: does LA4's record cover `Session::open_cell` assuming `OBJ0` serialises the DMA-page calls (P12) | **No**: `open_cell` and the DMA-page pair are not in LA4's record (searched). It goes to the fix plan's device epic as a two-step pair to add. |
| LA5 O6: does `channel_write_in` to a pager's request channel take `PORTQ` and other locks inside the channel's `OBJ` | `channel_write` takes `PORTQ` 0.23 times per entry (a port bound on the peer) and `OBJ` 7.7; the call under `pager_flush`'s holds (M22, M27, M35, M39) was not traced. Partly answered. |
| LA5 O9: the order of `PI` against `VMO` (H7a lends under a family's lock) | `VMO` (5) comes before `JOBS` (6) and `PI` (7) in the order of 3.3 (the order line of the spec, as amended), so taking `PI` under a family's lock is allowed today. TTB2's per-thread locks keep `PI`'s place; the ticket must say where the thread locks sit against `VMO`. |
| LA5 O10: does LA6 cover `trap_handler_inner`'s last branch | **Yes**: LA6's F4 (`arch/riscv64/trap.rs:trap_handler_inner`, the final `else`). |
| LA5 O11: is the `LARGE` `vmo_create` fall-back in LA3's record | **Yes**: LA3's group B (the hot calls' fall-backs) names the LARGE and physical `vmo_create`, and its note on `collector::triggers` places the LARGE block in LA6's sections. |
| LA6 Q2: `UserState::line` has no writer, `Process::start_sp` no reader | **Both look dead.** `line` is read once (`lifecycle.rs`, taken and printed at teardown) and written nowhere (the other `line.push` hit is a local in `trap.rs`); `start_sp` is written (`ksys/src/thread.rs`, the loader, `create.rs`) and read nowhere. Deleting them is a tidy for the fix plan. |
| LA6 Q8: are `thread::wait_until` and `Kernel::queues`, `new_queue` dead | **Test-only.** Their callers outside `thread.rs` are all in `kernel/src/sched_tests.rs`; the field's other users are `wait_until`, `wake_one`, `wake_all` in `thread.rs`. Candidates for `#[cfg(test)]` or deletion. |
| LA6 Q9: is a SHARED futex or a non-quiet return steady state | In this mix, yes: `futex_wait` 1.20 and `return_tail` 0.56 takes of `OBJ0` per entry. Whether a real program's returns are non-quiet the suite cannot say. |
| LA6 Q10: should `futex_lock_pi`'s owner-liveness read be the thread table's | Yes by TTB1's design (the table's record is the thread's liveness); confirm it in the rewritten TTB1. |

**Answerable from the code, not answered here (13).** Each needs a reading or a model that this record's scope (the census) does not include:
LA3 O2 (can a hot creation's refusal set `Registry::short` first), O4 (the order of the `TRACKED` lock against the slot's `OBJ`), O7 (does `epoch_safe_point` need a registry field), O8 (does the kernel's own handle table need epoch-published slot cells);
LA4 Q1 (is the file's atomic protocol enough: a loom model is the way), Q2 (what `hart_change` still needs `OBJ0` for), Q4 (is re-read-and-mask enough for `aim_and_unmask`: the AIA's own documentation), Q7 (may the IOMMU fault-queue source move hart while a handler runs);
LA5 O2 (what keeps a thread from being preempted in `reclaim_drop` without `OBJ0`: three options in the inventory), O3 (can `exit_code` and `killed` be read from the attention word), O4 (the lock class of the kernel's own handle table `ktable`), O7 (the swap id's width);
LA6 Q7 (which lock holds a thread's pin against `hart_set_online`).

### 5.2 (b) Only the owner can answer (intent, limits, which calls are administrative)

Each is one sentence with the options. "Q-b8" and "Q-b9" are new, raised by this record; the others are the inventories'.

- **Q-b1 (LA6 Q1).** Which of LA6's 31 calls are administrative under exception 4: (i) OD312's list only (hart online, suspend, resource minting, placement: `hart_set_online`, `hart_info`, `system_suspend`, `system_set_placement`); (ii) also the supervisor's calls (`process_create`/`_start`/`_kill`, `job_*`) but not `thread_spawn`, `thread_exit`, `futex_*` and `exception_resume`; (iii) also the debugger's (`thread_suspend`/`_resume`/`_read_state`/`_write_state`).
- **Q-b2 (LA4 Q5).** Are `iodomain_map` and `iodomain_unmap` (a driver's start and stop, with a take of `IOMMU` per fence poll) administrative, and does a device fault count as steady state: (i) administrative, `IOMMU` stays as is; (ii) not administrative, polls must not take the lock per poll; and for faults (i) steady state, (ii) not.
- **Q-b3 (LA4 Q3).** Is "a vector is placed once, a failed placement is not retried" the intent: (i) yes, keep; (ii) retry the placement at the next wait.
- **Q-b4 (LA5 O1).** Is a lock per pager (or swap area) acceptable when the system has one file-server pager and one swap area, so that every page miss and every swap I/O takes the same instance: (i) yes, a pager's miss is background work of the pager (exception 2); (ii) no, a page miss is steady state and the pager's state needs a design without one instance.
- **Q-b5 (LA6 Q3).** May the lock order of SCHED-SMP-SPEC 3.3 gain a class for a process record's body (a spec amendment, which an agent may not write): (i) reuse `HT` or `AS`; (ii) a new class named in an amendment.
- **Q-b6 (LA6 Q4).** Where does the per-thread record lock sit in the order (and what records a detached thread's SUSPENDED signal, whose object is `None`): (i) after the process's lock and before `OBJ`; (ii) after `OBJ`; (iii) as TTB1 chooses, with an amendment.
- **Q-b7 (LA6 Q5).** Are the process and thread backstops hard limits (P1, P4), or may they be exceeded by at most the number of harts: (i) hard (a lock or a CAS loop on the count); (ii) soft by the number of harts (an atomic add and a check).
- **Q-b8 (new).** Is a driver's DMA setup (`vmo_create_dma_in` at 59 `PALLOC` takes per entry, `iodomain_create`) an administrative call, so that the contiguous requests MLK2 leaves on the leaf are allowed there: (i) yes; (ii) no, they go through a cache too.
- **Q-b9 (new).** Are `debug_write` (`UART` 0.99 per call) and `debug_stat` (one `OBJ0` and four `TT` per call, 1.56 million in the suite) administrative: (i) yes, exception 4, so `UART` stays as it is; (ii) no, the console path gets a per-hart buffer.
- **Q-b10 (LA6 Q6).** May SUSPENDED rise for a thread blocked in a call that is woken without `OBJ0` before it stops: (i) yes, with a bounded lag that the invariant says; (ii) no, strict.
- **Q-b11 (LA3 O3).** Must `object_get_info`'s PROCESS and THREAD topics be exact, or is a torn CPU-time sum (a thread ending between the live list and the object's ended total) acceptable: (i) exact; (ii) torn and documented.
- **Q-b12 (LA5 O8).** Is a `vmo_write` through a handle whose last copy was closed meanwhile, to a VMO a region still holds, to succeed (as the code does) or be refused: (i) succeed; (ii) refuse.

**Decision item filed for a finding:** `Q-TAILDRAIN` (2.5, 2.7): where the deferred device-domain and teardown work runs, since the call tail may not.

**Not owner questions, and not filed:** the rows of 2.4 (the planner's), the gaps G1 to G5 (the tickets', in the fix plan), the dead fields and test-only functions of 5.1.
