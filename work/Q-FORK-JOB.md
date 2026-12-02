---
id: Q-FORK-JOB
kind: decision
title: A program the launcher starts cannot fork: its job has one process (S4-SPEC 4.5b)
area: libc
horizon: long
epic: posix-memory
refs: [S11-FORK, OD245, COW2, OD118]
---

Found building S11-FORK (PR 2, the C library's `fork`). `fork` works (the suite's `fork_*` tests and `open_posix_fork_cases_match_the_host` run it in
jobs with room), but **every program the launcher starts runs in a job of its own with `PROGRAM_PROCESSES = 1`** (`init/src/bin/launcher.rs`; S4-SPEC
4.5b: "one process, 128 threads ... no sub-jobs"; `probe`'s `spawn` line and `bomb` show `process_create` refused for it). A fork child is in its parent's
job (COW2: a SNAPSHOT is charged to the source's job, the child's pages are the parent's job's), so `process_create` answers QUOTA and `fork` is `EAGAIN`
in every program started from the shell: `busybox hush -c 'kilo ...'` was the first to show it (hush forks once the build is an MMU one).

What it blocks (the acceptance of S11-FORK that needs a launcher program to fork, which the plan did not see): **BusyBox `ash` as `sh`, and the shell test's
hush and ash scripts run as MMU builds** (the ready change: in `scripts/busybox_configure.sh` drop `NOMMU` from the options, add `ASH`, `ASH_ECHO`,
`ASH_PRINTF`, `ASH_TEST`, `ASH_GETOPTS`, `ASH_CMDCMD`, `ASH_ALIAS` to the features and `ASH` to the applets, set `CONFIG_SH_IS_ASH=y`, run the script; the build links
with the C library as it is now; the shell test then runs the `hush_scripts` and `heredocs` lists a second time with `busybox sh -c`), and every ported program that forks.
Today the NOMMU build stays (hush by vfork and a spawn through the shell, OD118), so nothing that worked is lost.

Options (the owner's, since 4.5b is a spec and a program's process allowance is a security property):

1. **Raise the constant for every program** (say 16; the job's memory, thread and object limits still bound them, and the job ends with its programs). Simple;
   a program can then run 16 processes, a fork bomb stops at 16 as Linux's `RLIMIT_NPROC` does. 4.5b is amended (`probe` and `bomb` change their lines).
2. **An allowance the profile grants** (like the spawn grant, OD118: `programs: [(name, Grant)]` gets a `processes: n`), carried to the launcher with the
   start request; the default stays 1, so a program that was not granted keeps the property 4.5b states. More plumbing (profile, shell request, launcher),
   the finest control; `busybox` and the ported shells are granted.
3. **A child of a fork is charged to a job of its own** (the launcher gives each program a job with room for a few sub-jobs): needs a kernel change, since COW2
   makes a SNAPSHOT pay in the source's job.

Recommendation: 2 (it keeps 4.5b's default and is the shape of the existing spawn grant); 1 if the owner prefers one number. Then S11-FORK's remaining
part is the ash build above and the shell test's `sh` runs (and `ctest pts fork` can move into the shell test if wanted).

Source: S11-FORK, PR 2.
