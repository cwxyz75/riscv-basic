---
id: LF1
kind: slice
title: "The checks, written first: the test build of libos.so with the heap hook, the QEMU sweep (oomsweep), the oslibc enforcement root with a not-yet list, the LIBOS-ABI interim wording"
area: libc
horizon: long
complexity: M
change_risk: M
epic: libc-falloc
blocked_by: [DL8]
refs: [LF0, LF9, OD422, OD523, DL8]
---

Slice A of the `libc-falloc` epic (LF0; `docs/records/libc-falloc-plan.md`). Slice letters in the text: A=LF1, B=LF2, C=LF3, D=LF4, E=LF5, F=LF6, G=LF7, H=LF8.

Files: `rt/src/heap.rs`, `libc/src/testhooks.rs`, `libos/Cargo.toml`, `libos/symbols-test.txt` (new), `scripts/build_libos.py`, `scripts/check_libos.py`, `scripts/build_dynamic.py`, `kernel/build.rs`, `libc/tests/c/oom.c` (new) with `oom.expected`, `init/src/bin/suite.rs`, `scripts/alloc_check.py`, `docs/reference/ALLOC-ALLOW.md`, the libos ABI reference (`LIBOS-ABI`, on `epic/dynamic` until it merges), `docs/reference/TEST-TOOLS.md`.

- **The test build of `libos.so` (OD523).** The heap hook is in no shipped library: no export, no code and no thread-block check in the allocation path. A cargo feature of `libos` (say `test-hooks`) compiles it, and a second build with it goes to `<out>/test/libos.so`, in a target directory of its own so that the feature unifies into nothing else (as `build_variant` does for DL9's `variant/libos.so`). Its export list is `libos/symbols.txt` plus `libos/symbols-test.txt`, which only this build reads. `kernel/build.rs` puts it in a boot image of its own, in suite kernels only, never in an interactive or shipped one (as `lib/variant/image`). This slice builds the mechanism; LF9 moves the older hooks onto it.
- **Heap hook.** A per-thread "refuse the Nth allocation from now and every one after" counter in the thread block, plus a process-wide mode, all under the feature. It replaces `fault-alloc-refuse-every`, or sits beside it if netd's test must stay as it is.
- **Proof that it is absent.** `check_libos.py`, on every build of the shipped library: the archive's symbol table neither defines nor names the hook (the shipped `.so` is stripped, so the archive is what shows a local symbol), and the built `.dynsym` is exactly `symbols.txt`, which may not hold a name of `symbols-test.txt`. The self-test gives it a test build as if shipped, and a `symbols.txt` with the hook's line, and both must fail.
- **The sweep, `oomsweep`.** A program of its own, not a `ctest` case: it imports the hook, so it loads only under the test build, and `ctest` must still load under the shipped one. It is linked against the test build and started under the test image (as `probe stored` starts `dyncat` under the variant library), with what `ctest` is given.
  A table of scenarios, one per C call or family. Each scenario runs in a forked child. For N = 1 upward (capped at 400):
  1. Arm at N, make the call, disarm.
  2. Accept success, or the call's own refusal (`NULL`/`-1` with `ENOMEM` or `EAGAIN`, `EAI_MEMORY`, `GLOB_NOSPACE`, `REG_ESPACE`).
  3. Make the call again unarmed: it must succeed, which shows the state was left intact.
  4. Stop at the first N where nothing was refused.
  A child that exits 101 fails the scenario; the parent prints the scenario, N and the child's `##TRACE` line, which names the site.
- **Fails first.** The first scenario is `snprintf`, which dies at N=1 today. Watch that with one `make kquick`. The suite case is `no_c_call_ends_the_program_for_want_of_memory`.
- **Not-yet list.** Scenarios not yet passing are listed in the test. A listed scenario that passes is a failure, so the list can only shrink. H asserts it is empty.

## Also in this slice

The same mechanism as OD422, so nothing new to trust:

- `scripts/alloc_check.py` gains a fourth root, `oslibc`, beside `daemons`, `dynload` and `rtcore`. Its closure is libc and the crates it links; `libm` needs a whitelist line.
- No file in the closure may contain `extern crate alloc` or an `alloc::` path. The script's regex already lets `core::alloc::Layout` and `falloc::` through. `stdlib.rs`'s `alloc::alloc::{alloc, dealloc, realloc}` has to call `rt`'s heap directly.
- Slice A adds a "C library: not yet" list to `ALLOC-ALLOW.md` naming `oslibc` and the ten crates. A listed crate that is clean fails, and an unlisted crate that links `alloc` fails. The self-test plants both faults.
- The shared-pointer crate of OD525 becomes a second exempt crate beside `falloc`.
- The structure check proves nothing can abort in an allocating call. The sweep proves the refusals are handled and state is left intact. Both are needed.

**LIBOS-ABI line 46, interim.** Line 46 says "A failure to allocate is an answer (`NULL`, `ENOMEM`), never an abort." Until H, reword it to what is true: `malloc` and its family always answer; other calls may still end the program with exit 101, with the list kept in `ALLOC-ALLOW.md`. H restores the sentence and adds its "held by" line (the `oslibc` root and `oomsweep`). It is a reference document, so it changes in place, in slice A. Nothing under `docs/specs/` is touched; The plan did not check S7-SPEC for a matching sentence; check before H.
