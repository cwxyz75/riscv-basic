---
id: LF1
kind: slice
title: "The checks, written first: the QEMU sweep (ctest oom), the heap hook, the oslibc enforcement root with a not-yet list, the LIBOS-ABI interim wording"
area: libc
horizon: long
complexity: M
change_risk: M
epic: libc-falloc
blocked_by: [DL8, Q-LF2]
refs: [LF0, OD422, DL8, Q-LF2]
---

Slice A of the `libc-falloc` epic (LF0; `docs/records/libc-falloc-plan.md`). Slice letters in the text: A=LF1, B=LF2, C=LF3, D=LF4, E=LF5, F=LF6, G=LF7, H=LF8.

Files: `rt/src/heap.rs`, `libc/src/testhooks.rs`, `libc/tests/c/oom.c` (new) with `oom.expected`, `init/src/bin/suite.rs`, `scripts/alloc_check.py`, `docs/reference/ALLOC-ALLOW.md`, the libos ABI reference (`LIBOS-ABI`, on `epic/dynamic` until it merges), `docs/reference/TEST-TOOLS.md`.

- **Heap hook.** A per-thread "refuse the Nth allocation from now and every one after" counter in the thread block, plus a process-wide mode. It is exported as a test hook at `LIBOS_PRIVATE` (Q-LF2). It replaces `fault-alloc-refuse-every`, or sits beside it if netd's test must stay as it is.
- **The sweep, `ctest oom`.** A table of scenarios, one per C call or family. Each scenario runs in a forked child. For N = 1 upward (capped at 400):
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
- If Q-LF1 is answered yes, the shared-pointer crate becomes a second exempt crate beside `falloc`.
- The structure check proves nothing can abort in an allocating call. The sweep proves the refusals are handled and state is left intact. Both are needed.

**LIBOS-ABI line 46, interim.** Line 46 says "A failure to allocate is an answer (`NULL`, `ENOMEM`), never an abort." Until H, reword it to what is true: `malloc` and its family always answer; other calls may still end the program with exit 101, with the list kept in `ALLOC-ALLOW.md`. H restores the sentence and adds its "held by" line (the `oslibc` root and `ctest oom`). It is a reference document, so it changes in place, in slice A. Nothing under `docs/specs/` is touched; The plan did not check S7-SPEC for a matching sentence; check before H.
