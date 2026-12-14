---
id: LSC2
kind: slice
title: "libc-scale 2: the fd table: reference-counted open-file objects; the table lock only for lookup, insert and remove; a table that grows"
area: libc
horizon: long
complexity: M
change_risk: M
epic: libc-scale
blocked_by: [LSC1]
refs: [LSC0, OD280, T52, T100, docs/prompts/sync-scale.md]
---

**What.**
- **Today.** `libc/src/fd.rs` holds the global `FDS` lock across the whole file-server round trip:
  - in `read`, `write`, `pread` and `pwrite` on files (about lines 597-632, 636-695, 699+);
  - in `open`, `stat`, `unlink`, `mkdir`, `rename`, `chmod`, `readlink` and `dir_entries` (about lines 871, 1170, 1186, 1306,
    1466, 1564, 1599).

  So one thread's file I/O blocks every other thread's fd operation, including `poll` and `close`.
- **Open-file objects.** Each fd entry becomes a reference-counted open-file object, POSIX's open file description:
  - the object holds the kind, the handles, the flags and the file position;
  - the position is under the object's own small lock (POSIX: `read` and `write` on one description are atomic with respect to the
    offset);
  - `dup`, `fork` and `SCM_RIGHTS`-style passing share the object.
- **The table lock.** `FDS` is taken only to look an entry up, clone its reference, insert or remove, never across a system call
  that can block or a call to a server. The path calls (`open`, `stat`, ...) take no fd lock while they talk to the server.
- **No fixed size.** The table grows: no fixed `MAX_FDS` of 256. It is limited by `RLIMIT_NOFILE`'s soft limit (default 1024,
  raisable to the hard limit of 65536). Record the numbers in an OD entry.
- **The other tickets.** Strike T52's "the fd table has one global lock" with a dated note in `work/T52.md` in this PR.

**Acceptance, written first.**
- Host tests of the table logic, if it is separable: reference counts, `dup`/`close` ordering, growth.
- `ctest fdthreads` (new, `libc/tests/c/fdthreads.c`): thread A reads a large file in a loop while thread B `open`s, `stat`s,
  `dup`s and `close`s other files and polls a pipe. B's operations complete while A is inside a read, which the test shows by a
  pipe handshake from inside A's loop, not by time. The program also opens 2000 descriptors after raising `RLIMIT_NOFILE`. The
  transcript is the host's.
- Mutation check by hand: holding `FDS` across `fs.read` deadlocks the handshake.
- The existing C, Lua and shell tests stay green.

**Review.** Default. **PR.** One PR into `epic/libc-scale`.

**2026-12-14 (LSC2, spec text left as it is).** S9-SPEC 9.1 and the limits table of its section 12 say the C library has 256
descriptors; since OD373 the soft limit starts at 1024 (hard 65,536), as this item asks. `FD_SETSIZE` is still 256, as S9-SPEC
says, so `select` cannot watch a descriptor of 256 or more (`poll` can). The spec is the owner's to amend.

2026-12-14 (follow-up PR): `FD_SETSIZE` is now 1024, not the 256 of S9-SPEC 9.1 and section 12 (OD374). The process-wide gate on data calls
is gone: data messages are sized to the program's queued-bytes allowance. RLIMIT_NOFILE is inherited by `posix_spawn` and `exec`.
