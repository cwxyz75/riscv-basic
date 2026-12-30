---
id: OT5
kind: slice
title: "Every other starter gives a bundle: the test suite, initdemo and the supervisors start programs with OT1's helper, not with stream roles"
area: testing
horizon: long
complexity: L
change_risk: L
epic: one-table
blocked_by: [OT1, OT2]
refs: [OT0, S4-SPEC]
---

**Acceptance, written first.**
- `grep -n 'Role::Stdin\|Role::Stdout\|Role::Stderr' -r init daemons rt ish` finds only the shell's spawn path and the library's
  fallback, both of which OT6 takes.
- The suite passes at the epic's smoke with the same test names as before (a test that started a program with `(Role::Stdout, n)` starts
  it with a bundle of one pipe record and reads the same output).
- A new suite test: a program started by the harness with a bundle and **no** stream role prints to the pipe the bundle names.

**The change.** About 45 places in `init/src/bin/suite.rs`, a few in `init/src/net_tests.rs`, `init/src/bin/initdemo.rs` and any daemon or
supervisor that gives a started program a stream (search; `sessiond` gives the shell its terminal as the role `Tty`, which stays). Each
becomes one call of OT1's helper and the role `Descriptors`. The native programs the tests start are on the library's start since OT2.

**Deletes.** Stream roles everywhere but the two places OT6 removes.
