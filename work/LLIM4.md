---
id: LLIM4
kind: slice
title: "libc-limits 4: main on the 8 MiB grow-down stack, RLIMIT_STACK, and RLIMIT_NOFILE hard 1,048,576 with a two-level shared-description directory"
area: libc
horizon: long
complexity: M
change_risk: M
epic: libc-limits
blocked_by: [KLIM4, KLIM5]
refs: [LLIM0, OD406, OD408, OD373, OD374, OD393, KLIM4, KLIM5, S9-SPEC]
---

**What.** Once KLIM4 gives every program an 8 MiB grow-down main stack (16 pages committed per fault; a refused commit ends the
process, as Linux) and KLIM5 lets `fork` clone any handle table, the C library stops making a stack of its own for `main`, reports the
real stack in RLIMIT_STACK, and raises RLIMIT_NOFILE's hard limit to Linux's `nr_open` default.

**This ticket owns libc's side of the main stack** (KLIM4 says so too): KLIM4 makes the stack the kernel and `rt::spawn` give a
program; LLIM4 removes `MAIN_STACK_BYTES` and the stack switch (`on_big_stack`) and makes RLIMIT_STACK report the real stack. KLIM4
does not touch `libc/`.

## Today

- `libc/src/thread.rs:28-30` `MAIN_STACK_BYTES = 1 MiB`; `on_big_stack` (`:162-186`) maps a 1 MiB stack ANYWHERE and runs `main` on it
  because the loader's stack is 256 KiB; `libc/src/start.rs:165-170` calls it.
- `libc/src/compat.rs:2117` `getrlimit(RLIMIT_STACK)` = 1 MiB for both; `setrlimit` accepts only what `getrlimit` says (`:2131-2140`).
- `libc/src/fd.rs:47-51` `DEFAULT_SOFT 1024`, `HARD_LIMIT 65536` (OD373), packed in `LIMITS` (u32 halves: 1,048,576 fits); `:689-691`
  `PER_CHUNK 256`, `CHUNKS = HARD_LIMIT / PER_CHUNK` (256); `:710` `static DESC: [AtomicUsize; CHUNKS]` (the shared open-file
  descriptions a `fork` shares; chunks made on demand, never unmapped); `claim_slot` (`:778`) calls `fdtable::claim`
  (`fdtable/src/lib.rs:207-221`), which scans from chunk 0 on every claim: O(open descriptions) a claim, quadratic for a `fork` of a process
  with many descriptors once the ceiling is 1M.
- The default thread stack stays 256 KiB (`thread.rs:27`; owner, 2026-12-15): not changed here.
- Tests: `libc/tests/c/fdthreads.c:240-281,575-602` (`setrlimit` to 4096 and 1500, `__OS_RLIMIT_NOFILE`), `pollmany.c:455-457`;
  `fdthreads.expected`, `pollmany.expected` (none prints the hard limit).

## Design (OD408)

1. **Stack.** Delete `on_big_stack` and `MAIN_STACK_BYTES`; `main` runs on the main stack KLIM4 gives (one ANYWHERE mapping and two
   system calls fewer per program start). `getrlimit(RLIMIT_STACK)` answers `[S, S]`, `S` the main stack's size as the `abi::user`
   constant KLIM4 defines (libc names the constant, never a literal). `setrlimit(RLIMIT_STACK)` keeps "the same value is accepted, any
   other is EPERM" (the spawner makes the stack). `sysconf(_SC_ARG_MAX)` is LLIM3's 2,097,152 (= S / 4, as Linux): unchanged here.
2. **Descriptors.** `HARD_LIMIT` = 1,048,576 (Linux's `nr_open` default); the soft limit stays 1,024 (OD373, OD393: `select` programs
   keep working). The shared descriptions get two levels: `static DIR: [AtomicUsize; 64]`, each entry a page-sized anonymous mapping of
   512 `AtomicUsize` chunk pointers, made on demand and published by compare-and-swap as chunks are now (the loser unmaps its page). A
   directory page is private memory, so a `fork` child has a copy whose pointers name the same shared chunks; `is_descriptions` is
   unchanged (it identifies chunks, not directory pages). Capacity 64 × 512 × 256 = 8M slots. `fdtable::claim` takes a start hint (a
   per-process `AtomicUsize`: the chunk of the last successful claim), scans from it and wraps once, so a `fork` of n descriptors is O(n);
   other processes free slots in shared chunks at any time, and the wrap finds them.
3. The limit's passage to programs started by `posix_spawn` or `exec` (`__OS_RLIMIT_NOFILE`, OD374) is unchanged.

## Acceptance check (written first)

- Host: `fdtable` test `claim_resumes_from_its_hint`: 100,000 claims over a pool of 1,000 chunks call the `claim` closure at most twice
  per slot in all. Fails today (quadratic count).
- QEMU, LLIM2's `ctest limits` gains (on the OS only, printed as predicates so the Linux transcript agrees where the host's figures
  differ):
  - `getrlimit(RLIMIT_NOFILE)` hard ≥ 1,048,576 (fails today: 65,536); `setrlimit` soft 200,000 (fails today: over the hard limit);
    `dup2` a pipe's write end to descriptor 150,000 (a shared description: no new handle); `fork`; the child writes through 150,000 and
    the parent reads it: "a descriptor past 65536 crosses a fork". The handle-table size itself is KLIM5's acceptance.
  - `main` recurses 1,536 deep through a function with a 4 KiB local array (6 MiB of stack) and returns; `getrlimit(RLIMIT_STACK)` soft
    ≥ 8 MiB (the Linux host's default is 8 MiB). Fails today (the 1 MiB stack's guard page faults).

## Tests and docs to update in the same PR

`fdthreads.c` comment at `:3` (the hard limit's figure, if named) and `fdthreads.expected` if a line changes; `limits.expected`;
TEST-TOOLS.md `ctest fdthreads` and `ctest limits` rows (OD373's 65,536 becomes OD408's 1,048,576). S9-SPEC 9.1 and 12 were amended by
the planning PR.

## Review and gates

Default review. No lock census. About 400 to 600 lines.
