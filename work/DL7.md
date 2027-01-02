---
id: DL7
kind: slice
title: "dlopen, dlsym, dladdr and dlclose (which never unloads), with dynamic TLS for loaded modules; Lua's C modules and SQLite's extensions are switched on as the oracles"
area: libc
horizon: long
complexity: M
change_risk: M
epic: dynlink
blocked_by: [DL1]
refs: [DL0, DL1, DL5, OD423, OD441, USER-VIEW-SPEC, S7-SPEC, T147, OD454]
---

**The owner's rulings (2026-12-17, OD423):** `dlopen` is built now, and **`dlclose` never unloads** (musl's rule).

## Today (research of 2026-12-17)

- Nothing uses `dlopen`.
  - Lua is built with `#undef LUA_USE_DLOPEN` (`third_party/lua/os_lua.h:8`).
  - SQLite is built with `-DSQLITE_OMIT_LOAD_EXTENSION` (`init/build.rs` ~:327).
  - S7-SPEC says "no `dlopen`" (:21, :304, :320), and T147 lists it as not built.
- USER-VIEW-SPEC's tier D needs ELF TLS and `dlopen` for rustc's proc macros (:49).

## The change

1. **`dlopen(name, flags)`.**
   - Loads through the process's loader service (DL1), with the same resolution, versions, relocation and read-only RELRO.
   - Runs the new modules' `init_array`.
   - `RTLD_NOW` is the only mode: `RTLD_LAZY` is accepted and treated as NOW.
   - `RTLD_GLOBAL` adds the module's symbols to the global scope; `RTLD_LOCAL`, the default, does not.
   - A module already loaded returns its handle.
   - Loading takes the loader's lock, a `libos` mutex held only across the load, never across a wait on anything but the loader service's reply and the module's own file: its relocated segments are read by read request, and a touch of its mapped File can wait for a page (DL4). A module on a stalled disk holds up this process's other loads and nobody else.
2. **`dlsym(handle, name)`.** It looks in the handle's module and its dependencies, `RTLD_DEFAULT` in the global scope, and `RTLD_NEXT` from the caller's module. `dlvsym` handles a version.
3. **`dladdr(addr)`.** It finds the module and the nearest symbol at or below `addr`. This also serves panic symbolisation.
   - Keep the modules sorted by base in an `FMap` (falloc), so the lookup is O(log modules), not a scan.
4. **`dlclose(handle)`** decrements a count and returns 0. **The module stays mapped** for the life of the process, its `fini_array` running at exit like any other module's. Document this in `dlfcn.h`.
5. **`dlerror()`.** Per-thread, in the TCB (DL5).
6. **Dynamic TLS** for a module loaded after start (DL5 (3), OD441, musl's design): a new DTV entry, with the module's block made for every existing thread by `dlopen` itself, in one fallible allocation, before the module is published. `__tls_get_addr` never allocates. A refusal fails the `dlopen` (NULL, `dlerror` says out of memory) and leaves the module unloaded; no thread ends. The generation counter is bumped under the loader's lock. The walk over the threads is the caller's own cost, in user space, outside any kernel lock.
7. **The oracles:**
   - Lua with `LUA_USE_DLOPEN` and a small C module in the boot image (`lib/lua/hello.so`);
   - SQLite with load-extension enabled and a small extension (a SQL function).
   - S7-SPEC's "no `dlopen`" needs amending; it is in DL0's drafts.

## Acceptance

- **Suite:**
  - `dlopen_dlsym_dladdr_and_dlclose`: a module with a function, a global and a `_Thread_local` used from two threads;
  - `lua_requires_a_c_module`;
  - `sqlite_loads_an_extension`;
  - `a_module_with_a_missing_dependency_fails_dlopen_with_dlerror`;
  - `dlopen_of_a_tls_module_gives_every_existing_thread_its_block` (threads made before and after the `dlopen` each read their own initial value);
  - `dlclose_keeps_the_module_mapped`.
- **Host:** the scope rules (GLOBAL, LOCAL, NEXT) on the resolver from DL1.

**2026-12-29 (DL5).** The TLS half of `dlopen` is built: `rt::tls::add_module(image, memsz, align, vaddr)` gives every thread its block and DTV out of one allocation, or changes nothing
(suite: `a_tls_module_added_later_reaches_every_thread`, `a_tls_module_under_a_refused_allocation_is_not_installed`). DL7 calls it, under its own loader lock, and owns the acceptance test
DL5 names for `dlopen` itself: `dlopen_with_tls_under_a_refused_allocation_fails_and_loads_nothing` (`dlerror` says out of memory; the module is absent from `dladdr`).

**2027-01-02 (built: OD525).** `libos/src/dl.rs` and `libc/src/dlfcn.rs` over `dynload`; the contract is LIBOS-ABI "Loading while the program runs". The suite's
tests are `dlopen_*`, `dlclose_*`, `a_module_with_a_missing_dependency_*`, `lua_requires_a_c_module` and `sqlite_loads_an_extension`, with `libc/tests/c/dyn/dltest.c`
and its modules. The oracles are **second builds** of the two programs, `bin/lua-dyn` and `bin/sqlite3-dyn` (`scripts/build_dynamic.py`): `bin/lua` and `bin/sqlite3`
stay static until DL8, which makes these the programs. Closes with the epic's smoke.
- **For DL8:** when `lua` and `sqlite3` are dynamic, the `-dyn` builds and their names go; `init/build.rs`'s flags and `build_dynamic.py`'s become one list.
