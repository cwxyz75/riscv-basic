# The C ABI of `libos.so`

`libos.so` (DL6, OD423) is the one shared object of user space: the native runtime, the C library and (DL1) the loader. What programs compile against is
its C ABI. Changed in place with the code.

## The list

`libos/symbols.txt` is every export, as `name@NODE`. The build fails (`scripts/check_libos.py`, run by every user build) unless the built `.dynsym` is
exactly that list.

- `LIBOS_1` is the interface. It is not released yet, so a line that `released.txt` does not hold may still move or go; once released it only grows, and a later addition may open
  `LIBOS_2`. An export is never changed in place: a new meaning is a new name or a new version.
- What a release fixes is in `libos/released.txt` too (until a release, only the names a stored program in the tree binds): the build fails if a line of it left `symbols.txt` or moved.
- The check sees names, not signatures: a `#[no_mangle]` function with Rust's ABI would pass it. An export is `extern "C"`.
- `LIBOS_SYSTEM` is the system surface, for the dynamic programs of the system set alone ("The system set"). No interface: version-locked to the boot image.
- `LIBOS_PRIVATE` is the library's test hooks. No interface: they may change and go, and a program that is not a test of the library binds none.
- A C name the library defines and does not export is in `libos/local.txt`. No Rust-ABI name is exported.
- A Rust program declares exports only in `os/src/ffi.rs`; `scripts/check_os.py` fails a declaration that the list does not have at `LIBOS_1` or whose
  signature is not the library's.

## Two families of call

- **The C calls** (`libc/include/`): POSIX and C, with their own conventions (`-1` and `errno`, or an `errno` value as the result, as each one's standard
  says). They are most of the surface, and what a Rust program uses through `os`: one descriptor table, one set of signal and cancellation rules.
- **The `os_*` calls** (`libc/include/os.h`, generated from the definitions): only what POSIX has no call for. One that can fail answers a status, 0 or
  negative; none returns a Rust type or unwinds.

| Call | What it does |
|---|---|
| `__libos_start_main(main)` | The one start of a program: below. Never returns. |
| `os_panic(text, len)` | `##PANIC user program: <text>` and the `##TRACE` line, exit status 101. Never returns. |
| `os_debug_print(text, len)` | Writes to the kernel's debug output. A program without the debug resource is refused. |

Beyond POSIX, three behaviours of the C calls (no export of their own):

* `open` with `O_NOFOLLOW_ANY` (macOS's) answers `ELOOP` for a symbolic link anywhere in the path.
* `bind` and `listen` on a port below 1024 use `/svc/net-priv` when the program's view has it; without it the stack refuses (`EACCES`).
* `getaddrinfo` takes `RESOLVER=ADDR:PORT` (the server) and `RES_OPTIONS=timeout:N attempts:M` (the most it waits, at 12 s at most) from the environment.

## Buffers and ownership

- A buffer is the caller's: a pointer and a length, read or written during the call and not kept, unless the call's standard says it is kept (`putenv`,
  `setvbuf`).
- What the library allocates for a caller has its own free (`freeaddrinfo`, `closedir`, `globfree`, `regfree`), or is freed with `free`.
- A handle is opaque: a descriptor number, a `FILE *`, a `pthread_t`. Kernel handles and the protocols are inside the library.
- A failure to allocate is an answer (`NULL`, `ENOMEM`), never an abort.

## The Rust crate

A `File` and a `Socket` that `os` opens are close-on-exec: of those, a child gets only what `Child::spawn` is told to give it (beside descriptors 0 to 2 and the
working directory). A descriptor the program was itself given stays inheritable, as in C.

## The programs of `init/`

An ordinary program is written on `os` and lives in `apps/`: its dependencies reach no protocol (`scripts/check_os.py`). These stay in `init/`, and the
check fails unless they are exactly the programs of `init/src/bin/`:

| program | why it is not written on `os` |
|---|---|
| `suite` | test: speaks every protocol to test the servers; the kernel starts it first in a test boot |
| `abi_conformance` | test: the kernel's ABI, call by call |
| `kfuzz` | test: random kernel calls |
| `crash` | test: misbehaves towards the kernel and the servers on purpose |
| `hello` | test: drives the launcher's and the process service's protocols and takes resources for the suite |
| `probe` | test: speaks the file and spawn protocols to check what a program's view lets it do |
| `bomb` | test: exhausts kernel objects |
| `ipchog` | test: exhausts channel and port room |
| `initdemo` | test: compiles the session manager's code and drives it |
| `waitkid` | test: reads its startup message and streams as the kernel ABI gives them |

## The tools of the system set

`systools/` holds the programs that are no daemon and speak a service's protocol. `scripts/check_os.py` fails one that is not listed here.

| program | why it is of the system set |
|---|---|
| `sh` | the shell speaks the launcher's and the session's protocols |
| `ping` | ICMP echo is the network service's protocol, and `libos.so` has no socket for it |
| `netinfo` | reads the network service's interface state, for which `libos.so` has no call |

## Which programs are dynamic

Every program is a dynamic program, `libos.so` its interpreter, but for the ones `scripts/static_programs.txt` lists with their reasons: `init`
(`sysinit/`), which the kernel starts before there is any loader service, and the tests of `init/` above, which are written on `rt`.
`scripts/check_pie.py --linkage`, which every user build runs, fails one that is on the wrong side or a line of the list that names no program.

The C programs, `ctest`, `forkbomb` and the ports, are compiled by `init/build.rs` and linked by `scripts/build_dynamic.py`: `libc/crt/crt1.S`, the
program's archive, `libos.so` and the compiler's builtins. A program of `apps/` is linked by cargo against `libos.so` (`apps/build.rs`).

## The start

A program's entry calls `__libos_start_main(main)` once, with nothing of the library run before it. The call reads the startup message and the descriptor
bundle, sets up the environment, the descriptor table (0 to 2 are never empty) and signals, calls `main(argc, argv, envp)` and `exit`s with its answer. A
second call ends the process. The startup message arrives once: what reads it before the start (the loader) leaves it with `rt::startup::hold`.

In a dynamic program the call also runs the init arrays, once the library is set up and before `main`, and `exit` runs the fini arrays after the
`atexit` handlers ("The loader").

A dynamic program's `_start` is only that call (`crt1` for C, `os::entry!` for Rust; a program of the system set is the exception, below). A static program's entry is `rt`'s, which calls the same code.
A dynamic C module is linked with `libos.so` and then, as a static archive, the compiler's builtins (`__multi3`, quad-precision arithmetic), which the library
does not export (`scripts/build_dynamic.py`).

Panics inside the library have no file and line (`-Zlocation-detail=none` on the library's build): the `##TRACE` line says where.

## The system set (DL8 8C, OD532)

A dynamic program of the system set (every daemon of `daemons/`, and the tools of `systools/`) runs under `libos.so` and links `rt`, `svc` and `proto`
statically (the `system` feature of `rt`). A daemon and `sh` enter at `rt`'s own `_start` (`rt/src/system.rs`), which calls `app_main`, never
`__libos_start_main`: the C library's signal thread, descriptor table and working directory are never made for them. `ping` and `netinfo` start as C
programs do, so that their standard streams are the library's descriptors: `app_main` asks for its `/svc` handle (`__libos_sys_namespace`), then calls
`__libos_start_main`, and writes through `os`. Their own calls of the network service are outside the library's signal machinery, so such a tool installs no
handler and uses no cancellation. What a process has one of is the library's, reached through `LIBOS_SYSTEM`
(declared by `rt::system_surface!`, defined by the crate `rtcore`, which does not depend on the C library):

| name | what it is |
|---|---|
| `__libos_sys_alloc`, `__libos_sys_free`, `__libos_sys_realloc` | the process's heap (`rt::heap`), the program's global allocator; null is no memory |
| `__libos_sys_startup` | moves out the startup message the loader read (an `rt::startup::Env` of the same build), once |
| `__libos_sys_namespace` | the handle of a namespace entry of the held startup message, asked before the C start takes the message (`ping`, `netinfo`) |
| `__libos_sys_libsys_base` | where `libsys.so` is mapped, for the program's own table of entry points |
| `__libos_sys_panic` | `rt::die`: the `##PANIC` line and a `##TRACE` line that names the program's frames as a module; exit 101 |

The program's own `rt` has no thread registry: a program of the system set makes no thread (`rt::tls` is not in its build, so one that needed to would
not compile, and the surface would gain the call). It keeps one set of file message buffers for the process, not one per thread.

Held by: `check_pie.py` (`SYSTEM_PROGRAMS`: `libos.so` alone in `DT_NEEDED`, every undefined symbol at `LIBOS_SYSTEM`, `mem*` at `LIBOS_1` apart, and no
init or fini array, which nothing would run; `C_START`, `ping` and `netinfo`, may bind `LIBOS_1` too; no other module binds `LIBOS_SYSTEM`);
the suite's `a_daemon_linked_dynamically_serves_and_refuses_for_memory` (the panic's `##TRACE` too);
`check_libos.py` (the names at `LIBOS_SYSTEM` are exactly `rtcore`'s); `alloc_check.py` (`rtcore`'s closure is a root, without the C library).

## A server's protocol is not the ABI

What a program binds is the names and versions above; the protocols are the library's, and change with it. The suite's
`a_stored_program_survives_a_changed_file_protocol` (DL9) holds it: a dynamic program built once and committed (`tests/dyncat/`) still reads a file under a
`libos.so` and a `memfsd` whose file protocol was changed incompatibly (`proto`'s `variant` feature: `OPEN` and `READ` renumbered, `a` moved before
`rights`; a read of `memfsd`'s regular files goes through the File `OPEN` gives, so the suite meets the change in `OPEN` and
`proto/tests/variant.rs` holds the wire form of both), while the same source linked statically is refused. The names the stored program binds are in `libos/released.txt`.

## The loader

`libos.so` is the interpreter of a dynamic program (`PT_INTERP`). Its starter maps and relocates it as any static PIE and gives it two roles:
`ProgramImage` (the program, from its first byte) and `LoaderService` (`proto::ldsvc`). It runs on the process's one thread before any code of the
program (`libos/src/loader.rs`; the pure half is the crate `dynload`).

- **Which `libos.so` (DL8, OD531).** The one its starter holds (`rt::spawn::set_interpreter`: the launcher, for its clients' programs). A starter that
  holds none and starts a program that is an entry of a boot image (`rt::spawn`'s one-shot calls: `init`, `sessiond`, `netsup`, `volmgr`, `devmgr`) takes
  that image's `lib/libos.so`; from an image with none, and for a client's File or VMO, the start is refused (`BadElf`).

- **What it maps.** The program, then the `DT_NEEDED` closure, breadth-first, each library asked of the service by its bare name. `libos.so` and
  `libsys.so` are there already and never asked for. A program with no `LoaderService` loads nothing else. Code and read-only data are mapped from
  the image itself (so they are shared); data and RELRO are new memory, read from it. Every image is mapped with `MAY_WAIT`.
- **Binding.** Symbols are searched in the program, the libraries in load order, `libos.so`, `libsys.so`; a versioned reference binds only to its
  version. Every relocation is made at load. There is no interposition on the library's own calls (`-Bsymbolic`).
- **RELRO** is mapped again through a handle without WRITE before any code of the program runs: the mapping cannot be made writable, and no handle of
  its memory is left.
- **TLS.** The program and its libraries have static TLS, in load order, the program first; each thread is made with every module's initial image.
- **Init and fini.** The program's `DT_PREINIT_ARRAY`, then each module's `DT_INIT_ARRAY` after those of what it needs, the program last, each called
  with `argc`, `argv`, `envp`; the fini arrays at `exit` (a return from `main` included), in the reverse order, each from its end, each function once,
  of the modules whose turn to initialise has come. Not run by `_exit`. `DT_INIT` and `DT_FINI` are refused.
- **A load that fails** (a library not served, a symbol or a version missing, a module the loader refuses, no memory) ends the process with exit
  status -3004 (`rt::EXIT_LOAD_FAILED`; the C library's `wait` shows 127), and `##LOAD <module>: <reason>` on the debug output. For any reason but
  memory the program's standard error also gets `<program>: cannot load: <module>: <reason>`. No code of the program or its libraries has run. The standard
  error line needs the library's own start; if that cannot be had (a job with no room left), the status is the start's and only `##LOAD` is said.
- **`##TRACE`** (also of a module `dlopen` loaded) writes a return address in the program or a library of it as `<module>+<link address>`; the program's name there is the base name of `argv[0]`, so a
  program started under another name than its file's has its addresses unnamed.

## Loading while the program runs (`<dlfcn.h>`, DL7)

The contract is `dlfcn.h`'s; the code is `libos/src/dl.rs` (what loads) and `libc/src/dlfcn.rs` (the calls). In a static program every `dlopen` fails.

- **Where a module comes from.** A name with a `/` is a file of the process's own namespace, opened for execution (a connection without the
  EXECUTE right gives a File that cannot be mapped as code, and the load fails); two paths of one file are one module (a library of the program's start, or
  the program, opened by a path is not known to be that file and is mapped a second time, with data of its own: ask for it by its bare name). A bare name is asked of the
  loader service, as a `DT_NEEDED` is; a module already loaded under it, or saying it in its `DT_SONAME`, is not asked for again. A library's
  `DT_NEEDED` names are bare, and asked of the service whatever named the library.
- **Binding** is the start's: the global scope first, then the load's own (the module and what it needs, breadth-first), every relocation at the
  load, RELRO sealed before any of its code runs. `RTLD_GLOBAL` adds the load's scope to the global one; `RTLD_LOCAL` (the default) does not.
- **Lookup.** `dlsym` of a handle searches its scope; of `RTLD_DEFAULT`, or of the program's handle, the global scope; `RTLD_NEXT` what follows the
  caller's module in the global scope, or, for a module that is not in it, in the scope of the load that brought it. A failure is `dlerror`'s, once,
  per thread (cut at 255 bytes).
- **TLS.** A loaded module's thread-local storage is dynamic: every thread there is, and every later one, has its block, from the one allocation that
  the load makes before the module can be referred to. A module built with initial-exec TLS of its own (or of another loaded module) is refused.
- **Constructors** run in `dlopen` before it returns, each after those of what it needs, with no lock of the loader's held. One that loads a module
  itself runs it there; while one thread runs constructors, a `dlopen` on another that has any still to run or to wait for waits for all of them (so a
  constructor that joins a thread doing that never ends). The libraries of the program's start count as initialised throughout: a `dlopen` from one of
  their constructors does not run another's early. A cancellation waits until `dlopen` has returned.
- **A load is all or nothing**: refused (not found, a missing symbol or version, no memory), it leaves nothing loaded and no thread changed.
- **`dlclose` never unloads.** It counts the `dlopen`s of a handle; one more than there were fails. The destructors run at `exit`, before the
  start's, the latest loaded module's first.
- **`DT_PREINIT_ARRAY`** is the program's alone: a loaded library that has one is refused.

## What every process pays

The library's writable segments (RELRO, data, bss) are private pages of every process that runs it. `libos/budget.txt` is the most a build may have, for
each build profile, at the figure measured; `scripts/check_libos.py` fails a build over it. A rise changes the line in the same pull request, with the
reason. Large state does not belong in a static: make its room on the heap at the start, as the real-time signal batches are, which takes it out of what
the library charges every process (the heap's own pages hold it, and it is written at the start).
