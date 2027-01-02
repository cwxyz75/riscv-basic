---
id: LF4
kind: slice
title: "pathres, pregex, mapcore, fdtable, fdbundle, waitcore, dns, resolve and unixshim on falloc, with host failalloc sweeps"
area: libc
horizon: long
complexity: M
change_risk: M
epic: libc-falloc
blocked_by: [LF1, DL8]
refs: [LF0]
---

Slice D of the `libc-falloc` epic (LF0; `docs/records/libc-falloc-plan.md`). Slice letters in the text: A=LF1, B=LF2, C=LF3, D=LF4, E=LF5, F=LF6, G=LF7, H=LF8.

Files: `pathres`, `pregex`, `mapcore`, `fdtable`, `fdbundle`, `waitcore`, `dns`, `resolve`, `unixshim` (about 85 sites), and only the libc lines that call them (`fd.rs`, `compat.rs` for mmap and `regcomp`, `netdb.rs`, `unix.rs`).

- Each crate drops `extern crate alloc`, moves to `FVec`/`FBox`/`FMap`, and returns `NoMemory`.
- Acceptance: one `failalloc` `Runner` scenario per crate operation (parse a pattern, resolve a path, cut a mapping, duplicate a table, build a query). A leftover infallible allocation aborts the child, and the runner reports it. Each crate leaves the enforcement not-yet list in the PR that converts it.
