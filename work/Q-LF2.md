---
id: Q-LF2
kind: decision
title: "Is the fail-the-Nth heap hook shipped in libos.so at LIBOS_PRIVATE, or only in a feature build?"
area: libc
horizon: long
epic: libc-falloc
refs: [LF0, LF1]
---

**Q2. Is the heap hook shipped in `libos.so` at `LIBOS_PRIVATE`, or only in a feature build?**

- The plan recommends shipped, matching the dynlink plan's Q4 (tests run against the shipped library). A program can only refuse its own allocations with it.
- Fall back to a feature build if the malloc benchmark moves.

**Status:** not answered by the owner. **Blocks:** LF1 (and through it the whole epic). Plan: `docs/records/libc-falloc-plan.md`.
