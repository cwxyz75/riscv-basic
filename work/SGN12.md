---
id: SGN12
kind: slice
title: "The Open POSIX signal and timer groups run as the oracle, and the old signal items close"
area: signals
horizon: long
complexity: M
change_risk: L
epic: signals
blocked_by: [SGN5, SGN8, SGN9, SGN11, WN8]
refs: [SGN0, SIG2, SIG3, SIG4, S11-PROCSRV, T137, T149, TEST-TOOLS]
---

## The change

1. `scripts/posix_tests.py` gains `pts.signals.list`: the suite's signal, `sigaction`, `sigprocmask`, `sigpending`, `sigsuspend`, `sigwait`, `sigqueue`, `sigaltstack`, `killpg`, `kill`, `pthread_kill`, `pthread_sigmask`, `alarm`, `timer_*` and `clock_*` directories, with the host's verdicts as now. A case that does not run is listed with its reason, and no reason may be "later".
2. Remove from `pts.skipped` what now passes, `fork/2-1` included.
3. A shell test that stops, resumes and interrupts a spinning pipeline, run by the epic gate at its hart counts.
4. Close SIG2, SIG3, SIG4, S11-PROCSRV, T137, T149 with what each part became. Anything in them not built is fixed here, not filed.
5. TEST-TOOLS.md describes the new group.

## Acceptance

- Every case passes or has a reason the reviewer accepts as ours not being the fault. The list's length is checked, so a lost case fails.
- SIG4's acceptance list, each line tied to the test that shows it, in the PR. Default review.
