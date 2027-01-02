---
id: DL8
kind: slice
title: "Every program but init links dynamically against libos.so; only the system set (daemons, shell, launcher, supervisors) may link proto, and a dependency check keeps it so; the boot image carries libos.so"
area: libc
horizon: long
complexity: M
change_risk: M
epic: dynamic
blocked_by: []
refs: [DL0, DL1, DL6, FA0, FA2, OD423, OD128, OD422, X-ABI-STABILITY]
---

**The owner's rulings (2026-12-17, OD423):**
- The daemons link dynamically, and so does everything except `init` and `libos.so`.
- **Protocol privacy.** The system set (daemons, the shell, the launcher, supervisors) is version-locked and may link `proto`. Every other program reaches services only through `libos.so`, and a dependency check enforces it.

## Today (research of 2026-12-17)

- Every program is a static PIE.
- Tools import protocol constants directly: `ls.rs:13,70`, `cat.rs:11` and `basic.rs:26` use `proto::file::{flags, rights, ABSENT}`.
- The ports (lua, sqlite3, busybox, kilo, gzip) link oslibc as an rlib.
- FA2 (falloc) moves the 20 daemons into `daemons/` and adds `scripts/alloc_check.py`, which walks a package's dependency closure from the manifests and `Cargo.lock`.

## The change

1. **Dynamic by default.**
   - The target's default (DL2: `crt-static-respected`, dynamic) makes every program in `init/` and `daemons/` a dynamic executable with `PT_INTERP` naming `libos.so`.
   - **`init` alone** builds with `+crt-static`. The kernel starts it as a static PIE, and it can't load libraries before it has a loader service.
   - The kernel's build (`kernel/build.rs`) puts `libos.so` at `lib/libos.so` in the boot image, with the executable flag (DL4).
2. **Rust programs use the `os` crate (DL6)**, not `rt`, unless they are in the system set. C programs use libc's headers as before.
3. **The `proto` rule, checked.** Extend FA2's script, or write a sibling with the same structure:
   - **the system set** is the `daemons/` package plus the named binaries `sh`, `launcher` and the supervisors;
   - **every other binary** (the tools, ports and tests in `init/`) must not have `proto`, `svc` or `rt` in its dependency closure, only `os`;
   - test programs (the suite, `abi_conformance`, kfuzz) **are** allowed to speak protocols, since they test them. List them by name with the reason, in the same reference document as falloc's whitelist.
   - Per-binary closure in one package needs the per-binary `use` analysis, or splitting tools from tests. **Prefer a split:** `init/` keeps the tools and ports, and a new `tests/` package holds the suite and its kin. That way the check reads package closures only, as FA2 decided for daemons.
4. **The tools lose their `proto` imports:** `ls`, `cat` and `basic` get the constants from `os` (or from libc's headers, for C).
5. **Daemons and falloc.** Daemons link `libos.so` dynamically and call its fallible surface. falloc's rule that **only `falloc` links `alloc`** applies to `libos.so`'s Rust code too, because it runs in every daemon. FA2's check must see `libos` (the crate) in the daemons' closure and require it to be alloc-free. Coordinate with the falloc epic's not-yet list if `rt`'s conversion isn't finished.

## Acceptance

- Every program but `init` is dynamic: `check_pie.py` reports `PT_INTERP` = `libos.so`, and `init` has none.
- The boot runs: the epic gate's boots exercise every program.
- The `proto` check passes, and its self-test refuses a planted `proto` import in a tool.
- **Suite:** the daemons start dynamically, and `a_server_out_of_memory_refuses_and_lives` and falloc's daemon tests still pass.
- **Measure and record in the PR:** the boot image's size before and after; the RAM in use after boot before and after (with D21's `spawnmany`).

## The epic split and the slices (2027-01-02, `docs/records/dl8-plan.md`)

DL8 and DL9 are the epic **`dynamic`** (branch `epic/dynamic`), so that `dynlink` (DL6, DL1, DL7) can merge into `main` without waiting for them.
DL0 still needs both: the `dynlink` umbrella closes only with DL8 and DL9.

| Slice | What | Needs |
|---|---|---|
| 8A | Packages and the `proto` rule, structure only, everything still static: the ordinary tools in `apps/` on `os`; `init/` keeps the shell, `ping`, `netinfo`, the tests and the C programs, each listed with its reason in LIBOS-ABI.md; `scripts/check_os.py` holds both | — |
| 8B | Every starter can start a dynamic program; the "before" figures and an image budget | — |
| 8C | The core seam (`LIBOS_SYSTEM`), one daemon dynamic as the spike | — |
| 8D | Ordinary programs and the ports go dynamic | 8A, 8B, DL7 |
| 8E | The system set goes dynamic | 8B, 8C |

**2027-01-02, 8C built (OD532).** `clockd` is dynamic under `LIBOS_SYSTEM` (six names, `rtcore`); the contract is LIBOS-ABI "The system set". Left for
8E: the other daemons, `sh`, `ping`, `netinfo` (`check_pie.SYSTEM_PROGRAMS` and each one's `required-features = ["system"]`), netd's heap fault hook
(`rt::heap::fault_refuse`, a `LIBOS_PRIVATE` name), and `sh`'s C start beside its `rt` clients.

**2027-01-02, 8D built (OD533).** Every program is dynamic but the ones `scripts/static_programs.txt` lists; `bin/lua-dyn`, `bin/sqlite3-dyn` and
`bin/oshello-dyn` are `bin/lua`, `bin/sqlite3` and `bin/oshello`. Figures are in 8D's pull request: RAM after boot and the image fell; the spawn time,
what a live child costs and the boot image family's lock waits rose.

**2027-01-02, 8E built (OD536).** The system set is dynamic: the 21 daemons (`init` is `sysinit/`, static), and `sh`, `ping`, `netinfo` (`systools/`).
Left static: `init` and the tests of `init/` (`scripts/static_programs.txt`). Figures are in 8E's pull request. `docs/specs/SHELL-SPEC.md` (line 9) and
`docs/specs/USER-VIEW-SPEC.md` (line 16) still name the shell `init/src/bin/sh.rs`, which is `systools/src/bin/sh.rs`: spec files are the owner's.
**2027-01-02 (left by DL1 and DL7, closed with the epic's smoke; their tickets are in git history).**
- Only a launcher `sessiond` starts holds the interpreter: the suite's launchers, `init` and the supervisors call no `rt::spawn::set_interpreter`, and a
  dynamic program is `BadElf` from them. A launcher from `sessiond` serves libraries from `memfsd`.
- Nothing runs `rt::ldsvc::serve_boot_image` outside the suite: `init` starts it when a daemon is dynamic.
- Not measured, and DL8 measures both: the shared lock of libos's VMO family, and the spawn time of a dynamic program (`spawn_bench.py` times static ones).
- DL1's change step 5 ("`rt::library`'s hand table goes") is not done: the loader preloads libsys, but `rt` (static programs, and the code inside
  `libos.so`) still reads it by that table.
- When `lua` and `sqlite3` are dynamic, `bin/lua-dyn`, `bin/sqlite3-dyn` and their names go, and `init/build.rs`'s flags and
  `scripts/build_dynamic.py`'s become one list.

**2027-01-02 (left by the dynlink epic's smoke fix, OD538).** The suite boots run with 272M (`DEFAULT_RAM`, `scripts/os_boot_test.py`) because the boot image,
resident twice (kernel bytes and the suite's VMO), holds both the static programs and `libos.so` with the dynamic ones. Part of DL8's work: when the programs
are dynamic, set it back to 256M and see the 200 children test, the two fence tests and `memd_connection_classes_are_enforced` pass.

**2027-01-02, 256M again.** With the system set dynamic the suite boots are back at 256M (`DEFAULT_RAM`). At 256M, on the combined branch at four harts on a
developer's machine: the 200 children test passed (`os-ktest-4-2`, and smoke c), both fence tests and `memd_connection_classes_are_enforced` passed (`os-ktest-4`,
`os-ktest-4-2`), and `a_sessions_services_share_their_text` passed (smoke a).
