---
id: LF3
kind: slice
title: "cfmt without a heap (printf, scanf, time, getopt), and its libc callers"
area: libc
horizon: long
complexity: M
change_risk: M
epic: libc-falloc
blocked_by: [LF1, DL8]
refs: [LF0]
---

Slice C of the `libc-falloc` epic (LF0; `docs/records/libc-falloc-plan.md`). Slice letters in the text: A=LF1, B=LF2, C=LF3, D=LF4, E=LF5, F=LF6, G=LF7, H=LF8.

Files: `cfmt/src/printf.rs`, `scan.rs`, `time.rs`, `getopt.rs`, `getopt_long.rs`, `sigrt.rs`; `libc/src/stdio.rs`, `file.rs` (`vfprintf`, `scan_stream`), `compat.rs` (`vdprintf`, getopt messages, `asctime`), `posix2.rs` (`verror_at_line`), `stdlib.rs` (`__assert_fail`).

- `format` writes to a sink trait, not a `Vec`, and borrows `%s` arguments. Numbers go through a fixed stack buffer. `vsnprintf` writes straight into the caller's buffer; `vfprintf` into the stream; `vasprintf` counts, then `malloc`s once.
- Acceptance: a host test that runs the existing printf vectors under `failalloc` and asserts the allocation count is zero (fails today). The existing comparison against the host's libc stays green. The sweep's `snprintf`, `fprintf`, `dprintf`, `sscanf`, `strftime` and `getopt` scenarios leave the not-yet list.
