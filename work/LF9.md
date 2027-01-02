---
id: LF9
kind: slice
title: "Release libos.so holds no strictly-test symbol: classify the hidden symbols, move the test ones and their code to the test build"
area: libc
horizon: long
complexity: M
change_risk: M
epic: libc-falloc
blocked_by: [LF1, LF5, LF6, LF7, DL8]
refs: [LF0, LF1, OD523, OD524, DL8]
---

**The owner (2027-01-02):** "Can you create a ticket to remove all secret symbols from release builds out of libos?", then "move existing private symbols to test builds if their purpose is strictly for testing" (OD524, after OD523). It is done before the freeze (FZ1 is blocked on it).

**What is there** (`origin/epic/dynamic` at `e5ab91748`; the files arrive on `main` with `dynamic`): `libos/symbols.txt` has 60 `@LIBOS_PRIVATE` lines, all named `__os_*`, described as test hooks. Recount when starting. Their code is `libc/src/testhooks.rs` and also statics and checks inside ordinary paths (`sig.rs`, `sigthread.rs`, `thread.rs`, `unix.rs`, `ptimer.rs` and others): delays, forced refusals and counters.

**First, classify.** Every `LIBOS_PRIVATE` symbol, and every similar hidden one (`libos/local.txt`, and test-only code in the release library that exports nothing), by what uses it. Strictly for testing: it moves. Needed by release code: it stays. The names alone do not say (a counter or probe may have another reader): find each one's callers.

**The work.** LF1 builds the test build (`<out>/test/libos.so`, `libos/symbols-test.txt`, the boot image only suite kernels hold). This item moves onto it:

- The strictly-test lines go from `symbols.txt` to `symbols-test.txt`.
- The code behind them is compiled only under LF1's feature, the checks in ordinary paths included: removing the export alone is not enough.
- The ones that stay are listed with the reason for each (`libos/symbols-private.txt`, say).
- The programs that bind a moved hook (C files of `libc/tests/c/` for `ctest`, `dltest` and `dyntest`; search for the rest) are linked against the test build and run under it. Check every image that holds one: the interactive one holds `bin/ctest` today, and it must not get the test library, so the program leaves that image or stops needing a hook there.
- the libos ABI reference (`LIBOS-ABI`, its `LIBOS_PRIVATE` line), `TEST-TOOLS.md` and `scripts/check_docs.py` say what is then true.

**Not in scope: `LIBOS_SYSTEM`** (7 lines), unless the owner says so. The daemons need it in a release: it is the version-locked system surface. It is not a public interface either.

**Acceptance, written first.** `check_libos.py` allows a shipped `libos.so` exactly the listed `LIBOS_PRIVATE` names with their reasons, and fails on any other, on such a name in `symbols.txt`, and on an archive that defines a name of `symbols-test.txt`; it fails today. The self-test plants each fault. This covers the debug and release profiles: "release build" means the library that ships, as against the test build. The suite stays green with the hook users under the test build.

**Note.** Tests that run under the test build do not run the shipped bytes. The tests that bind no moved hook keep running under the shipped library; do not move them.
