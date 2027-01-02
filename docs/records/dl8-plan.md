# Plan for DL8 and DL9 on `origin/epic/dynlink` (read at ebb9b6ead)

Advice written 2027-01-02, before DL8 was built; kept as it was written. The epic is `dynamic` (`work/DL8.md` has the slices as they are taken).

Nothing was built or booted. Every size marked "estimate" is from reading, not from a build. Paths are on the epic branch; the local checkout is on `main`.

## 1. The crux: what daemons and the system set link

**DL8 as written cannot be built for daemons.** Three of its sentences no longer hold:

- **Item 5** ("FA2's check must see `libos` in the daemons' closure and require it to be alloc-free"). `libos` depends on `oslibc`, which links `alloc` (D43). The check can never pass.
- **"Daemons call its fallible surface."** There is no such surface. Since 6C the only `os_*` calls are `os_panic` and `os_debug_print`. The `os` crate is POSIX with safe types, which is the C layer. Even `malloc` enters it (`libc/src/stdlib.rs:47`, `crate::sig::enter()`).
- **A daemon cannot link `rt` statically and also run under `libos.so`.** That gives two heaps, two thread registries (`rt::tls::THREADS`), and a startup message that `libos` has already read and holds (`rt::startup::HELD`). It breaks OD423 (7), "libos owns every per-process singleton".

**What I recommend they link.** Split `rt` at its singletons and put a C seam there.

- **The core** (new crate, say `rtcore`): the start, the libsys table (`rt::library`), the heap, TLS and thread creation, the held startup message, panic and trace. It is alloc-free and lives only in `libos.so` and in static programs.
- **The rest of `rt`** (clients, `service`, `pipeline`, `ring`, `spawn`, `sync`, the `sys` wrappers) stays a static Rust crate. It reaches the core only through `extern "C"` declarations, as `os` already does with `os/static`.
- **About ten exports in a new node, `LIBOS_SYSTEM`**, defined in the alloc-free core:
  - allocate, free and reallocate with size and alignment, fallible;
  - the per-thread buffer pair `rt::fs` uses (`heap::take_buffers`, `put_buffers`);
  - thread spawn;
  - startup arguments, variables, a handle by role and a namespace entry;
  - the libsys base.
- The seam is narrow. Outside the singleton modules, only `rt/src/fs.rs:139,150`, `rt/src/rpc.rs:193` and `rt/src/spawn.rs:265` touch them. `daemons/src/bin/netd.rs:1187` (`fault_refuse`) becomes a `LIBOS_PRIVATE` hook.

| Class | Linked | Start | Binds |
|---|---|---|---|
| `init`; the suite (the kernel starts it first in test boots); `abi_conformance`, `kfuzz`, `crash` | static PIE: `rt` + core (+ `oslibc` for the suite) | `rt`'s | nothing; carries the ABI note |
| daemons (20, launcher and supervisors included) | dynamic; `rt`, `svc`, `proto` static | native: their `_start` calls `app_main`, never `__libos_start_main` | `LIBOS_SYSTEM` only, plus the `mem*` names |
| `sh`, and `ping` and `netinfo` (see Q4) | dynamic; `rt` and `proto` static | the C start | `LIBOS_1` and `LIBOS_SYSTEM` |
| tools, ports, `apps/` | dynamic; `os` alone, or C headers | the C start | `LIBOS_1` only |
| `ctest` and the other C tests of the library | dynamic | the C start | `LIBOS_1` and `LIBOS_PRIVATE` |

**How D43's interim answer is kept honest, by two checks:**
- `check_pie.py`: every undefined symbol of a daemon is at `LIBOS_SYSTEM`.
- `check_libos.py`: every `@LIBOS_SYSTEM` name is defined in the core crate, read from the link map. The core cannot call the C layer because it does not depend on `oslibc`. `alloc_check.py` takes it as a root.

The C layer's text is mapped in a daemon but never entered. There is no signal thread and no descriptor table, as today.

**The smallest honest version, if the owner prefers it:** daemons stay static and OD423 (8) is amended. Everything else in DL8 and all of DL9 still stands; DL9 does not need dynamic daemons. My plan puts the system set last (slice 8E) so that dropping it changes nothing else. I recommend building it, because the ruling stands and the seam is about ten functions. But the owner should know it buys uniformity, not memory (section 2).

**Other stale or wrong parts of DL8:**
- **Complexity M is really H.** It is five pull requests.
- **Item 4 is stale.** `ls`, `cat` and `basic` left `proto` in OT2. The real residue is `ping`, `netinfo`, `fetch`, `udpecho` and `httpd` (`rt::net`, `rt::fs`), and `init/src/prog.rs` (`rt::startup::Env`).
- **"Every program but init is dynamic" is false for the suite.** `kernel/build.rs:58` makes it the first program of test boots, so it must be static. The kernel-ABI tests should stay static too, or only `init` would exercise the static start.
- **`init` shares the `daemons/` package.** Cargo features unify per build, so a static `init` beside dynamic daemons needs its own package, or the two-invocation pattern `apps/` uses.

## 2. Memory

**Measured, from the tree's records:**
- `libos.so`, release: 1,284,640 bytes, 280 text pages.
- Private pages per process: 15 debug, 13 release (`libos/budget.txt`).
- A `busybox` child after DL4: 35 private image pages (21 RELRO, 14 data and bss), 728 to 847 kB committed; 70 of 70 started on 256 MiB (34 before DL4).

**Estimates:**

| | Before | After 8D (ordinary programs dynamic) | After 8E (system set dynamic) |
|---|---|---|---|
| Boot image, debug | 33 MiB (your figure; already holds `libos.so` and fixtures) | 22 to 26 MiB | 0.6 to 1.0 MiB less again |
| Private pages of system processes | each daemon's own | unchanged | +330 pages debug (1.29 MiB), +286 release (1.12 MiB), for 22 processes, less what `rt` costs each today (not measured) |
| Page tables | | | about +0.1 MiB |
| Net RAM after boot | | 7 to 11 MiB freed | about neutral: -0.3 to +0.2 MiB |

- The 8D image figure assumes about 26 programs each lose a static copy of the C library and `rt`, at about 300 KB each in release (DL0's floor). I assume debug is larger.
- The 8E image figure comes from a stale local release build: 21 daemons were about 3.5 MiB, the smallest 81 KB.
- The image is resident, so a byte saved is a byte of headroom.
- A C child's private pages stay roughly where they are: libos's 15 plus the program's own.
- DL9's variant pair adds 2 to 3 MiB to the test image only. It must land after 8D.
- Slice 8B records the real "before". 8D and 8E each record "after".

## 3. Boot order

**No loader service is needed before a file server, and `init` serves none.**

- A system-set program needs exactly `libos.so`.
- Its starter maps `libos.so` from the boot image (`rt::spawn::set_interpreter`). `libsys.so` is preloaded.
- LIBOS-ABI already says a program with no `LoaderService` loads nothing else.
- `check_pie.py` enforces it: `DT_NEEDED == [libos.so]` for the system set.

`rt::ldsvc::serve_boot_image` stays for the suite. What is missing today, per DL1's own notes, is that only a launcher started by `sessiond` holds the interpreter. `init`, `sessiond`'s own starts, `volmgr`, `netsup`, `devmgr`, `initdemo` and the suite's helpers all hold the `BootImage` role and need one call each.

## 4. Slices (three engineers)

**Wave 1: parallel, no dependency on Q1.**

- **8A. Packages and the proto rule (structure only; still static).**
  - Ordinary tools move to `apps/` on `os`: `echo`, `cat`, `ls`, `free`, `ps`, `hog`, `nproc`, `spin`, `basic`, `fetch`, `udpecho`, `httpd`. `os` gains safe types over existing C calls (UDP, listen and accept). No new exports.
  - `init/` keeps `sh`, `ping`, `netinfo` and the tests. Each binary is listed by name with its reason in a reference document, and the check fails unless the list equals `init/src/bin/`.
  - Files: `apps/**`, `os/src/sys.rs`, `init/src/bin/*`, `init/src/prog.rs`, the closure check, `kernel/build.rs`.
  - Fails first: the check on today's tree names `ping`, `fetch` and the rest; the self-test plants a `proto` import in `apps/`.
- **8B. Every starter can start a dynamic program; the "before" figures.**
  - `set_interpreter` in `daemons/src/init_stack.rs`, `daemons/src/session.rs`, `volmgr`, `netsup`, `devmgr`, `initdemo` and the suite's helpers.
  - An image-size budget file checked by `kernel/build.rs`, like `libos/budget.txt`, plus a per-program size report.
  - Fails first: suite test `a_dynamic_program_starts_from_every_starter` (`BadElf` today); the budget self-test.
- **8C. The core seam, with one daemon dynamic as the spike.** Fable review.
  - `rtcore` split out of `rt`; `LIBOS_SYSTEM` in `libos/symbols.txt`; the two checks; `clockd` dynamic.
  - Files: `rt/src/{lib,heap,tls,startup}.rs`, `libos/**`, `scripts/check_libos.py`, `scripts/check_pie.py`, `scripts/alloc_check.py`, `daemons/build.rs`, `docs/reference/LIBOS-ABI.md`, `docs/reference/ALLOC-ALLOW.md`.
  - Fails first: check self-tests (a daemon binding `malloc`; a system name defined in `oslibc`); suite test `a_daemon_linked_dynamically_serves_and_refuses_for_memory`.
- **9B can also start here.** See below.

**Wave 2.**

- **8D. Ordinary programs go dynamic** (needs 8A, 8B, and DL7 merged).
  - `apps/` defaults to dynamic. The ports and `ctest` link `crt1` and `libos.so` through a generalised `scripts/build_dynamic.py`. The `-dyn` duplicates go.
  - A `static-programs` list with reasons; `check_pie.py` requires `PT_INTERP` everywhere else.
  - Fails first: that check on today's tree; the image budget lowered to the measured figure.
  - Record: image size, RAM after boot, `spawn_bench.py`, and the VMO-family lock contention 1D deferred.
  - DL7 must already make `lua` and `sqlite3` dynamic, since a static program has no loader to `dlopen` with. I could not see DL7's branch, so coordinate.
- **8E. The system set goes dynamic** (needs 8B, 8C).
  - Every daemon but `init`, plus `sh`, `ping` and `netinfo`. `init` gets its own package, which becomes an `alloc_check.py` root.
  - Fails first: `check_pie.py`'s system rule on every daemon. `a_server_out_of_memory_refuses_and_lives` and falloc's daemon tests must stay green.
  - Record the same figures; raise or lower the budgets in the same pull request.
- **9B. `n_instances_share_their_images`** (needs only DL1; can use `cdyn` or `oshello-dyn` now).
  - By charges, as DL9 says: instances 2 to 20 are charged private pages only.
  - Fails first: a mutation that copies text must fail it.

**Wave 3.**

- **9A. The protocol-change test** (needs 8D).
  - `dyncat` in C, committed as a stored binary with its provenance.
  - A `variant` feature on `proto`, built in a separate cargo invocation and target directory so features do not unify. It gives `memfsd-variant` and `lib/variant/libos.so`, in the test image only.
  - Run inside the suite, not as a new boot: a second `memfsd` and a starter holding the variant interpreter. `set_interpreter` is set-once per process and takes a fixed entry name, so the starter needs a form that names the entry or a helper process.
  - The negative control is a static `dyncat` built from the current tree on the normal protocol. A stored static binary would start failing on an ABI-note bump, for the wrong reason.
  - The variant must answer the old `READ` with an error at once, never a wait.
- **Close.** `work.py done` in the epic's closing commit; FZ1 loses DL0.

## 5. Merging early

**Yes: merge after DL7, and run DL8 and DL9 as a second epic.** Re-tag them, as `dynlink-base` was split off.

- `epic/one-table` is not in `main`. This branch is 16 commits ahead, with OT1 to OT7 and all of DL6 and DL1 unbooted.
- DL8 touches every package and the build, so a long branch will conflict.
- DL8 needs owner answers; DL6, DL1 and DL7 do not.
- The state is honest: dynamic linking exists and is tested, and nothing ships dynamic.
- The cost is that `main` carries `libos.so` and the fixtures with no saving until 8D. The epic's smoke on 256 MiB decides whether that fits.
- I would ask for a checkpoint smoke now. It is the owner's or coordinator's call.

## 6. Decisions for the owner

1. **Q1. Daemons dynamic through `LIBOS_SYSTEM`, or static?** Recommended: dynamic, as ruled, sequenced last. It is memory-neutral and costs about ten version-locked exports.
2. **Q2. D43.** Recommended: make the interim answer final, enforced by the two checks in section 1. Converting the C library is its own epic.
3. **Q3. What stays static.** Recommended: what the kernel starts (`init`, the suite) and the named kernel-ABI tests, each with its reason.
4. **Q4. `ping` and `netinfo`.** Recommended: system tools, version-locked, as BSD's `ifconfig` and `ps` are. The alternative adds `getifaddrs` and an ICMP socket to `LIBOS_1` before the freeze.
5. **Q5. Early boot.** Recommended: the system set needs only `libos.so`; no loader service in `init`.
6. **Q6. Version lock of `LIBOS_SYSTEM`.** Recommended: checked when the boot image is built. After FZ1 the node takes a number that is bumped on any change, so the loader's ordinary version check refuses an old system binary. Nothing at run time stops an ordinary program binding it; that is a build check, as the proto rule is.
7. **Q7. The stored `dyncat`.** The names it binds are fixed from then on. Recommended: put them in `libos/released.txt` with DL9.
8. **Q8. Split the epic after DL7.** Recommended: yes.

## 7. Spec wording to propose (no spec file touched)

- **OS-ARCHITECTURE (OD423 items 8 and 10):** "Every program but those the kernel starts links `libos.so` dynamically. The system set links `rt` and `proto` statically and uses the library's system surface (`LIBOS_SYSTEM`), which is version-locked to the boot image and is no interface. A daemon uses nothing else of the library and never enters its C layer."
- **OS-ARCHITECTURE, crates:** the core crate, the package that holds `init`, and `apps/` as the home of ordinary programs.
- **S4-SPEC:** "A program of the system set needs `libos.so` alone and is given no loader service. Its starter maps the library from the boot image."
- **USER-VIEW-SPEC:** "`LIBOS_SYSTEM` and `LIBOS_PRIVATE` are no interface. A name a stored program binds is released." Also the list of system tools, if Q4 is accepted.
- **S7-SPEC:** "The ports are dynamic programs: `crt1` and `libos.so`."

## 8. Risks and what I could not check

- The seam is untested. 8C is the spike, and 8E must not start before it is green.
- `sh` runs the C start and also needs service handles for its `rt` clients. The startup accessors must serve both starts.
- I did not read `sh.rs`, `httpd.rs` or `fetch.rs` in full. Whether `os` needs more than sockets for them is not confirmed.
- The 33 MiB figure and every "after" are unverified.

### Critical Files for Implementation
- rt/src/lib.rs (the start, `library`, panic; with `rt/src/heap.rs`, `tls.rs`, `startup.rs`: the core to split out)
- libos/symbols.txt (the new node; with `scripts/check_libos.py` and `scripts/check_pie.py`)
- rt/src/spawn.rs (`set_interpreter`; with `daemons/src/session.rs` and `daemons/src/init_stack.rs` for the starters)
- scripts/build_dynamic.py (the dynamic link step to generalise; with `scripts/user_cargo.sh`, `init/build.rs`, `kernel/build.rs`)
- scripts/alloc_check.py (the roots; with `docs/reference/ALLOC-ALLOW.md` and `docs/reference/LIBOS-ABI.md`)
