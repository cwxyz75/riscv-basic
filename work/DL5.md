---
id: DL5
kind: slice
title: "ELF TLS: the thread control block moves below tp (RISC-V TLS variant I), static TLS is laid out from PT_TLS for the executable and its initial libraries, and a DTV with __tls_get_addr serves dlopen"
area: libc
horizon: long
complexity: M
change_risk: M
epic: signals
blocked_by: [FA0]
refs: [DL0, DL2, OD423, OD441, USER-VIEW-SPEC]
---

## Today (research of 2026-12-17)

- **No ELF TLS exists in user space:** no `#[thread_local]` (it is unstable on stable Rust), no `.tdata` or `.tbss`, and no PT_TLS handling. `libc/include/threads.h:18` defines `thread_local`, but nothing backs it.
- **`tp` points at an ad-hoc block, at positive offsets:**
  - `rt_start` sets `tp` to a `rt::ThreadBlock {magic, start_arg, heap cache, fs buffers}` on the stack if `tp == 0` (`rt/src/lib.rs:2066-2096`);
  - libc's `Tcb` begins with that block and adds tid, errno, state, keys[32], `more` and poll (`libc/src/thread.rs:42-61`);
  - `errno_ptr` falls back to a process-wide static (:96-104).
- **Threads:**
  - `pthread_create` passes `tp` in the `thread_spawn` record (`SpawnArgs.tp`);
  - `rt::offload` spawns its own;
  - the kernel never touches `tp`.
- **RISC-V uses TLS variant I:** `tp` points at the start of the static TLS block, and the TCB sits **below** `tp`.

## The change

1. **Layout.** Per thread, one allocation laid out as `[TCB][static TLS block]`, with `tp` pointing at the start of the TLS block.
   - The TCB (today's `ThreadBlock` and `Tcb` merged into one, owned by `libos.so` per DL6) sits at negative offsets from `tp`.
   - The TCB's first field is the DTV pointer, at a fixed offset the loader and `__tls_get_addr` agree on.
   - The `magic` check moves with it.
2. **Static TLS.**
   - At startup, before `main`: for a static program, from its own PT_TLS; for a dynamic one, from the executable's and its initial `DT_NEEDED` set's PT_TLS, as DL1 lays them out.
   - Each module gets a fixed offset in the block, and its `.tdata` image is copied with `.tbss` zeroed.
   - This serves the local-exec and initial-exec models.
   - The block's size is fixed when the process starts. A thread's block is made at `pthread_create` and `thread_spawn` from that size, failing with NO_MEMORY (falloc).
3. **Dynamic TLS, musl's design (OD441).** A DTV per thread (generation plus per-module pointers) and `__tls_get_addr(module, offset)` for the general-dynamic and local-dynamic models. Nothing is made lazily:
   - **At `dlopen`** (DL7) of a module with TLS, the loader makes, in one fallible allocation, the module's block and a DTV big enough for the new module count for every thread the process has, then installs them in each thread under the loader's lock and the thread list's lock. A refusal fails the `dlopen` before anything is installed: NULL, `dlerror` says out of memory, and the module is not loaded.
   - **At `pthread_create` and `thread_spawn`**, the new thread's allocation holds its static block and a block and DTV entry for every module loaded at that moment (taken under the same locks, so a `dlopen` racing a thread start covers it once). A refusal fails the creation: `pthread_create` returns EAGAIN.
   - **`__tls_get_addr` never allocates**, so it cannot fail and needs no fault path. No thread or process ends for TLS.
   - The walk at `dlopen` is over the process's own threads: the caller's own cost, bounded by the threads it made, done in user space outside any kernel lock. Keep the threads on an intrusive list in `libos`, so the walk needs no lookup.
   - Daemons under falloc may `dlopen` like any program: a refusal is an ordinary failing call (OD422).
4. **Rust.** The pinned nightly has `#[thread_local]` and `has-thread-local` (DL2's target). Rust code may use it for per-thread state. errno and the TCB fields keep their accessor functions (`__errno_location`), so the C ABI is the boundary.
5. **`fork`.** The child keeps the parent's thread's layout. Only the calling thread survives (POSIX).

## Acceptance

- **Host:** the layout calculator (module offsets, alignment, the DTV generation rules, the size of the one allocation `dlopen` makes for N threads) is pure: tested against hand-computed layouts, including alignment greater than 16 and an empty `.tdata` with a `.tbss`.
- **Suite:**
  - a C program with `_Thread_local` variables in several threads, each seeing its own value;
  - a Rust program with `#[thread_local]`;
  - errno per thread with 8 threads.
  - DL7 adds the `dlopen` case.
  - `dlopen_with_tls_under_a_refused_allocation_fails_and_loads_nothing` and `pthread_create_under_a_refused_tls_allocation_fails_with_eagain` (failalloc): every thread lives on, and the module is absent from `dladdr`.
- **Docs:** the TCB layout in SYSCALLS.md's thread section, or the libos ABI document DL6 writes.

**2026-12-20 (OD433).** Moved to the `signals` epic, as its first user-space ticket: the per-thread mask, pending set, depth, alternate stack and restart mark (SGN2) live in the thread control block this ticket lays out. Leave named room for them, and let SGN2 fill it, so the block is laid out once. It still needs only DL2, which is done.
