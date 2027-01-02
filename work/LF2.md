---
id: LF2
kind: slice
title: "A fallible shared pointer, then every Arc in libc and unixshim swapped for it"
area: libc
horizon: long
complexity: H
change_risk: H
epic: libc-falloc
blocked_by: [LF1, DL8]
refs: [LF0, OD525, OD422]
---

Slice B of the `libc-falloc` epic (LF0; `docs/records/libc-falloc-plan.md`). Slice letters in the text: A=LF1, B=LF2, C=LF3, D=LF4, E=LF5, F=LF6, G=LF7, H=LF8.

Files: a new small crate beside `falloc` (OD525; the plan's shape), its tests, then every `Arc<` in `libc/src` and `unixshim/src`.

- `try_new -> Result<_, NoMemory>`, `clone`, `downgrade`/`upgrade`, `into_raw`/`from_raw`, `ptr_eq`, `strong_count`. Nothing else allocates.
- Acceptance, written first: a `failalloc` sweep (`try_new` refused at N=1 returns `NoMemory`, nothing leaks), a loom model of clone, drop and upgrade racing, and Miri over the unit tests. These are host tests, so they fail before the crate exists.
- Second PR: the mechanical swap of all 14 types, each `Arc::new` becoming a refusal with the call's errno. The sweep's `socket`, `open`, `epoll_create1` and `memfd_create` scenarios are the check.

**Order.** The second PR (the swap) lands before E, F and G start, so they do not collide on the `Entry` enum in `fd.rs`. The first PR (the new crate and its host tests) touches no `libc/src` file and could be written from `main` before DL8 closes.

**Review.** Fable (new unsafe code under every descriptor).
