---
id: LSC1
kind: slice
title: "libc-scale 1: the allocator: size classes, per-thread caches, a futex lock for the shared part, growth outside it; one allocator for Rust and C"
area: libc
horizon: long
complexity: H
change_risk: M
epic: libc-scale
refs: [LSC0, OD280, T26, T333, docs/prompts/sync-scale.md]
---

**What.**
- **Today.** `rt/src/heap.rs`'s lock spins with `thread_yield` (about lines 74-86). It is held across `linked_list_allocator`'s
  first fit over every arena (`alloc_in`, about line 227: O(free blocks)) and across `vmo_create` and `process_map` while growing
  (about lines 170-181). libc's `malloc` adds a second global lock (`libc/src/stdlib.rs` about line 30).
- **Replace it** with an allocator written here (OD280: no third-party crate):
  - size classes for small sizes (up to a few KiB), served from per-thread caches with no lock and no atomic on the fast path;
  - a shared central part under a futex-based mutex (`rt::sync::Mutex`), never held across a system call;
  - large sizes as their own mapped runs.
- **Growth.** Growth maps a new chunk **outside** the lock and publishes it under the lock.
- **Thread exit.** A thread's cache goes back to the central part when the thread exits (the thread block of T244 holds the
  cache).
- **Freeing from another thread** is supported: a remote free goes to the owning cache's list, or to the central part.
- **Fork.** The allocator still works in a `fork` child (`libc/src/fork.rs` resets what names the parent; S11-FORK).
- **One allocator.** libc's `malloc`, `free`, `realloc`, `calloc`, `posix_memalign` and `aligned_alloc` call it directly, with no
  second lock.
- **Placement.** The pure logic (size classes, the central lists, the cache bookkeeping) lives in a host-testable module or crate,
  `forbid(unsafe_code)` where it can be. The unsafe parts are the raw memory and the TLS hook, each with a `// SAFETY:` comment.
- **The other tickets.** Close T26 with this item. Strike T333's part (1) with a dated note in `work/T333.md` in this PR.

**Acceptance, written first.**
- A host model test: random allocate, free, realloc and remote free across N simulated threads against a reference. No overlap,
  every byte returned, alignment honoured, and caches drained at thread exit (the reference counts outstanding bytes).
- A host test that the fast path takes no lock: a counter in the test build.
- `ctest malloc` (new, `libc/tests/c/malloc.c`): 8 threads allocating and freeing mixed sizes, and frees across threads. It prints a
  deterministic transcript (sums and counts) equal to the host's.
- The existing C tests, the Lua suite and the servers stay green (CI and the epic gate).

**Review.** Default. **PR.** One PR into `epic/libc-scale`.
