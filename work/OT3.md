---
id: OT3
kind: slice
title: "The shell writes a bundle for every program it starts: pipes, the terminal marked as the terminal, and the working directory; isatty is right for each of 0, 1 and 2"
area: shell
horizon: long
complexity: M
change_risk: M
epic: one-table
blocked_by: [OT1]
refs: [OT0, S4-SPEC, S7-SPEC, SHELL-SPEC, T18]
---

**Acceptance, written first** (shell transcripts; the first two fail today: the `isatty(2)` defect).
- At `ish`, output a pipe and error the terminal: `busybox sh -c '[ -t 2 ] && echo tty >&2' | cat` prints `tty`.
- At `ish`, error a file and output the terminal: `busybox sh -c '[ -t 2 ] || echo no' >[2] /tmp/e` prints `no`.
- `[ -t 0 ]` and `[ -t 1 ]` are true at the prompt and false in the middle of a pipeline.
- `>[2=1]`: descriptors 1 and 2 are one description (`busybox sh -c 'echo a; echo b >&2' >[2=1] | cat` keeps the order).
- A program started by `ish` after `cd /tmp` has `/tmp` as its directory (`busybox pwd`; a native `ls` once OT2 is in).
- Every existing shell, pipeline and job-control transcript stays green.

**The change.**
1. For every program the shell starts itself (`start_inner` with `Stdio::Streams`, `init/src/bin/sh.rs`) it writes a bundle with OT1's
   writer: a pipe record for each of 0, 1 and 2 that is a pipe's end (read only or write only), a pipe record marked as the terminal for
   each that is the shell's terminal, one description at two numbers for `>[2=1]`, and the working-directory record (the connection it
   opens for the program today, with the rights the spec gives it, and the path).
2. It passes that bundle as the role `Descriptors`, and reads no bundle but its own.
3. It stops setting `STDIN=tty` and `STDOUT=tty`.
4. A file redirection still goes through the pump in this slice, as a pipe record; OT4 replaces it. The stream roles are still sent beside
   the bundle until OT6.
5. The shell closes its copies of what it put in the bundle after the start, as it does for pipe ends today.

**Deletes.** The shell's writing of the terminal markers.
