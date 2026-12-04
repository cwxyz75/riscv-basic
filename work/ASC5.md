---
id: ASC5
kind: slice
title: "as-scale 5: the lift: AsLocks::all, Scratch and AS_HELD_MOST gone; at most two AS locks; the process backstop RAM / 1 MiB; the O(processes) fixes (T335 slice F)"
area: kernel
horizon: near
complexity: H
change_risk: H
epic: as-scale
blocked_by: [ASC4]
refs: [T335, OD275, AS1, K5, F5, COW1, AS2, KW1, T328, SCHED-SMP-SPEC, KERNEL-V1-SPEC, docs/prompts/sync-scale.md]
---

**What.** T335 section 3 (6) and section 5 row F.
- Delete `AsLocks::all`, `Scratch`, `reserve_scratch` and `AS_HELD_MOST`. `klock::Class::As` gets `most_at_once() == 2`, and
  `MAX_HELD` is computed over `Class::ALL`.
- The backstop is RAM / 1 MiB, at most 2^20, with `MAX_PROCESSES` as a floor.
- The O(processes) fixes of section 3 (6):
  - a system thread counter kept with `threads_alive`, replacing `total_threads`'s sum;
  - a per-job index of its processes for `job_kill_next` and the exception reach;
  - `forget_hart` sliced or bounded;
  - a CPU-clock table that grows, so no process silently gets no clock past 1024.
- The suite's sizes follow (`(16, 192)`), and so do `kcore/tests/backstops.rs` and every comment naming T214.
- In place in the same PR: INVARIANTS AS1, K5, F5, COW1, AS2 and KW1's work classes, and SYSCALLS.md (the backstop text, which
  also names the kernel-stack window's 32768-thread ceiling as a separate bound).

**Acceptance, written first** (T335 section 4):
- check 1: the order test, with its mutation check;
- check 4: the suite's `many_processes_and_the_calls_that_once_locked_every_space`, which fails today at the 65th process;
- check 5: the `idle_processes` and `mappers` rows of the T192 cost-growth harness;
- check 6: the `fault-as-take-all` negative-control feature (tier 2, standing; not run here).

**Review.** **Fable**, in this PR. **PR.** One PR into `epic/as-scale`. The epic gate on the epic's pull request into `main` runs
`os-ktest-big`, which is check 4 at 3000 processes.
