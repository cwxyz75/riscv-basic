---
id: JOBFG
kind: slice
title: fg and bg take a spawn job
area: shell
horizon: long
refs: [OD496, SHELL-SPEC]
---
SHELL-SPEC, amendment of 2026-12-30, items 2 and 6 (OD496). Today `fg` and `bg` take only a job number (`ish/src/builtins.rs`), so a script cannot continue a `spawn` job
that stopped.

**Acceptance.** Written first, and seen to fail: a golden transcript on the fake host in which `bg $job` continues a stopped job and `wait $job` then gives its result;
`fg $job` does the same with the terminal; and each error says why (the job has ended, `bg` of a running job, `fg` in a shell without a terminal). In the shell test, a `spawn` job
that stopped for reading the terminal reads a line after `fg $job`.
