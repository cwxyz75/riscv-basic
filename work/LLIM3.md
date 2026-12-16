---
id: LLIM3
kind: slice
title: "libc-limits 3: program arguments and environment at Linux's size (startup message and spawn protocol v2: strings in a VMO, ARG_MAX 2 MiB, 128 KiB a string, no counts, 252 handles)"
area: ipc
horizon: long
complexity: H
change_risk: H
epic: libc-limits
blocked_by: []
refs: [LLIM0, OD406, OD408, OD118, OD186, OD189, HD4, AC1, KLIM6, S4-SPEC]
---

**What.** A program gets at most 64 arguments, 16 environment strings and 1,024 bytes a string today. After: Linux's ARG_MAX (2 MiB)
and MAX_ARG_STRLEN (131,072 with the NUL), no counts, and as many handles as a channel message carries less the launch request's image
(252 once KLIM6 makes a message carry 253: Linux's `SCM_MAX_FD`). Blocked by KLIM6 for that figure only; the code names
`abi::limits::MAX_MSG_HANDLES`, never a literal.

## Today

- `proto/src/startup.rs:8-16`: `VERSION 1`, `MAX_BYTES 16 KiB`, `MAX_HANDLES 32`, `MAX_STRING 1024`, `MAX_ARGS 64`, `MAX_ENV 16`,
  `MAX_NAMESPACE 8`, `MAX_ROLES 16`; strings are a `u16` length and bytes (`put_str`, `get_str`, `:435-454`); `decode` keeps
  `used = [false; MAX_HANDLES]`; `encode` refuses counts (`Limit`), `decode` (`TooMany`, `TooBig`).
- `proto/src/spawn.rs:47-54` (program to shell, UV8, OD118): `HEADER 12` with `nargs:u16, nenv:u16`, `HANDLES 3`, `MAX_ARGS 256`,
  `MAX_ENV 256`, `MAX_STRING 4096`, `MAX_BYTES 32 KiB`; `u16` string lengths.
- `proto/src/launch.rs:24` `MAX_HANDLES = 1 + startup::MAX_HANDLES`; `:73,101` the startup at most `startup::MAX_BYTES`.
- `init/src/bin/launcher.rs:39` `MAX_REQ_BYTES = launch::HEADER + startup::MAX_BYTES`; it decodes the startup (`:136`) to account the
  namespace handles (`account_namespace`, OD186) and to check every forwarded handle is named.
- `rt/src/startup.rs:59-60` reads into `MAX_BYTES` and `[0u64; MAX_HANDLES]`; `rt/src/spawn.rs:86` `with_debug` decodes and re-encodes a
  startup to add `Role::Debug` (HD4); `rt/src/launch.rs:34` encodes for the launcher.
- Builders: `init/src/bin/sh.rs:1685-1780` (`start_with`: argv, the shell's `$env`, PID, PPID, PWD, STDIN, STDOUT, a namespace entry per
  mount via `ns_push`); `sh.rs:919-925` reads spawn requests into `proto::spawn::MAX_BYTES` with `HANDLES + 1` handles;
  `init/src/bin/suite.rs:48201-48215` `serve_spawns` (the suite's stand-in shell) likewise; `libc/src/spawn.rs:536-543`
  (`proto::spawn::encode`, E2BIG on refusal); `init/src/bin/init.rs` (five places), `init/src/session.rs:929`, `volmgr.rs:292`,
  `devmgr.rs`, `netsup.rs`, `probe.rs:99,186`, `kernel/src/user/kobjects.rs`, `kernel/src/interactive.rs` (kernel-started programs).
- Tests: `proto/tests/wire.rs:33-143` (`startup_golden_bytes`, `StringTooLong`, `Limit`, `TooMany`), `proto/tests/review.rs:25-284`,
  `proto/tests/request_ids.rs` (spawn requests), the unit tests in `proto/src/spawn.rs`.
- `libc/include/limits.h:7` `ARG_MAX 131072`.

## Design (OD408)

**Figures.** `proto::startup::ARG_MAX = 2 MiB` (Linux: RLIMIT_STACK / 4 with the 8 MiB default), counted as Linux's `execve` counts:
over the program path, every argument and every environment string, `len + 1`, plus 8 bytes for each argument and environment pointer.
`ARG_STRLEN_MAX = 131_072` (Linux's `MAX_ARG_STRLEN`, **with** the NUL: 131,071 bytes pass, 131,072 is E2BIG). No count limits.
`startup::MAX_HANDLES = abi::limits::MAX_MSG_HANDLES - 1` (252; the launch request carries the image VMO beside them); `MAX_ARGS`,
`MAX_ENV`, `MAX_NAMESPACE`, `MAX_ROLES` and `MAX_STRING` go (each namespace entry and role takes a distinct handle, a role at most once,
as now). Namespace prefixes up to 4,096 bytes (`PATH_MAX`), checked by `valid_prefix` as now. `decode`'s `used` becomes a `Vec<bool>` of
`nhandles`.

**Startup message, version 2** (`proto/src/startup.rs`; normative in its golden):

```
u32 magic, u32 version = 2,
u32 argc, u32 envc, u32 nsc, u32 nroles,
u32 strings_len, u32 strings_handle            (u32::MAX: the strings follow inline at the end; else the index of a VMO handle)
nsc    namespace entries                       (u32 length, prefix bytes, u32 handle_index)
nroles (role u32, handle_index u32) pairs
[strings: argc then envc strings, each u32 length + bytes]   (inline only: exactly strings_len bytes, nothing after)
```

- The **head** (everything but the strings) is always inline, so the launcher (`account_namespace`), `with_debug` (HD4) and the kernel's
  builders work on it without a VMO. An inline message is at most `MAX_BYTES = abi::limits::MAX_MSG_BYTES - launch::HEADER` bytes.
- The **strings** are inline while they are at most `INLINE_STRINGS = 32 KiB` (every message the kernel, `init` and the supervisors
  build: unchanged cost), otherwise in a VMO: bytes `[0, strings_len)` of the handle at `strings_handle`, which must be a VMO with READ
  (its maker gives READ | TRANSFER only). That handle counts as named ("every handle is named" holds) and may not be named again by a
  role or a namespace entry (`DuplicateHandle`).
- `strings_len <= BLOCK_MAX = 4 MiB`, a wire bound on what a reader copies (ARG_MAX plus what the shell adds, with room); over it is
  `TooBig`. Each string `len + 1 <= ARG_STRLEN_MAX` (`StringTooLong`). `decode` does not apply ARG_MAX (the shell adds its own entries
  after the requester's check); ARG_MAX is enforced where a program asks (below).
- API (pure `proto`): `Startup::encode() -> Result<Encoded, StartupError>` with `enum Encoded { Inline(Vec<u8>), Split { head: Vec<u8>,
  strings: Vec<u8> } }`; `Startup::encode_with_handles(n)` writes `strings_handle = n` (the caller appends the VMO as handle `n`);
  `Startup::decode_head(b, nhandles) -> Head` (counts, namespace, roles, where the strings are) and `Head::with_strings(block) ->
  Result<Startup, StartupError>`; `Startup::decode(b, nhandles)` stays for inline messages (a split one is `BlockMissing`, a new error).
- **`rt`** (`rt/src/startup.rs`): `read()` reads into a `MAX_MSG_BYTES` buffer and `MAX_MSG_HANDLES` handles; for a split message it checks
  with `object_get_info` that the handle is a VMO, `vmo_read`s exactly `strings_len` bytes into a `Vec` (one copy: a sender that keeps a
  writable handle can change only what its own child reads, and the child validates its copy), closes the handle and puts 0 in its slot
  of `Env.handles` (indices stay stable). Any failure closes every handle and exits `EXIT_BAD_STARTUP`, as today.
  New `rt::startup::pack(&Startup, handles: Vec<u64>, job: u64) -> Result<(Vec<u8>, Vec<u64>), i32>`: encodes; for `Split` it makes the
  VMO (`vmo_create` charged to `job`: 0 for the caller's own job, or the new program's job where the caller holds it with MANAGE),
  writes the strings, duplicates it READ | TRANSFER, closes the original and appends it. Every builder of a message that carries a
  program's arguments calls `pack`; the kernel, `init`, `session.rs`, `volmgr`, `devmgr`, `netsup` and `probe` build small fixed messages
  with `encode` and assert `Inline`.
- `rt::spawn::with_debug` re-encodes the head only (the strings handle index is unchanged; the debug handle is appended after it).
- **Launcher**: `MAX_REQ_BYTES = MAX_MSG_BYTES`, reads up to `MAX_MSG_HANDLES` handles; `decode_head` for the checks it makes today;
  forwards the strings VMO as it forwards every other handle (never maps or reads it: no authority, no copy).
  `proto::launch::MAX_HANDLES = abi::limits::MAX_MSG_HANDLES`.
- **Spawn protocol v2** (`proto/src/spawn.rs`): header `txid:u32, op:u16 (1), reserved:u16, nargs:u32, nenv:u32, strings_len:u32,
  flags:u32` (bit 0: the strings are in a VMO, the request's fourth handle; else inline after the program name); the program name (`u32`
  length + bytes) always inline; then the strings (each `u32` length + bytes). `HANDLES` 3, or 4 with bit 0. Inline requests up to
  `MAX_MSG_BYTES`. `decode` and the shell check ARG_MAX (as defined, counting the program name) and `ARG_STRLEN_MAX`: refused with
  a new status `proto::file::status::ARG_TOO_BIG = -119` (the next free number after `ABI_MISMATCH` -118), with its row in `docs/reference/FILE-STATUS.md`; libc maps it to E2BIG. `OP_SIGNAL`, `OP_TERM`, the replies and the retry ids (`request_ids.rs`) are unchanged.
- **libc** (`libc/src/spawn.rs`: `posix_spawn`, `posix_spawnp`, `execve`, `execv*`, `system`, `popen`): counts by Linux's rule before
  any handle is duplicated; E2BIG (7) over ARG_MAX or for a string of 131,072 bytes or more; strings over `INLINE_STRINGS` go in a VMO
  charged to the program's own job (freed when the shell closes its handle). `limits.h` `ARG_MAX` 2097152, and `sysconf(_SC_ARG_MAX)` (0)
  answers 2,097,152 (Linux answers RLIMIT_STACK / 4; `#define _SC_ARG_MAX 0` is already in `unistd.h:82`); the `args.c` acceptance
  prints `sysconf(_SC_ARG_MAX) >= 2097152` (true on the Linux host too). Until LLIM3 it stays EINVAL.
- **libc's environment is one growable array edited in place** (scan review 2026-12-16: `setenv`, `putenv` and `unsetenv`,
  `libc/src/compat.rs:1745-1820`, copy `environ` into a new `Vec` and leak it as a fresh array on **every** call: O(n) time and O(n)
  bytes leaked per call, unbounded once the environment has no count). New in `compat.rs`: `static ENV: Mutex<EnvArray>`, `struct
  EnvArray { v: Vec<*mut c_char> }`, always NUL-terminated (`v.last()` is null), owned by libc. `run_main` builds it from the startup's
  environment and points `environ` at `v.as_ptr()`. Each of `setenv`, `putenv`, `unsetenv` and `clearenv`, under `ENV`:
  1. **adopt** if the program assigned `environ` itself (`environ != v.as_ptr()`): copy its entries into a fresh `v` once (the program's
     array is the program's; not freed);
  2. find the name (linear: below) and **replace in place**, or **insert before the terminator** (`try_reserve(1)` first; refused:
     ENOMEM and nothing changes; a growth reallocates `v`, the old buffer is freed by `Vec`), or **remove** (`v.remove(i)`, order kept as
     glibc);
  3. set `environ = v.as_mut_ptr()`.
  Strings made by `setenv` stay leaked (a `getenv` result must stay valid: glibc's choice); arrays are never leaked. `getenv` stays a
  linear walk of `environ` with no lock (POSIX lets a program edit `environ` directly, so no index could be trusted; glibc, musl and the
  BSDs are linear; the length is bounded by ARG_MAX and lookups are a start-up matter): kept, checked. Memory: `v` on the process's
  heap, one pointer a variable.
- **The shell** (`init/src/bin/sh.rs`): reads requests with `MAX_MSG_BYTES` and up to 4 handles; reads the strings VMO (`vmo_read`, at
  most `BLOCK_MAX`) and closes it; `start_with` builds the `Startup` and calls `pack` with the new program's job, forwarding the VMO to
  the launcher with the stdio handles. A command ish starts directly is held to the same ARG_MAX and ARG_STRLEN_MAX and refused with
  "argument list too long" before anything starts. `suite.rs` `serve_spawns` reads requests the same way.
- Kernel builders (`kobjects.rs`, `interactive.rs`) compile against version 2 and stay inline.

Memory: the VMO is charged to whoever makes it and lives until the child has read it (or the child dies and its bootstrap channel's
queue goes). No kernel change.

## Acceptance check (written first)

1. Host, `proto/tests/wire.rs`: `startup_v2_golden_bytes` (inline) and `startup_v2_split_golden_bytes` (head and strings, the strings
   handle index 3 of 4) pin the layout; `startup_carries_100000_arguments`: 100,000 arguments and 1,000 environment strings, 1.9 MiB in
   all, encode `Split` and decode back equal; a 131,071-byte string passes, 131,072 is `StringTooLong`; 252 handles (244 namespace
   entries, 8 roles) pass, 253 is `TooBig`; a split header whose handle a role also names is `DuplicateHandle`; `strings_len` over
   `BLOCK_MAX` is `TooBig`. In `proto/src/spawn.rs`: the same for a spawn request, and the ARG_MAX boundary (exactly 2 MiB by the rule
   passes, one byte more is `TooBig`). All fail today (`TooMany`, `Limit`, `u16` lengths). A seeded loop of 10,000 cases (`proto` has no
   `proptest`; a small xorshift): random startups round-trip through `encode`, `decode_head` and `with_strings`, and random byte mutations
   of a valid message never panic (S4-SPEC 5's "fuzzed").
2. QEMU, C: `libc/tests/c/args.c` with a Linux transcript `args.expected` (`posix_tests.py --args-c`, live on Linux in the epic gate).
   The parent `posix_spawn`s itself in "child" mode (on the OS the suite's `serve_spawns` starts `hello`'s new `args` mode, which prints the
   same lines: the pattern of `ctest children`) with an explicit `envp` (the host's own environment is not counted); the child prints
   `argc`, `envc`, the total bytes and an FNV-1a of every string, for (a) 100,000 arguments of one to ten bytes, (b) one argument of
   131,071 bytes, (c) 1,000 environment strings of 1,000 bytes, (d) arguments totalling 2 MiB less 64 KiB by Linux's count; then E2BIG for a
   131,072-byte string and for 2 MiB plus 64 KiB in all. The suite test `a_c_program_passes_linux_sized_arguments` runs it. Fails today at
   (a).
3. QEMU, shell test (`scripts/s4e_shell_test.py`): ish sets 40 environment variables (its `$env` binding, SHELL-SPEC) and runs
   `busybox env | busybox wc -l`: at least 40 (fails today: the startup's 16); and `busybox sh -c` doubles a word to 200,000 bytes and runs
   `/bin/echo "$x" | busybox wc -c`: `200001` (libc, the spawn protocol and the shell with a VMO).
4. QEMU, C, `args.c` (the environment does not leak, at two sizes): a mode `env` run in a memory ceiling of 64 MiB (on the OS the suite
   starts it in a job of its own with page limit 64 MiB, as LLIM1's `hog` case; on the Linux host it sets `RLIMIT_AS` to 64 MiB above
   its start-up size itself). With `E` = 1,000 and then `E` = 10,000 variables (`setenv` of `V0..VE`): 100,000 `setenv` calls that
   overwrite `V0` with a 16-byte value, 1,000 that add new names, then `unsetenv` of every name: every call returns 0, `getenv` answers
   each last value, and the child exits 0: "env 1000 ok", "env 10000 ok". Fails today at both sizes (each call leaks an `8 × E`-byte
   array: about 800 MB and 8 GB; the child dies when the job refuses). Plus `environ` replaced by the program with its own 3-entry
   array, then `setenv`: the new value is found and the program's array is unchanged.
5. Mutation checks (PR description): leave the strings handle open after reading: the suite's handle count around 100 runs of `hello args`
   grows; drop the duplicate-handle check on `strings_handle`: the golden case fails.

## Tests and docs to update in the same PR

`proto/tests/wire.rs`, `review.rs`, `request_ids.rs`, the spawn unit tests (version-1 goldens replaced by version 2); `init/src/bin/hello.rs`
(`args` mode); `suite.rs` `serve_spawns`; TEST-TOOLS.md (`ctest args` row, the spawn protocol's tests); FILE-STATUS.md (`ARG_TOO_BIG`). SYSCALLS.md: no call changes.
S4-SPEC 5 and 6 were amended by the planning PR (OD408).

## Review and gates

**Fable review** (the startup message is the hand-over of every program's authority: handle validation, the launcher's accounting, HD4's
debug handle); its own feature PR. No lock census (userland). About 1,600 to 2,000 lines (proto ~500, its tests ~500, rt ~200, launcher,
sh, suite and libc ~480, the C test and transcript ~340).
