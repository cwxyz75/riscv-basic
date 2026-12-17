---
id: FA1
kind: slice
title: "The falloc crate: FMap, FSet, FBox and ChunkVec move out of kcore with only fallible calls exposed, FMap takes owned keys, and FVec, FString, try_format!, NoMemory and or_abort are added; the failing-allocator harness becomes a dev crate"
area: libc
horizon: long
complexity: M
change_risk: M
epic: falloc-core
blocked_by: []
refs: [FA0, OD422, T177, KT9, T271, HP1, T254]
---

## Today (research of 2026-12-17)

- **The types exist and are ours.** `kcore/src/fmap.rs` (588 lines: `FMap`, `FSet`, `NoMem`), `kcore/src/fbox.rs` (107) and
  `kcore/src/chunkvec.rs` (1539). They are `forbid(unsafe_code)` through kcore's root.
  - They depend only on `alloc` and on each other, plus **one kernel-only call**: `crate::job::charged_bytes` (slab classes and
    `FRAME_BYTES`), used by `fmap::entry_bytes` (:34) and `ChunkVec::heap_bytes` (:768, :775).
  - `chunkvec.rs` also holds kernel policy: `BLOCK_ORDER` and `BLOCK_BYTES` (:26, :29), and `RunBreak`/`run_rule` (:33-75, used only by
    `kernel/src/heap.rs:1115`).
  - One feature, `count-visits`, is a host-test counter.
- **Use.** About 75 kernel, ksys and klock files. No user crate uses them yet.
- **Calls that panic or abort**, which would give daemons their abort back:
  - `ChunkVec::push` (:274-311), `insert` (:575), `with_capacity` (:135), `FromIterator` (:1006) and `to_vec` (:1117, returns `Vec`);
  - `FMap::insert_reserved` allocates when nothing was reserved (fmap.rs:212-214).
- **`FMap` needs `K: Ord + Copy`** (:102), and `get(&K)` (:291) takes the key type. So memfs cannot key a directory by name.
  `MAX_RESERVE` = 4.
- **Errors differ across crates:** `NoMem` (unit), `FBox::try_new` returns `Err(T)`, and svc, memfs, rt and netcore each define a
  `NoMemory`.
- **The harnesses:** `ksys/tests/allocfail.rs` is a `GlobalAlloc` that fails the N-th armed allocation, can fail persistently, prints the
  allocating site, and runs each (scenario, N) in a child process so an abort is reported. `kcore/tests/write_undo_alloc.rs` runs the
  same sweep in process.

## The change

1. **A new crate `falloc`** (`no_std`, `forbid(unsafe_code)`, the one crate in the daemons' closure that declares `extern crate alloc`):
   - Move `fmap.rs`, `fbox.rs` and `chunkvec.rs` into it, and `pub use falloc::{fmap, fbox, chunkvec};` in kcore, so no kernel path
     changes.
   - **Leave in kcore** what is kernel policy: `entry_bytes` and `heap_bytes` become generic over a cost function (or a trait) that
     kcore supplies with `charged_bytes`. `BLOCK_ORDER`, `BLOCK_BYTES`, `RunBreak` and `run_rule` stay in kcore, with `ChunkVec`'s
     block size a const generic or a constant kcore sets. Keep the kernel's behaviour byte for byte, checked by kcore's existing
     tests.
   - `count-visits` moves to falloc, and kcore forwards it.
   - Repeat kcore's crate-level clippy denies.
2. **Only fallible calls.**
   - `ChunkVec::push`, `insert` and `with_capacity` become `try_push`, `try_insert` and `try_with_capacity`, returning
     `Result<_, NoMemory>`. `#[must_use]` comes with `Result`.
   - `FromIterator` and `to_vec` go; a `try_extend_from_slice` and a `try_collect` helper replace them.
   - `FMap::insert_reserved` never allocates: it `debug_assert!`s that room was reserved and returns `Err` in release.
   - The kernel's callers move to the new names in this ticket (mechanical: the panicking forms were kernel conveniences).
   - **No `Clone`, `Extend` or `Deref<Target = Vec>`** on any falloc type. `try_clone` instead; `Deref` to a slice is fine.
3. **Owned keys.** `FMap<K: Ord, V>` with `get<Q: Ord + ?Sized>(&Q) where K: Borrow<Q>`, as `BTreeMap` does, so `FMap<FVec<u8>, _>`
   can be looked up by `&[u8]`. Keep the `Copy` fast paths if they matter (measure with the counted kernel benchmark). Raise
   `MAX_RESERVE`, or make `reserve(n)` loop over chunks, so one operation can reserve what it needs. memfs's insert needs one map slot
   plus a name.
4. **The new types:**
   - `FVec<T>`: `try_push`, `try_reserve`, `try_extend_from_slice`, `try_insert`, `truncate`, `pop`, `clear`; `Deref` to `[T]`.
     Nothing infallible.
   - `FString`: an `FVec<u8>` holding UTF-8, with `try_push_str`.
   - `try_format!(&mut FString, ...)`: a `core::fmt::Write` adapter that reserves before each write, so a refused write returns
     `fmt::Error`, which the macro maps to `NoMemory`.
   - `FBox` as today.
   - **No `FRc` or `FArc`.** A fallible `Arc` needs unstable or unsafe code. The two users (registryd's `Rc<View>`, `rt::offload`'s
     `Arc`) are restructured in their tickets.
5. **One error type**, `falloc::NoMemory` (with `#[must_use]`). `FBox::try_new`'s `Err(T)` form stays as `try_new_or_back` for callers
   that need the value back. svc, memfs, rt and netcore move to it in their tickets.
6. **`or_abort(what: &str)`**, an extension on `Result<T, NoMemory>`: it aborts with `##ABORT startup: <what>`. It is the one sanctioned
   abort, for startup code only (FA0). The dependency check (FA2) counts its uses per daemon, so a new one shows up in review.
7. **`failalloc`**, a host-only dev crate (`std`): the N-th-failure `GlobalAlloc` from `ksys/tests/allocfail.rs`, with its child-process
   runner and `ALLOCSITE` report, plus the in-process variant of `write_undo_alloc.rs`. A sweep helper,
   `sweep(|| op(), |before, after| assert_eq)`, runs an operation with failure at each allocation point. ksys's test moves onto it.

## Acceptance

- kcore, ksys and the kernel build and their tests pass unchanged, apart from the renamed calls.
- **Host:** `falloc/tests/`.
  - `FMap` with `FVec<u8>` keys against `BTreeMap`, including borrowed lookups.
  - `FVec`, `FString` and `try_format!` under the N-th-failure sweep: every call either succeeds or leaves the value unchanged.
  - `insert_reserved` without a reserve is `Err` in release.
  - A compile-fail test (`trybuild` or a doc test with `compile_fail`): `FVec` has no `push`, `clone` or `collect`.
- **`failalloc`'s own test:** an operation that allocates infallibly is reported as an abort in the child.
- **Docs:** falloc's crate docs state the rules (FA0). A decision-log row is not needed: OD422 covers the crate.
- **Fable review** (the kernel shares this code).
