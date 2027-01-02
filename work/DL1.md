---
id: DL1
kind: slice
title: "The dynamic loader in libos.so: PT_INTERP, the loader-service channel, DT_NEEDED, GNU hash and symbol versions, relocations, RELRO made read-only, init and fini arrays, libsys preloaded, the ABI-note rule"
area: libc
horizon: long
complexity: H
change_risk: H
epic: dynlink
blocked_by: [DL4, DL6]
refs: [DL0, DL4, DL5, DL6, OD423, OD128, OD141, KERNEL-V1-SPEC, USER-VIEW-SPEC, AC1b, MM8, MM9, S11-MMAP, OD454]
---

**History.** This item was "a dynamic loader and a dynamically linked C library (follow-on, after the freeze)", blocked by FZ1 (OD141).
On 2026-12-17 the owner moved it into the `dynlink` epic, and FZ1 now waits for the epic (OD423). Its library half is DL6, its `dlopen`
half DL7, and its acceptance check (a dynamically linked program that keeps running across a change of a server protocol it does not
know about) is DL9.

**The owner's rulings (OD423):**
- The loader lives **in `libos.so`**, as musl puts its loader in its libc.
- It finds libraries through a **loader-service channel** handed to each program in its startup message.
- **`dlclose` never unloads** (DL7).

## Today (research of 2026-12-17)

- `kcore::elf` refuses `PT_INTERP`, `DT_NEEDED`, symbol relocations and (until DL2) RELR. The kernel only starts static PIEs.
- The kernel starts the first thread with `a0` = arg, `a1` = bootstrap (the startup channel) and `a2` = libsys base, with every other
  register zero (`kernel/src/user/loader.rs:399-401`, `process_start`).
- `_start` calls `rt_start`. That checks the ABI note, then reads libsys.so's `.dynsym` by hand into a table (`rt::library`,
  `rt/src/lib.rs:203-345`): the seed of a resolver.
- The startup message (`proto::startup`: args, env, namespace, roles and handles) is written by the spawner (`rt/src/spawn.rs:540-565`).
- No `init_array` and no constructors are run today.

## The change

1. **Starting a dynamic program.**
   - The spawner (`rt::spawn`, the launcher, the shell) reads the program's `PT_INTERP`, which names `libos.so`.
   - It maps **`libos.so`**, a static PIE, shared exactly as DL4 maps any image, and starts the process at libos's entry.
   - It passes the **program's File with EXECUTE** (STR20; in early boot, the boot-image VMO) and the **loader-service channel** as two new startup roles (`ProgramImage`, `LoaderService`).
   - A static program starts as today.
2. **libos's entry:**
   1. relocates itself (RELR, before any relocated data is touched);
   2. sets up its own TLS and TCB (DL5);
   3. maps the program from `ProgramImage` (DL4's plan), with `MAY_WAIT` (STR21), as every image the loader maps: a File is refused without it. The wait is this process's own. **Take a File or a VMO**, by STR20's helper for the length: early boot hands out the boot-image VMO;
   4. loads the `DT_NEEDED` closure through the loader service;
   5. lays out static TLS;
   6. relocates every module;
   7. **makes every RELRO read-only for good** (OD446): unmaps it, maps it again from a duplicate narrowed to READ and MAP, and closes the writable handle, before any other code runs. The segments that are
      relocated are ordinary VMOs the loader fills from the file, as in DL4, never private copies of it;
   8. runs `DT_INIT_ARRAY` in dependency order;
   9. calls the program's entry with the startup state.
   - **`fini_array` runs at `exit`.**
3. **The loader service.** A channel protocol (`proto::ldsvc`):
   - `Load(name) -> a File with EXECUTE` (in early boot, the boot-image VMO with an offset and a length), or NOT_FOUND;
   - `Clone() -> new channel`, so a process can pass one on.
   - The spawner chooses the service, so **a child loads exactly what its launcher allows**, and a sandbox needs no `/lib`.
   - Implementations:
     - the **launcher's** default service, serving `/lib/<name>` from memfsd's exec form (DL4);
     - in **early boot**, one in `init` serving names from the boot-image VMO by offset, with EXECUTE (DL3);
     - the shell's spawns get the launcher's.
   - Requests are answered at once or with NOT_FOUND. Nothing waits on a timer (CONCURRENCY), and an unknown name is NOT_FOUND, never a wait.
4. **Resolution.**
   - Symbols are looked up through **`DT_GNU_HASH`** (build with `--hash-style=gnu`), in breadth-first load order (the ELF rule): the executable, then its `DT_NEEDED` in order.
   - **Symbol versions** (`DT_VERSYM`, `DT_VERNEED`, `DT_VERDEF`): a reference to `name@LIBOS_1` binds only to that version. A missing version is a load failure naming the symbol and the version: this is the ABI check for dynamic programs (step 6).
   - **Relocations:** `R_RISCV_RELATIVE` (RELR and RELA), `R_RISCV_64`, `R_RISCV_JUMP_SLOT`, `R_RISCV_GLOB_DAT`, and the TLS ones (`TLS_DTPMOD64`, `TLS_DTPREL64`, `TLS_TPREL64`).
   - All are resolved at load (`-z now`, no lazy binding), so every GOT and PLT page is in RELRO and read-only by the time the program runs.
   - An unknown relocation type is a load failure.
5. **libsys.so** becomes a preloaded module the loader knows by its `a2` base, with its symbols in the lookup. `rt::library`'s hand table goes.
   - libsys's symbols carry no versions: the additive `symbols-v1.txt` list remains its contract.
6. **The ABI-note rule** (AC1b, amended):
   - static programs and `libos.so` carry the kernel ABI note, checked as today;
   - a **dynamic program does not need it**: it depends on `libos.so`'s symbol versions, checked by the loader in step 4.
   - Other shared objects carry no note.
7. **Failure.** Any load failure (a library NOT_FOUND, a missing symbol or version, NO_MEMORY) ends the process with a `##LOAD` line naming the module and the reason, and an exit status the spawner reports. It never half-runs.

## Acceptance

- **Host:** the resolver and the relocation engine are pure functions over parsed images (`kcore::elf` or a new `elfload` crate):
  - GNU hash lookup against a reference built with `llvm-readelf`'s output on the corpus;
  - version binding;
  - each relocation type;
  - load order and init order on a diamond dependency;
  - a negative control: a missing version must fail.
- **Suite:**
  - `a_dynamic_hello_runs` (C and Rust);
  - `a_dynamic_program_with_two_libraries_runs`;
  - `a_missing_library_ends_the_load_with_its_name`;
  - `a_program_loads_only_what_its_loader_service_serves`: a sandboxed launch whose service refuses a library;
  - `relro_cannot_be_made_writable_after_load`: a store faults, `process_protect` is ACCESS_DENIED, and no handle in the process's table can write it.
- **Docs:** the startup roles in `proto::startup`; `proto::ldsvc`; the libos ABI document (DL6) gets the loader's contract.
- **Fable review.**

**2026-12-20 (OD433).** The startup message already carries DSC2's `Descriptors` role and SGN6's `Process` role: number `ProgramImage` and `LoaderService` beside them. The signal thread (SGN3) must not start before relocation is done, and `exec` (SGN9) starts an image by this loader's path.

**2027-01-02: the slices** (`docs/records/dynlink-plan.md`, which also says what of this ticket's text is out of date).
- **1A, the crate `dynload`**: pure and host-tested: the dynamic section, GNU hash (and `DT_HASH` for libsys), versions, the relocations, load and init
  order, static TLS offsets.
- **1B, `proto::ldsvc`, the two roles and the spawner's half: done** (OD522; this ticket stays open). `svc::aload` starts a program that names `libos.so` as
  the spawner's image of it (`rt::spawn::set_interpreter`; the launcher has it from `sessiond`) with `Role::ProgramImage` and `Role::LoaderService`;
  `Env::loader_service` answers none until 1E. The boot image holds `lib/libos.so`, memfsd shows `/lib/*` as 0755, and `check_pie.py` has the dynamic rule.
  The library has no loader yet: a dynamic program ends at once (1D).
  - **For 1D:** a boot-image program's `ProgramImage` is a read-only child of the kernel-sealed boot VMO, which carries no seals of its own, so `rt::spawn`'s
    `image_backing` would say to copy it. The loader maps text straight from `ProgramImage` (the starter's to vouch for; the pages are the parent's, so they
    are shared): it must not take `image_backing`'s answer.
  - **For 1D and DL8:** only a launcher `sessiond` starts holds the interpreter. The suite's launchers, `init` and the supervisors call no
    `set_interpreter`, and a dynamic program is `BadElf` from them.
- **1C, dynamic programs exist**: `crt1`, the build rules and the fixtures, `check_pie.py`'s dynamic rule (needs 6A).
- **1D, the loader in libos** (needs 1A, 1B, 1C and DL6's 6C): its own pull request and Fable review.
- **1E, the loader services: done** (OD523; needs 1B). `memfsd` serves `/lib` on its `LoaderService` channel (from `sessiond`), the launcher holds the other end and
  clones it for each dynamic program (`rt::spawn::set_loader_service`), and `rt::ldsvc` has the client (`ask`, `clone_of`) and the boot-image service (`serve_boot_image`).
  `Clone` carries the new channel's end.
  - **For 1D:** `Load` answers `len` bytes of the handle from `offset`: a File with EXECUTE (`memfsd`), or a read-only child of the boot image's extent (offset 0). The
    sandbox test's refusing service is a `proto::ldsvc::Libraries` of the suite's.
  - **For DL8:** nothing runs `serve_boot_image` yet: the daemons are static, and `init` starts it when one of them is not.

**2027-01-02 (slice 1A, `dynload`).** The pure half is the crate `dynload` (parse, lookup, binding, relocation, load and init order, static TLS).
RISC-V has no `R_RISCV_GLOB_DAT`: a GOT word is `R_RISCV_64`. "A reference to `name@V` binds only to that version" is taken to the letter: an
unversioned definition ahead in search order does not interpose on it (glibc and musl would let it).

**2027-01-02 (slice 1C, dynamic programs exist).** `libc/crt/crt1.S` jumps to `__libos_start_main`. `scripts/build_dynamic.py`, run by `scripts/user_cargo.sh build` after `libos.so`
is built (not `init/build.rs`: cargo links only what rustc makes, and a build script also runs where there is no library), makes `bin/cdyn`, `lib/libdyna.so`, `lib/libdynb.so` and
`bin/oshello-dyn`, and holds them to `check_pie.py --fixtures`. `cdyn` must print `libc/tests/c/dyn/cdyn.expected`, which is what a host's own loader prints: slice 1D's suite test
compares it. In the boot image a shared object other than `libos.so` carries no ABI note.

**2027-01-02 (slice 1D, the loader: OD524).** `libos/src/loader.rs` over `dynload`; the contract is LIBOS-ABI "The loader". The suite's tests are the
`a_dynamic_*`, `a_missing_library_*`, `a_program_loads_only_*`, `relro_cannot_*`, `a_librarys_thread_local_*` and `a_load_refused_*` ones, with the
programs `dyntest` and `dynmissing` (`libc/tests/c/dyn/`). Closes with the epic's smoke.
- **For 1E's wiring and DL8:** the suite starts dynamic programs with the boot-image service on a thread of its own and `rt::spawn::set_interpreter`;
  a launcher started by `sessiond` starts them with `memfsd`'s.
- **Not measured in 1D** (the plan's private-page and risk notes): the shared lock of libos's VMO family, and spawn time of a dynamic program
  (`spawn_bench.py` times static programs in the interactive session): there are no dynamic programs there until DL8, which measures both.
- **For DL7:** the loader keeps the module list nowhere: `dlopen` needs it kept (the objects, bases and TLS slots `load` builds).
