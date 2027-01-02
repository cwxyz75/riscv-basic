---
id: Q-LF4
kind: decision
title: "Does the libc-falloc epic run before the freeze (all of it, or only slice A and the next_entry signature)?"
area: libc
horizon: long
epic: libc-falloc
refs: [LF0, FZ1]
---

**Q4. Does this epic run before the freeze?**

- The plan recommends yes for A to H, or at minimum A (so line 46 is true when released) and the `next_entry` signature.
- The rest is ABI-compatible and could follow.

**Status:** not answered by the owner. **Blocks:** FZ1 (the freeze). Plan: `docs/records/libc-falloc-plan.md`.
