---
id: KLIM0
kind: slice
title: "The kernel-limits epic (umbrella): no fixed counts where a quota or the machine decides"
area: kernel
horizon: long
complexity: H
change_risk: H
epic: kernel-limits
blocked_by: []
refs: [OD406, OD407, OD192, OD388, OD399, KERNEL-V1-SPEC, SCHED-SMP-SPEC, S4-SPEC, S7-SPEC, NET-DESIGN, FZ1]
---

**Purpose.** This epic carries out the owner's limits policy (OD406): limits are memory quotas, not counts. A system-wide ceiling is
derived from RAM at boot or does not exist. A fixed figure stays only as hardware, a wire or ABI format, or a bound on one call's
work (KW1), and then it is Linux's figure. OD407 records this epic's design decisions.

The epic removes the kernel's toy counts:
- 256 jobs;
- 256 CPU-clock timers in the whole system;
- the 2^20 process and VMO-family tags;
- 16,384 regions per address space;
- 8 swap areas of 16 GiB;
- 4 MiB programs, 256 boot-image entries and 256 KiB stacks;
- 65,536 cloned handle slots;
- 128 messages per channel end and 64 handles per message;
- the 128-process dying table that panics.

It also gives user code one reading of the machine (KLIM9). The quota-defaults, net-limits and io-limits epics read the machine
through it.

**Order of the epics** (the lead's ruling):
- kernel-limits goes first, and KLIM8 goes first within it (`horizon: near`): it is a kernel panic today.
- libc-limits: LLIM1 and LLIM2 may start at once; LLIM3 waits for KLIM6, and LLIM4 for KLIM4 and KLIM5.
- quota-defaults starts after KLIM9 and LLIM1.
- io-limits and net-limits start after KLIM9. Their tickets that need nothing from the kernel may start earlier; each umbrella names them.

So KLIM9 comes early here, right after KLIM8. The engineer prompt is `docs/prompts/engineer.md`, with no addendum.

## The children, in order

| # | Item | What | Size (lines of diff) | Review | Blocked by |
|---|---|---|---|---|---|
| 1 | KLIM8 | Dying-process records indexed by the address-space cell, sized from the process backstop (fixes a panic) | 200-350 | default | none |
| 2 | KLIM9 | The MACHINE info topic (RAM, commit limit and room, harts) and the JOB topic's page limit in force, room and depth | 200-300 | default | none |
| 3 | KLIM3 | Widths and directories sized from RAM: family-tag split, CPU-clock 22 bits, 2^22 processes, 65,530 regions, object cells | 500-800 | default | none |
| 4 | KLIM1 | The job table grows: chunked slots, a child list, the collector's unlink, depth 16 | 1,600-2,400 | **Fable**; census | KLIM9 (the JOB topic's `depth` word) |
| 5 | KLIM2 | CPU-clock timers indexed by subject and deadline, charged per timer, no system cap | 700-1,000 | **Fable**; census | none |
| 6 | KLIM5 | `process_clone_handles` in slices of 256, no `CLONE_HANDLE_SLOTS` | 600-900 | **Fable**; census | none |
| 7 | KLIM7 | 32 swap areas of up to 2^34 slots, a summarised bitmap, the map charged | 500-800 | **Fable**; census | none |
| 8 | KLIM6 | Channel capacity per end (`channel_set_capacity`, CHANNEL topic), the queue in an `FMap` with a txid index, 253 handles | 1,100-1,600 | **Fable**; census | KLIM9 (the topic number) |
| 9 | KLIM4 | Images streamed from their VMO, the ELF header-table rule, no boot-image entry cap, an 8 MiB grow-down main stack, no `MAX_STACK` | 1,000-1,500 | **Fable**; census | none |

Bundling:
- KLIM8, KLIM9 and KLIM3 may share one PR: each takes a default review, each is small, and none changes a lock.
- Every Fable slice keeps its own PR.
- The tickets do not depend on each other's code, so the order above is a merge order, not a blocking chain. Two orders are fixed: KLIM9 before KLIM6, because the MACHINE topic is number 7 and the CHANNEL topic number 8; and KLIM9 before
  KLIM1, because KLIM1's suite test reads KLIM9's `depth` word.

**Checkpoint smoke by hand after KLIM1** (`gh workflow run ci.yml --ref epic/kernel-limits`): KLIM1 changes the job tree that every
boot exercises. A second checkpoint runs after KLIM4, which changes the page-fault path.

## How each is checked (TESTING rule 8)

| Item | Host | Suite | QEMU only |
|---|---|---|---|
| KLIM8 | none | `killing_a_job_of_200_processes_tears_them_all_down` | the epic gate |
| KLIM9 | `pages_in_force`/`pages_room` against a recomputation; `info_calls` for both topics | `the_machine_topic_reads_ram_and_the_commit`, `a_job_without_a_page_limit_reads_the_machines_commit` | none |
| KLIM3 | famtab split, `for_ram` at 8 TiB, regions to 65,530 with a 40,000 job limit, objcells above 2^26 | existing region and job tests follow the constants | none |
| KLIM1 | `job_table_grows.rs` (10,000 jobs, the 17th level refused, reuse after unlink, walk budget); loom and shuttle walk against unlink, control `fault-job-unlink-early` | `a_job_tree_of_thousands_is_made_and_freed`, `job_create_past_depth_16_is_no_memory` | checkpoint smoke |
| KLIM2 | 10,000 timers; expiry work against timer count; `scan_all` bound | `cpu_timers_are_limited_by_the_jobs_memory` | none |
| KLIM5 | 200,000-slot clone; quota taken whole; start during a clone; scripted source changes | `process_clone_handles_takes_windows_in_slices`, a fork with 100,000 handles | none |
| KLIM7 | 32 areas; claim bound at 2^30 slots; uses at 2^24; loom with control `fault-swap-summary-before-leaf` | `swap_attach` arguments, 32 areas | none |
| KLIM6 | capacity; WRITABLE at a small capacity; too big; 10,000 small messages; txid lookup bound; 253 handles | `channel_set_capacity` arguments and charge, the CHANNEL topic | none |
| KLIM4 | header table 1,170; 1 GiB bss; 1 GiB PIE span; large note; boot image of 5,000 entries | 64 MiB data segment; the stack grows to 8 MiB; growth past the quota; 128 MiB thread stack | checkpoint smoke |

Engineers' CI only builds (OD405). Each acceptance check's host test is run once by its engineer, targeted, and the epic gate runs
them all.

## Done

- Every child is merged into `epic/kernel-limits` with its review, and both checkpoint smokes are green.
- The epic's pull request into `main` passes the epic gate.
- The following grep over `abi kcore ksys kernel klock rt proto libc init` finds nothing:
  `grep -rn "MAX_JOBS\|MAX_CPU_TIMERS\|CLONE_HANDLE_SLOTS\|MAX_QUEUED_MSGS\|MAX_QUEUED_BYTES\|MAX_IMAGE\b\|MAX_MAPPED\|MAX_STACK\b\|DYING\b"`.
- The manager then closes the children and this item, and removes KLIM0 from FZ1's `blocked_by`.
