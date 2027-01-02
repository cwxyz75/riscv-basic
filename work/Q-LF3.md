---
id: Q-LF3
kind: decision
title: "May C library startup (argv, env, mounts) abort through or_abort when refused?"
area: libc
horizon: long
epic: libc-falloc
refs: [LF0, LF8, OD422]
---

**Q3. May C library startup abort?**

- The plan recommends yes, through `or_abort`, counted. It matches OD422 (5) and the Windows CRT.
- The alternative is the loader-style exit 127 with a message, which is more work for no caller that can react.

**Status:** not answered by the owner. **Blocks:** LF8. Plan: `docs/records/libc-falloc-plan.md`.
