---
id: FA5
kind: slice
title: "rt on falloc: no module links alloc, public APIs take or return falloc types or caller buffers, the heap probes go, rt::resolve and dns move out (they are client-only), offload loses its Arc; tools and libc follow"
area: libc
horizon: long
complexity: H
change_risk: M
epic: falloc-core
blocked_by: [FA3, FA4]
refs: [FA0, FA1, FA3, FA4, OD422, D20, CALL4, NR12]
---

## Today (research of 2026-12-17)

- `rt` has 8,916 lines. 13 module files declare `extern crate alloc`.
  - About 78 uses of `Vec`, and 16 public functions that return `Vec`, `String` or `Box`.
  - The `heap` feature, which `init` turns on for every binary, enables blk, clock, fs, io, launch, net, offload, pipeline, service,
    spawn and startup.
- **The allocator.** `#[global_allocator] HEAP: UserHeap` is at `rt/src/heap.rs:345`.
  - It imports `alloc::alloc::{GlobalAlloc, Layout}`, which are re-exports of `core::alloc`.
  - Its only other alloc use is `take_buffers` and `put_buffers` with `Box<fs::Buffers>` (:280, :286).
  - There is no alloc error handler. The default panics, and rt's `#[panic_handler]` (`rt/src/lib.rs:2154`) prints `##PANIC user
    program` and exits with 101.
- **`HeapRoom::hold_and_free`** (`rt/src/service.rs:69-95`) is a probe: it allocates and frees to ask.
- **`rt::resolve`** (`rt/src/resolve.rs`) is the DNS resolver with a 4,096-entry cache. It runs **in the client** (libc's
  `getaddrinfo`, the tools), and pulls `dns` into the daemons' closure.
- **`rt::offload`'s `Task::start`** (`rt/src/offload.rs:120-127`) does `Arc::new` and `Box::new` infallibly.
- **`rt::service::Core::send(Vec<u8>)`** (:675) is every server's reply path. CALL4 (the no-retry epic) adds `Core::reply` by reply id.
- `rt::spawn`'s `with_debug` copies with `to_vec` (`rt/src/spawn.rs:155`, :180).
- rt's users outside the daemons: every tool in `init/`, and oslibc.

## The change

1. **No module links alloc.**
   - `heap.rs` uses `core::alloc` directly. `take_buffers` and `put_buffers` use `FBox`.
   - Every collection in rt becomes a falloc type.
   - Every public function that returns `Vec` or `String` returns `FVec` or `FString` (as `Result<_, NoMemory>`), or writes into a
     caller's buffer where the caller has one (reads, replies).
2. **`rt::service`.**
   - `Core::send` and the reply path take `FVec<u8>`, or a builder that encodes into the connection's reserved reply buffer (FA4's
     `encode_*_into`).
   - Delete `HeapRoom` and `hold_and_free`. Callers reserve for real.
   - Coordinate with CALL4: whichever lands second rebases. CALL4 changes how replies are addressed; this changes how they are
     allocated.
3. **`rt::offload`.** Replace the `Arc`-shared task state with a fixed-capacity slot table owned by the offload worker. A task gets a
   slot index and a generation, and slot memory is reserved when the worker starts. `Task::start` reserves nothing at run time, and
   answers NO_MEMORY when no slot is free. AVR5 deletes `rt::offload` if it lands first; then skip this step and note it.
4. **`rt::resolve` and `dns` move out of rt**, into a crate `resolve` that libc and the tools depend on. Nothing in the daemons resolves
   names, so `dns` leaves the closure.
5. **`rt::spawn`.** `with_debug` and the argument and role builders reserve once, from the counts they are given.
6. **The panic and abort story.**
   - Add rt's `or_abort` support (FA1) as the startup abort.
   - **Keep the default alloc error handler's panic** for tools, since they may still abort.
   - Daemons cannot reach an infallible allocation by FA2's check, so they never hit it, except through a third-party crate on the
     whitelist, which must say why.
7. **Tools, the suite and oslibc** adapt to rt's new signatures. A tool may simply `.or_abort("...")`, `unwrap` or `expect`: it is not
   covered. Do not convert the tools' own code beyond what compiles.

## Acceptance

- `rt` leaves the not-yet list. The check shows `dns` gone from the daemons' closure.
- **Host:** rt has no host tests today. Add `failalloc` sweeps for its pure parts: the reply builders and `spawn`'s builders.
- The suite and every tool build. The epic gate's boot runs them.
- `scripts/alloc_check.py`'s `or_abort` table lists rt's startup aborts, if any.

**2026-12-20 (OD433).** The `streams` epic follows this one at once and deletes `rt::direct` and the file state page (STR11). Convert `rt/src/direct.rs` only as far as it must compile, and put no work into its API. STR8, STR9, SGN6 and the `sockets` epic build on this ticket's types.
