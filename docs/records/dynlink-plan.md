# Plan: DL6 then DL1 on `epic/dynlink` (a planner's report, 2027-01-02)

Recorded with DL6's slice 6A. The text below is the planner's, as advice taken before anything was built: read it against the code, and read `work/DL6.md` and
`work/DL1.md` for what was adopted. Its section 7 is wording proposed to the owner; no spec was changed.
# Plan: DL6 (libos.so) then DL1 (the loader) on `epic/dynlink`

Read-only planning against `origin/epic/one-table` (6e4890bc8). Nothing was built or booted. Every toolchain statement below is from reading, not from a link; slice 6A exists to test them.

## 1. Are the prerequisites really done?

| Prerequisite | State in the tree | Verdict |
|---|---|---|
| FA5 (rt on falloc) | Closed 2026-12-20, PR 1341. No file in `rt/src` declares `extern crate alloc`. | Done for `rt`. |
| FA0 to FA13 | Closed; `scripts/alloc_check.py` is strict; the not-yet list is gone. | Done. |
| DL2 (toolchain) | `targets/riscv64gc-unknown-riscv-os.json` has `dynamic-linking`, `has-thread-local`, full RELRO; build-std in `init/.cargo/config.toml`. | Done. |
| DL3, DL5 | Closed. `rt/src/tls.rs` has the TCB below `tp`, `add_module` and `__tls_get_addr`; layout in `kshared/src/tls.rs`. | Done. |
| DL4 | Code slices A to F are in. `work/DL4.md` stays open only for the OD447 spec amendment, which waits for the owner. | Code done; **`work.py` will still show DL1 as blocked** (`blocked_by: [DL4, DL6]`). |
| OT1 to OT7 | All merged into `epic/one-table` (#1743 to #1752). OT0 to OT7 are still open items. | **Not in `main`**: `origin/main` contains neither `shared-images` nor `one-table`. |

**DL6's `blocked_by: []` is right for FA5, DL2 and DL5, but wrong in two ways.**

- It depends on `one-table` reaching `main` (its own premise: "`LIBOS_1` has no standard stream by role"). It should name OT0 until then.
- **The C library is not on falloc.** FA5's title says "tools and libc follow"; what happened is that libc was adapted to rt's new signatures. `libc/src/lib.rs` still has `extern crate alloc` (about 125 use sites in 26 files). So do `cfmt`, `fdtable`, `fdbundle`, `mapcore`, `pathres`, `pregex`, `resolve`, `unixshim`, `waitcore` and `dns`. `rt`'s `bundle` feature pulls `fdbundle`.
  - This does not block building `libos.so`.
  - It does contradict DL6's "no call allocates without being able to say no" for the C surface, and DL8 item 5 ("FA2's check must see `libos` in the daemons' closure and require it to be alloc-free").
  - No ticket covers it. It is owner question Q3 below.

## 2. What in the tickets is out of date

**DL6**
- Sizes: libc is about 46,000 lines with 613 `#[no_mangle]` (the ticket says 17,800 and 485), plus `.globl` symbols in `global_asm!` (`fork`, `setjmp`, `__os_sigstub` and others).
- 33 of the exports are test hooks (`libc/src/testhooks.rs`, `__os_*`, "not an interface of the library"). They would land in `LIBOS_1` as written.
- `rt::offload` and `rt::direct` no longer exist. `rt::resolve` is the crate `resolve`. The line references (`fd.rs:406,458`) are stale.
- The TCB singleton is already in `rt::tls`, with libc's `Posix` and `SignalState` inside it.
- **The `os_*` list predates one-table.** It names a parallel file, net and spawn surface (`os_open`, `os_read`, ...). Since OT2, native commands use the C calls through `libc/src/native.rs` (safe Rust over `open`/`read`/`write` on the one table). A second file surface would be a second path around the one table. See Q1.
- "crate-type `cdylib`" with our own version script: rustc passes its own anonymous version script for a cdylib, which probably cannot be combined with a `LIBOS_1` node. A `bin` with `-shared` (libsys's trick) probably fails too, because our target is PIE and rustc would add `-pie`. See slice 6A.
- `kshared::elf` (not `kcore::elf`) refuses any dynamic tag outside a short list (`kshared/src/elf.rs:602-604`). A `libos.so` with `DT_SONAME`, `DT_VERDEF`, `DT_VERSYM` would be refused by every spawner today.

**DL1**
- `kcore::elf` is `kshared::elf` (FA3). `rt::library` is `rt/src/lib.rs:237-422`; `rt_start` is at :2770.
- Step 2.1 "relocates itself" contradicts step 1 "maps `libos.so`, a static PIE, exactly as DL4 maps any image": DL4's mapping already applies the relative relocations in the spawner and hands over RELRO read-only. See Q2.
- Item 5 "`rt::library`'s hand table goes": libos and `init` are static PIEs that nobody resolves symbols for, so they still need it. libsys's linker script also discards `.gnu.hash` (it keeps `.hash`), so the loader must take `DT_HASH` or a scan for that one module.
- The ticket has the launcher serve the loader service. The launcher is one thread that must never wait on a client; see Q5.
- Missing from the acceptance list: `fork` and `exec` of a dynamic program, a `_Thread_local` in a dynamic program and in a library, `##TRACE` across two modules, and copy relocations (section 5).
- `kernel/build.rs:118-127` panics on any program without the ABI note, and `scripts/check_pie.py` fails on any `PT_INTERP`. Both need the dynamic rule.
- Starters: there is one place to change. Every start goes through `svc::aload` (`spawn_sync` for init, supervisors, sessiond and the suite; `Machine` for the launcher). C programs and `exec` go through the shell's spawn service to the launcher.
- The launcher already re-encodes the startup head to add roles (`with_clock`, `launcher.rs:474`), so adding `ProgramImage` and `LoaderService` has a precedent. Free role numbers: 71 and 72.

## 3. Branch

The working agreement cuts an epic from `main`, and `main` lacks `one-table`. Recommended: cut `epic/dynlink` from the tip of `origin/epic/one-table` (it contains `main`) and merge `main` in once `one-table` lands. `one-table` merges with a merge commit, so history stays shared and nothing is rebased. This is Q0 for the coordinator.

## 4. Slices

Cap of three engineers. `suite.rs` (92,000 lines) is touched by several slices; each adds its own tests, as OT0 arranged.

### Wave 1: three in parallel, no dependencies

**6A. `libos.so` builds, and its checks exist (the risk spike).**
- New package `libos/` with its own `.cargo/config.toml`, like `daemons/`. It builds a `staticlib` of rt, oslibc, core, alloc and compiler_builtins, then one explicit `rust-lld` step, as `libsys/src/build.rs` runs its own link.
  - Link flags: `-shared -soname=libos.so --whole-archive -z relro -z now -z text -z pack-relative-relocs -z separate-code --hash-style=gnu -Bsymbolic --gc-sections --version-script=libos/libos.map -e _start`.
  - Fallbacks if the staticlib route fails: cdylib with rustc's script replaced, then a link stub.
- `libos/symbols.txt` (`name@LIBOS_1`), seeded from today's exports. `libos.map` is generated from it.
- `scripts/check_libos.py` with `--self-test`:
  - `.dynsym` equals `symbols.txt`;
  - no Rust-mangled export;
  - only relative relocations;
  - no `PT_TLS`;
  - `.note.sysabi` present;
  - `DF_BIND_NOW`;
  - **the private-page budget**: writable `PT_LOAD` memory size in pages (RELRO, data, bss) is at most the number in `libos/budget.txt`.
- `kshared::elf` tolerates `DT_SONAME`, `DT_SYMBOLIC`, `DT_VERSYM`, `DT_VERDEF`, `DT_VERDEFNUM`.
- Wiring: `scripts/user_cargo.sh` builds `libos` first; Makefile feature gate; `Cargo.toml` profiles.
- Files: `libos/**`, `scripts/check_libos.py`, `scripts/user_cargo.sh`, `Makefile`, `kshared/src/elf.rs`, `kshared/tests/elf_loader.rs`, `Cargo.toml`.
- **Fails first:**
  - the `kshared` host test `a_self_contained_shared_object_parses` (refused `Dynamic` today);
  - `check_libos.py --self-test` plants a removed export, a Rust-ABI export, a symbolic relocation and one page over budget, and each must fail;
  - `make feature` fails on the missing `libos.so` until the build lands.
- Record in the PR: file size, text pages, private pages.

**6B. The surface is audited before it is listed** (libc only; no file shared with 6A).
- Test hooks move to a `LIBOS_PRIVATE` node (Q4). Internal asm helpers become local.
- `scripts/check_libc_surface.py`: every public export is declared in `libc/include`, and the reverse.
- Layout check for `sigaction`, `ucontext`, `siginfo`, `msghdr`, `fd_set`, `epoll_event`, `stat`: a generated C file of `_Static_assert`s against Rust `size_of`/`offset_of`, compiled into `ctest`.
- SGN2's depth guard on every public entry that takes a libc lock.
- Files: `libc/src/**`, `libc/include/**`, `libc/tests/c/layout.c`, `init/build.rs`, the script.
- **Fails first:** the script run on today's tree lists the undeclared and the hook symbols; a planted wrong offset fails the ctest build.

**1A. The crate `dynload`** (pure, `no_std`, `forbid(unsafe_code)`, falloc; host only).
- Contents: dynamic-section parse; GNU hash, with `DT_HASH` for libsys; `VERSYM`/`VERNEED`/`VERDEF` binding; the relocation engine (`RELATIVE`, `64`, `JUMP_SLOT`, `GLOB_DAT`, `TLS_DTPMOD64`, `TLS_DTPREL64`, `TLS_TPREL64`; anything else, `COPY` included, is an error); breadth-first load order; init order; static TLS offsets through `kshared::tls`.
- Corpus: small `.so` files built in the test by the pinned toolchain, as `libsys/tests/built.rs` does. Oracle: `llvm-readelf` (the `llvm-tools` component).
- Files: `dynload/**`, `Cargo.toml`, the Makefile test lists.
- **Fails first:** the ticket's host list (lookup against readelf, version binding, each relocation type, a diamond's load and init order, a missing version fails), plus a failalloc sweep and a mutation fuzz that never panics.

### Wave 2: three in parallel

**6C. One start, the `os` crate, and a program built on it** (needs 6A and 6B).
- One exported start, `__libos_start_main(main, ...)`, called by a static `_start` shim. Static programs link the same code as an rlib.
- Private-page levers, then the budget is set to the measured figure: `-Zlocation-detail=none` for the libos build only (Q6); `oslibc::sig::TABLE` out of `.bss`.
- `os/`: static `no_std` crate. `extern "C"` declarations checked against `symbols.txt`; safe `File`, `Socket`, `Child`; a `#[global_allocator]` over the library's heap; a panic handler; `entry!`. `libc/src/native.rs` is its seed.
- `os.h` generated from the list.
- New package `apps/` holding `oshello`, whose dependency closure is `os` alone.
- `docs/reference/LIBOS-ABI.md`.
- **Fails first:**
  - host test "`os`'s declarations equal `symbols.txt`" with a planted mismatch;
  - a closure check that `apps/` has no `rt`, `proto` or `svc`, with a planted import;
  - suite test `a_program_built_on_os_alone_runs` (static).
- Fable review for DL6 follows this slice.

**1B. `proto::ldsvc`, the two roles, and the spawner's half** (needs 6A).
- `proto/src/ldsvc.rs`: `Load(name)` answers a handle with offset and length, or NOT_FOUND; `Clone`.
- `Role::ProgramImage = 71`, `Role::LoaderService = 72`.
- `svc::aload`: on `PT_INTERP` equal to `libos.so`, it loads the interpreter's image in the program's place, appends the two roles, and checks the interpreter's ABI note. Any other interpreter is refused.
- `rt::spawn` and the launcher hold an `ImageRef` for `lib/libos.so`.
- `kernel/build.rs` puts `lib/libos.so` in the image and applies the note rule per kind.
- `check_pie.py` accepts a dynamic program (interpreter, `DT_NEEDED`, versions from `LIBOS_*` only) and refuses a copy relocation.
- memfsd shows `/lib` as 0755.
- **Fails first:**
  - proto codec and fuzz tests;
  - `svc/tests/aload.rs`: `a_program_with_an_interpreter_starts_the_interpreter_with_two_more_roles` and `an_unknown_interpreter_is_refused` against the fake `Env`;
  - the `check_pie` self-test cases.

**1C. Dynamic programs exist** (needs 6A; whoever is free first, usually 6B's engineer).
- `crt1` for C; build rules in `init/build.rs` for a dynamic C program and two test libraries (a diamond, one with `_Thread_local`).
  - C flags: `-fPIC` or `-fno-direct-access-external-data`. Link flags: `-z nocopyreloc --dynamic-linker=libos.so`.
- `apps/oshello` linked dynamically.
- All in the boot image under `bin/` and `lib/`.
- **Fails first:** the extended `check_pie.py` on the built directory must report each fixture's interpreter, needed list and version needs, and fails while the rules are absent.

### Wave 3

**1D. The loader in libos** (needs 1A, 1B, 1C, 6C). One engineer, its own PR, Fable review.
- At libos's start, with a `ProgramImage` role present:
  1. map the program into its own process with `svc::aload`'s steps (text and rodata from the File with `MAY_WAIT`; RELRO and data copied by read request);
  2. load the `DT_NEEDED` closure through the service;
  3. lay out static TLS;
  4. relocate;
  5. make each RELRO read-only by the narrowed duplicate and close the writable handle;
  6. run the init arrays;
  7. call the entry.
- Also: `fini_array` at `exit`; libsys registered as a module by its `a2` base; `##LOAD <module>: <reason>` and the exit status (Q7); `##TRACE` per module, with `kernel.syms` gaining libos's map; the signal thread starts only after relocation.
- The loader's closure (`dynload`, `svc`, the libos core) becomes a second root of `alloc_check.py`.
- **Fails first** (each watched failing with one `make kquick` and `OS_SUITE_ONLY`):
  - the ticket's five suite tests;
  - `a_dynamic_program_forks_and_execs`;
  - `a_librarys_thread_local_is_per_thread`;
  - `a_load_refused_for_memory_ends_with_its_line` (failalloc).

**1E. The loader services** (parallel with 1D; needs 1B).
- One helper that serves `ldsvc` from a directory of Files, used by memfsd over `/lib` (Q5).
- One helper that serves it from the boot-image table, used by `init`. The wiring is exercised by a suite test now, and by the daemons at DL8.
- The launcher Clones one channel per child. The suite's refusing service backs the sandbox test.
- **Fails first:** a host model test of the helper (unknown name is NOT_FOUND at once; no timer: the existing `no_timer_poll` pattern in `svc/tests`); suite `the_boot_image_service_serves_by_offset`.

**Close.** Measurements in the PR: private pages per process, `scripts/spawn_bench.py` before and after, boot image size. Reference docs. `work/` notes. No smoke is started by the engineer.

## 5. Risks

- **The link recipe is unverified.** If the staticlib-plus-lld route fails, 6A's fallbacks cost days, not a redesign. Nothing else should start on libos's build until 6A is green.
- **Private pages.** DL4 charges RELRO and data-plus-bss whole at creation, so every process pays libos's entire writable size whether it touches it or not.
  - Today a C-start program has about 28 such pages: 12 of panic locations, 5 of `sig::TABLE`.
  - After DL8 each of roughly 33 system processes would pay it: about 3.7 MiB of 256 at 28 pages, and about 2 MiB at 16.
  - The daemons pay more than now, because they link only rt today. Hence the budget check in 6A and the levers in 6C.
- **The image grows until DL8.** `libos.so` (every export kept, so perhaps 1 to 1.5 MiB in a debug build; not measured) and the fixtures are added while every program is still static. The saving of about 300 KB per C program comes only at DL8.
- **OD422.** The loader will run in every daemon's start after DL8.
  - It must be falloc throughout; a refusal is a startup abort (`##LOAD`), which OD422 (5) allows.
  - The libc half of libos links alloc (Q3).
  - Daemons link `rt` statically today. If libos also contains `rt`, there would be two heaps and two TCBs. DL8 must move the server runtime onto the C seam; 6C's single start and heap exports are what make that possible. It is not DL6 or DL1 work, but the surface must not preclude it.
- **`-Bsymbolic` and copy relocations.** libos binds its own symbols, so a copy relocation of `environ` or `stdout` in a program would split the variable in two. `-z nocopyreloc` makes it a link error and the loader refuses `R_RISCV_COPY`. A program that defines its own `malloc` does not replace the library's; record that in LIBC-GAPS.
- **Shared lock.** Every process faults libos's text through one VMO family's lock (OD512 measured 45% of takes found held with four programs at four harts). Measure again in 1D.
- **Spawn time** rises by symbol binding under `-z now`. Measure with `spawn_bench.py`.

## 6. Questions the owner would want a say in, with recommendations

- **Q0. Branch base.** Cut from `epic/one-table`'s tip now; merge `main` when it lands.
- **Q1. Is the Rust surface a second API or POSIX with safe types?** Recommended: the `os` crate wraps the C exports (one table, one set of signal and cancellation rules, as OD498 intends). `os_*` exports exist only where POSIX has nothing: startup handles by name, launch, debug print and panic, a File for a path. The ticket's list becomes a ceiling, not a to-do. This removes most of DL6's new code.
- **Q2. Who relocates libos itself?** The spawner, as for any static PIE. libos is linked `-Bsymbolic` so it has relative relocations only, which `check_libos.py` enforces. No self-relocating start, and libos's RELRO is read-only from its first instruction.
- **Q3. Must the C library be alloc-free, and do daemons run its start?** Recommended: no to both.
  - libos has two layers in one file: an alloc-free core (start, heap, TLS, loader, startup) checked by `alloc_check.py` as a second root, and the C library.
  - Daemons keep a native start that never enters the C layer.
  - DL8 then checks that a daemon imports only core-tagged symbols.
  - The alternative is converting about 46,000 lines and ten crates to falloc, which is an epic of its own.
- **Q4. Test hooks.** A `LIBOS_PRIVATE` version node, listed apart and exempt from "only grows" (glibc's `GLIBC_PRIVATE`), so tests run against the shipped library.
- **Q5. Who serves the default loader service?** memfsd, over `/lib`, which answers at once; the launcher only clones a channel per child. The ticket's version (the launcher serves) makes the one-threaded launcher forward to memfsd on every load.
- **Q6. The page budget.** Build libos alone with `-Zlocation-detail=none`: its panics lose file and line, and `##TRACE` (OD510) still says where. Set the budget to what 6C measures; a rise needs its line changed in the same PR with the reason, as the `or_abort` table works. Expect about 16 pages; not measured.
- **Q7. A failed load's exit status.** -3004, beside `EXIT_ABI_MISMATCH` (-3003); the C library's `wait` shows it as 127, as Linux's loader does.
- **Q8. No interposition.** A program cannot replace libos's own `malloc` or hook its internals. Safer and simpler than musl's rule; one known limit for ports.
- **Q9. The interpreter's name.** The bare name `libos.so`, asked of the spawner's own source, never a path, so a sandbox needs no `/lib`.

## 7. Spec sentences to draft for the owner (no spec file touched)

The 2026-12-17 amendments already say: the spawner starts `libos.so`, which loads the program; the loader service; versions that only grow; no ABI note for a dynamic program. Still needed:

1. **S4-SPEC section 5:** the roles `ProgramImage` and `LoaderService`, and that a program without the second loads nothing beyond its interpreter.
2. **S4-SPEC:** the loader-service protocol. `Load` answers a File with EXECUTE or an extent of the boot image, or NOT_FOUND at once; `Clone`; it never waits.
3. **KERNEL-V1-SPEC:** the loader does for the program and each library what OD447's pending text says a spawner does (text mapped with `MAY_WAIT`, RELRO and data copied, RELRO read-only before any code of that module runs). The 2026-12-17 third amendment still says "private children, sealed".
4. **USER-VIEW-SPEC:**
   - a failed load ends the process before any of its code runs, with its line and status;
   - `LIBOS_PRIVATE` is no interface;
   - no copy relocations and no interposition;
   - POSIX calls report through `errno`, and `os_*` calls return a status.
5. **OS-ARCHITECTURE sections 14 and 16:** the crates `libos`, `os`, `dynload` and the package `apps`; and, if Q3 is accepted, that daemons use libos's core layer only.
6. **S7-SPEC:** C programs link `crt1` and `libos.so`.

### Critical Files for Implementation
- rt/src/lib.rs (`_start`, `rt_start`, `library`, the ABI note, the panic handler)
- libc/src/start.rs (`run_main`, the start to unify; with `libc/src/native.rs` as the seed of `os`)
- svc/src/aload.rs (the one place every starter loads an image; with `rt/src/spawn.rs`)
- kshared/src/elf.rs (the strict parser that refuses `PT_INTERP` and unknown dynamic tags)
- init/build.rs (program link flags and the C builds; with `kernel/build.rs` for the boot image and the ABI-note rule, and `scripts/check_pie.py`)
