---
id: OT0
kind: slice
title: "The one-table epic (umbrella): every program has one descriptor table, handed over as the bundle; the stream roles, the tty markers, the stand-ins and the shell's pump go"
area: libc
horizon: long
complexity: H
change_risk: M
epic: one-table
blocked_by: [OT7]
refs: [OD428, OD389, OD118, OD423, S4-SPEC, S7-SPEC, USER-VIEW-SPEC, SHELL-SPEC, DL6]
---

**Why.** The owner adopted the design of `docs/records/design-draft-standard-streams.md` on 2026-12-30 ("Yes, adopt it"). Today a program
receives its standard streams three ways (the stream roles of the startup message, the descriptor bundle, and the shell's pump that makes a
file look like a socket), says "this is the terminal" two ways and inherits its working directory two ways. They disagree: a native program
started by a C program loses a file, `/dev/null` or a socket on 0 to 2, every descriptor above 2 and the starter's `chdir`.

**The end state.** Standard input, output and error are descriptors 0, 1 and 2 of the one descriptor table, in every program whatever its
language. Every starter, the shell included, writes a bundle. A program never starts with 0, 1 or 2 empty: its runtime puts a dead end
there. The working directory travels only as the bundle's record. No kernel ABI change.

**Spec text.** `docs/records/spec-drafts-2026-12-30-streams.md`. No slice that needs a sentence of it starts before the owner has approved
that sentence and it is in the spec. Draft 9 of `spec-drafts-2026-12-30-signals.md` (a program may write where it can see) lands before
OT3, which writes the working-directory record with its rights.

**Order of the epics (the owner, 2027-01-01, OD517).** DL4 goes first, as `epic/shared-images`, then this epic (`one-table`); CLK1 beside either. DL6 to DL9
are placed after DL4.

**Children, in order.** OT1; then OT2, OT3 and OT5 side by side; OT4 after OT3; OT6 after OT2, OT4 and OT5; OT7 last.

| Item | What | Deletes |
|---|---|---|
| OT1 | One bundle writer for programs outside the C library; the dead end at 0 to 2 | the C library's private copy of the channel writing |
| OT2 | Native commands on the C library's start | `init/src/prog.rs`'s reading of the stream roles; the exit-141 convention in `rt` programs |
| OT3 | The shell writes a bundle for pipes, the terminal and the working directory | the shell's `STDIN=tty` / `STDOUT=tty` |
| OT4 | A redirection is the open file | the pump (`PumpIn`, `PumpOut`, files held in the shell's memory) |
| OT5 | Every other starter and the tests give a bundle | the stream roles in tests, `initdemo` and supervisors |
| OT6 | The roles, the request's three handles, the markers and the stand-ins are withdrawn | `Role::Stdin`/`Stdout`/`Stderr`, `role_handle`, `stand_in`, `init_std`, `clear_std` |
| OT7 | The working directory by one route; the epic closes | `.` in the startup namespace, the `Broker`'s `cwd_path` |

**At the epic's end there is one mechanism.** OT6's check is that the roles are gone from `proto` (nothing can still use them), OT4's that
the pump's code is gone, OT7's that the decoder refuses a `.` entry. Between OT3 and OT6 the shell sends the roles beside its bundle; that
is inside the epic only.

**Engineers side by side.** After OT1, three: one on OT2 (`init/src/bin/` commands and `init/src/prog.rs`), one on OT3 and then OT4
(`init/src/bin/sh.rs` and `ish`'s host: one engineer, in that order, because both change the same spawn path), one on OT5
(`init/src/bin/suite.rs` and the other tests, once OT2 has moved the commands the tests start). OT2 and OT5 both add to `suite.rs`, in
different tests. OT6 and OT7 are one engineer, after the rest.
