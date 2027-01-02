---
id: Q-LF1
kind: decision
title: "May libc have a fallible shared pointer (a small crate beside falloc), against falloc's no-shared-type rule?"
area: libc
horizon: long
epic: libc-falloc
refs: [LF0, LF2, OD422]
---

**Q1. May libc have a fallible shared pointer?** falloc's rule says shared types are restructured, not wrapped.

- The plan recommends yes, as a separate small crate with its own OD entry, exempt in `alloc_check.py` like `falloc`.
- Descriptor objects here are userspace objects shared between threads and between `dup`'d slots. Reference counting is their real model, not a convenience.
- The alternative is slot tables with hand-kept counts across 14 types, which is more code and more ways to get a count wrong.
- `falloc` itself stays `forbid(unsafe_code)`.

**Status:** not answered by the owner. **Blocks:** LF2 (and through it LF5, LF6, LF7). Plan: `docs/records/libc-falloc-plan.md`.
