---
id: DL6
kind: slice
title: "libos.so: rt and oslibc built as one PIC shared object that owns every per-process singleton, with versioned C-ABI exports (LIBOS_1) checked by a symbol list that only grows, and the thin static `os` crate through which Rust programs use it"
area: libc
horizon: long
complexity: H
change_risk: H
epic: dynlink
blocked_by: []
refs: [DL0, DL2, DL5, FA0, FA5, OD423, OD128, USER-VIEW-SPEC, AC1b, OD454]
---

**The owner's rulings (2026-12-17, OD423):**
- **One `libos.so`**, holding the loader, the runtime surface and the C library.
- **Rust underneath, C-ABI surfaces**, through a thin static crate for Rust programs.
- **Protocol privacy:** `proto` stays inside `libos.so` for everything outside the system set.

## Today (research of 2026-12-17)

**oslibc** (`libc/`) is 17,800 lines of Rust with 485 `#[no_mangle]` C exports and C headers in `libc/include/`. It is already "Rust underneath, C ABI".
- It speaks `proto::file`, `spawn`, `net`, `startup`, `console` and `retry` directly, and calls `rt` everywhere: `rt::sys` 115 times, `rt::abi` 69, `rt::sync` 26, `rt::fs` 12, plus net, resolve, library, heap and startup.
- It is linked as an rlib into each C port's binary (`oslibc::run_main()`).

**rt** (`rt/`) is 8,900 lines:
- **program-facing clients** (fs, direct, net, resolve, clock, random, launch, spawn, io, blk), each speaking its protocol;
- **plumbing:** `_start`/`rt_start`; `library`, a hand-written reader of libsys.so's `.dynsym`; `sys`, about 200 wrappers; `heap`, the `#[global_allocator]`; `sync`, `startup`, `name` and `roots`;
- **the server runtime:** `service`, `pipeline` and `offload`, used only by daemons.

**Singletons** that need exactly one owner per process:
- the heap (`rt::heap::HEAP`);
- the TCB (DL5);
- the startup message reader;
- the namespace table and descriptor table (`libc/src/fd.rs:406,458`);
- the signal table (`sig.rs`);
- the socket table and the spawn state.

**FA5** (falloc) reshapes rt's API onto fallible types first. This ticket builds on that result.

## The change

1. **What goes in `libos.so`:**
   - the oslibc C surface (POSIX and C);
   - a **C-ABI rt surface** for Rust programs, `os_*` functions: files (open, read, write, stat, readdir, attributes, `get_file`: it answers a **File** (STR20), so it is not called `get_vmo` in a surface that is about to be fixed, whatever the protocol's operation is called), net (connect, send, recv, resolve), spawn and launch (by argv, env and handle roles, never the startup encoding), clock, random, the heap (`os_alloc`, `os_free`, fallible), sync (opaque futex-based primitives), threads, startup (args, env, handle by role), exit and atexit; standard streams are descriptors 0 to 2 of the one table, never a role, and `os` gets no call that names a standard stream by role;
   - the singletons;
   - the loader (DL1).
   - **Every call returns a status. No call returns a Rust type, panics across the boundary, or allocates without being able to say no** (falloc).
   - Buffers are the caller's, or opaque handles with free functions.
2. **What stays out, static and not exported:**
   - the server runtime (`service`, `pipeline`, `offload`), `svc` and `ring`: generic server code that the system set links statically;
   - `proto`, which is linked **inside** `libos.so` for its own clients and statically by the system set (DL8's rule).
3. **The build.**
   - `libos.so` is built from a new crate (`libos/`, crate-type `cdylib`, `panic = "abort"`) that depends on rt and oslibc as rlibs.
   - Link: `-shared -soname libos.so -z relro -z now -z pack-relative-relocs -z text`, with a **version script** placing every export in `LIBOS_1` and everything else local.
   - `compiler_builtins`' `mem*` are exported once, from libos (oslibc is `no_builtins`). Programs and other shared objects get them from libos.
   - **`libos.so` is itself a static PIE that relocates itself** (it is `PT_INTERP`, DL1), and carries the `.note.sysabi` kernel ABI note (AC1b): it is what talks to the kernel's ABI.
4. **The symbol list.** `libos/symbols.txt` lists every exported `name@LIBOS_N`. A check in the feature gate compares the built `.dynsym` with it, and **fails on any removal or change**. An addition needs a new line in the current version node (or a new node `LIBOS_2` after a release), like libsys's `symbols-v1.txt` rule.
5. **The `os` crate:** a thin, static, `no_std` Rust crate that declares the `os_*` functions (`extern "C"`) and wraps them in safe types (`File`, `Socket`, `Child`, falloc's `FVec` for owned results). Rust programs depend on `os`, not on `rt`, so a Rust program's own code never sees a protocol.
   - Write it once. Have `bindgen` or a small generator check that `os`'s declarations match `symbols.txt`: a mismatch fails the build.
6. **Header for C.** `libc/include/` stays the C surface. Add `os.h` for the `os_*` functions, generated from the same list, so C programs can use them too.

## Acceptance

- `libos.so` builds and passes `-z text`. Its `.dynsym` equals `symbols.txt`.
- **Mutation checks:** remove an export and the check fails; export a Rust-ABI symbol and the check fails.
- **Host:** the `os` crate's declarations are checked against `symbols.txt`; a unit test calls through the C ABI on the host where the function is pure (path parsing, formatting).
- Static programs still build. They link `libos` as an rlib (`crt-static`) until DL8 switches them.
- **Docs:** the C-ABI rules (status codes, buffers, ownership, versioning) as a reference document `LIBOS-ABI` under `docs/reference/`, with the symbol-list rule.
- **Fable review.**

**2026-12-20 (OD433).** Runs after `signals`, so the libc surface given `LIBOS_1` includes threads, signals, sockets and descriptors in their final shape. Check the layouts that programs compile in before they are fixed: `sigaction`, `ucontext`, `siginfo`, `msghdr`, `fd_set`, `epoll_event`, `stat`. Public entries keep SGN2's depth guard, the Rust `os_*` functions that take a libc lock included.

**2027-01-02 (from the design review of `one-table`).** `libos.so` needs a budget of private pages per process, checked like the symbol list: what every program pays, once per process, for the library's writable data. Today a program on the C library's start has about 28 private pages, of which 12 are panic locations (relocated pointers) and 5 are `oslibc::sig::TABLE`.

**2027-01-02: the slices** (the plan is `docs/records/dynlink-plan.md`; its section 2 says what of this ticket's text is out of date).
- **6A, `libos.so` builds and its checks exist: done** (this ticket stays open). `libos/` is a static archive linked by `scripts/build_libos.py` (a
  `cdylib` was not used: rustc writes its own version script for one), with the script made from `libos/symbols.txt`; `scripts/check_libos.py` checks
  exports and nodes, every defined C name listed or in `libos/local.txt`, typed exports, relative relocations alone, no `PT_TLS`, the ABI note, and the private-page budget of `libos/budget.txt`. Every
  `scripts/user_cargo.sh build` runs both; `kshared::elf` takes the tags of a shared object that needs nothing. Nothing starts the library yet.
  - The list was seeded from what the library exports today: the public names at `LIBOS_1`, the test hooks at `LIBOS_PRIVATE`, the internal names of the
    `global_asm!` blocks local. Nothing is released, so 6B's audit may still remove and move lines.
  - Measured (680 exports): release 1,284,640 bytes, 280 text pages, 19 private pages; debug 38 private pages.
- **6B, the C surface audited before it is listed** (test hooks, headers against exports, layouts, the depth guard).
- **6C, one start, the `os` crate and a program built on it**: the exported start (`app_main` in `libos/` only ends the process until then), the levers on
  the private pages, then the budget at the figure measured; `os.h`; `LIBOS-ABI`. The ticket's Fable review of the boundary follows it.
- DL1's slices (1A to 1E) are in `work/DL1.md`.
- The C library is not on falloc: D43 (a decision, with the interim answer adopted).
- **6C, done** (this ticket stays open until the epic's smoke). The start is `__libos_start_main` (`libc/src/start.rs`); `os/` and `apps/oshello`; `os.h` and
  `scripts/check_os.py`; `docs/reference/LIBOS-ABI.md`. The Rust surface is the C calls with safe types (the plan's Q1): the only `os_*` calls are `os_panic` and
  `os_debug_print`. A call that answers a kernel handle (a startup handle by role or name, a File for a path) is added when a program can use a handle.
  Private pages: debug 38 to 15, release 19 to 13 (no panic locations in the library, 19 pages; the real-time signal batches on the heap, 4).
- **Deviation from the acceptance text, for the owner:** "a unit test calls through the C ABI on the host where the function is pure" cannot be done: the C
  library does not build for the host (`rt` is RISC-V). The pure cores the C calls are made of are tested on the host in `cfmt` and the other pure crates,
  `os`'s own pure helpers in `os/tests/pure.rs`, and the C ABI is called through in QEMU (`a_program_built_on_os_alone_runs`).

**2027-01-02 (the epic merges): open, and waiting for the owner.** Everything else is built and reviewed. One acceptance line is unmet and stays so
until the owner rules on the deviation above: "a unit test calls through the C ABI on the host where the function is pure". DL8 does not wait for it.
