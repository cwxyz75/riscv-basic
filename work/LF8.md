---
id: LF8
kind: slice
title: "Closing: startup through or_abort, extern crate alloc deleted from libc, the not-yet lists removed, the port oracles; D43 and the epic close"
area: libc
horizon: long
complexity: M
change_risk: M
epic: libc-falloc
blocked_by: [LF1, LF2, LF3, LF4, LF5, LF6, LF7, LF9, DL8]
refs: [LF0, OD526, OD422]
---

Slice H of the `libc-falloc` epic (LF0; `docs/records/libc-falloc-plan.md`). Slice letters in the text: A=LF1, B=LF2, C=LF3, D=LF4, E=LF5, F=LF6, G=LF7, H=LF8.

Files: `libc/src/start.rs`, `libc/src/lib.rs`, `scripts/alloc_check.py`, `ALLOC-ALLOW.md`, the libos ABI reference (`LIBOS-ABI`), D43's item.

- Startup (argv, env, mounts) goes through `or_abort` (OD526), counted in `ALLOC-ALLOW`'s table like a daemon's.
- `extern crate alloc` is deleted from libc; both not-yet lists are asserted empty and removed.
- Independent oracles: under a small memory quota, `lua` allocating until refusal prints its own "not enough memory" and exits 1; busybox prints its own "out of memory"; `sqlite3` returns `SQLITE_NOMEM` and keeps its session. Each is compared with the host's transcript. All three would die with exit 101 today if the refusal lands in printf.
- One process-wide "refuse everything" pass over a short program, to catch the signal thread and other threads the per-thread hook does not reach. It uses the hook, so it runs under the test build (LF1); the three oracles above use a quota and run under the shipped library.

**Before closing.** The plan did not read S7-SPEC for a sentence matching LIBOS-ABI line 46: check, and if a spec disagrees, record it and ask (specs are not edited). Close D43 (`work.py done`); it arrives on `main` with the `dynlink`/`dynamic` epics.
