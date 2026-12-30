---
id: OT4
kind: slice
title: "A redirection hands the program the open file: the shell opens it and gives its connection and stream as a file record; the pump is deleted"
area: shell
horizon: long
complexity: H
change_risk: M
epic: one-table
blocked_by: [OT3]
refs: [OT0, OD394, S4-SPEC, SHELL-SPEC, USER-VIEW-SPEC]
---

**Acceptance, written first** (shell transcripts and the suite; the first four fail today).
- The file fills while the program runs: `busybox sh -c 'echo a; sleep 2; echo b' > /tmp/f &`, and within the first second `cat /tmp/f`
  prints `a`.
- The program has a file: a C test program under `> /tmp/f` finds `fstat(1)` a regular file and `lseek(1, 0, SEEK_CUR)` succeeding, and
  under `< /tmp/f` can seek on 0.
- `>>` appends each write at the end: two programs started with `>> /tmp/f` at once lose no line.
- A write the server refuses is the program's error: under a full account, `busybox yes > /tmp/big` ends with a write error of its own,
  and the shell prints no `sh: ...:` line for the file.
- A native command, a C program and a shell callee (`echo x > f`, a stream stage with `> f`) each write a file correctly; `< f` reads one.
- `> /dev/null` and `< /dev/null` work for all three.
- A file that cannot be opened: the command is not started and the shell says why.
- The shell does not hold the file after the start: a suite check that the shell's handle count is the same before the command and
  while it runs.
- `grep -c 'PumpIn\|PumpOut\|pump_' init/src/bin/sh.rs` is 0.

**The change.**
1. The shell's host (`init/src/bin/sh.rs`, `ish::host::Host::open`) opens a redirection's file for real: its connection and, for a stored
   file, its stream (read, or write with truncate or the stream's append mode). `Obj::FileR { data }` and `Obj::FileW { buf }` go.
2. For a started program the bundle (OT3) gets a **file record** with duplicates of those handles: READ or WRITE on the stream as the
   redirection says. A file with no stream (`/dev/null`) is a file record with its connection alone.
3. The shell's own code (a builtin, a shell function, a stream stage with a redirection) reads and writes the same open file through the
   stream, or by message for a file with no stream.
4. `store` as the pump's writer, `pump_in`, `pump_out`, `service_pump_out`, `settle_pumps`, `store_pump`, the pump keys of the shell's
   port and the two maps go.
5. Where the shell may open a file to write follows the spec's rule for writing (S4-SPEC, "a program may write where it can see"); it is
   the check `store` makes today, moved to the open.

**Deletes.** The pump: about seventy mentions in `sh.rs`, and whole files in the shell's memory.

**Concurrency.** No new lock or wait in the shell: it loses two kinds of port binding and gains none. Read `docs/reference/CONCURRENCY.md`
before changing the port loop.
