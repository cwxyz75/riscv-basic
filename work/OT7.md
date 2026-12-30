---
id: OT7
kind: slice
title: "The working directory by one route: the startup message has no `.`, every program gets its starter's directory as the bundle's record; the epic closes"
area: shell
horizon: long
complexity: M
change_risk: M
epic: one-table
blocked_by: [OT6]
refs: [OT0, OD439, USER-VIEW-SPEC, S4-SPEC, T18]
---

**Acceptance, written first.**
- Suite, four directions: after `cd sub` (the shell) or `chdir("sub")` (a C program), a started native command and a started C program
  each open a relative path in `sub`, and `getcwd` says `sub`'s path.
- A startup message with a `.` namespace entry is refused by the decoder (host test), so no starter can still write one.
- A program started with no bundle: a relative `open` fails with `ENOENT`, and an absolute one works.
- A program started by a program cannot write in a working directory its starter could not write in.
- `grep -n 'cwd_path' init/src/bin/sh.rs` finds only the shell's own directory, not the `Broker`'s.

**The change.**
1. No starter writes `.` into the startup namespace (the shell writes the record since OT3; here the entry itself goes), and `proto`
   refuses it. `libc/src/start.rs` takes the working directory from the bundle alone; `PWD` is read as an ordinary variable.
2. The shell's `Broker` loses `cwd_path`: a program started through the spawn grant brings its own directory in its bundle.
3. Whatever else read `env.namespace(b".")` (search `rt`, `init`, `daemons`) uses the library's working directory or an explicit handle.

**Deletes.** `.` as a namespace entry; the second route of the working directory; the `Broker`'s `cwd_path`.

**Closing the epic.** `work.py done` for OT0 to OT7 in the epic's closing commit, after the epic's smoke. The decision row drafted in
`docs/records/spec-drafts-2026-12-30-streams.md` is in `docs/records/decisions.md` with its number by then.
