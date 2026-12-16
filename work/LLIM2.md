---
id: LLIM2
kind: slice
title: "libc-limits 2: stdio streams, atexit and thread keys with no count; FD_SETSIZE 1024 and select up to the soft limit (OD393); sysconf answers the limits"
area: libc
horizon: long
complexity: M
change_risk: M
epic: libc-limits
blocked_by: []
refs: [LLIM0, OD406, OD408, OD373, OD374, OD393, S9-SPEC, T52]
---

**What.** The C library's own fixed tables become growable lists, `select` takes OD393's figures (decided 2026-12-14, not built: no
other item holds it), and `sysconf` answers the limits programs ask about.

## Today

- **Streams**: `libc/src/file.rs:279-283` `struct OpenList([*mut File; 64])`, `static OPEN`; `fopen`/`fdopen` (`:339`) and `tmpfile`
  (`:653`) register at `:367-380` (EMFILE when full, `:371`); `fclose` unregisters by linear search (`:420-427`); `flush_all` walks it
  (`:286-296`). `libc/include/stdio.h:11` `FOPEN_MAX 64`.
- **atexit**: `libc/src/stdlib.rs:317-343`: `static mut ATEXIT: [Option<extern "C" fn()>; 32]`, `ATEXIT_N`; `atexit` returns -1 past 32
  and is not thread-safe; `run_atexit` pops last-first, so a handler registered by a handler runs next (glibc's behaviour). Called from
  `exit` and `libc/src/start.rs:171`.
- **Thread keys**: `libc/src/thread.rs:25` `KEYS = 32`; per thread `keys: [*mut c_void; KEYS]` in `Tcb` (`:58`, set up at `:117`);
  `static KEY_USED: Mutex<[bool; KEYS]>` (`:1290`); `pthread_key_create` EAGAIN past 32 (`:1292-1307`); `pthread_setspecific` EINVAL and
  `pthread_getspecific` NULL for `key >= KEYS` (`:1320-1338`). No `PTHREAD_KEYS_MAX` in the headers.
- **select**: `libc/src/poll.rs:1052-1058` `FD_SETSIZE = 256`, `FdSet { bits: [u64; 4] }`; `select` refuses `n > FD_SETSIZE` with EINVAL
  (`:1068-1071`, OD374); `libc/include/sys/select.h:4-7` `FD_SETSIZE 256` and the macros. `poll` already accepts `nfds` up to the soft
  limit (`poll.rs:1040`).
- **sysconf**: `libc/src/compat.rs:454-466` answers `_SC_OPEN_MAX`, `_SC_PAGESIZE`, `_SC_CLK_TCK`, `_SC_SEM_NSEMS_MAX`,
  `_SC_SEM_VALUE_MAX`; anything else is EINVAL, including `_SC_ARG_MAX` and `_SC_NPROCESSORS_ONLN` (declared `libc/include/unistd.h:82,88`).
  `libc/include/limits.h:7` `ARG_MAX 131072`.
- Pinned by `libc/tests/c/fdthreads.c:563-565` (`select(FD_SETSIZE + 1)` is EINVAL on the OS) and `fdthreads.expected`;
  `transcript.c:663,921` (one `atexit`, unchanged).

**Kept, checked** (not limits under OD406; the PR says so): `libc/src/sig.rs:222` `SENDERS: [AtomicU64; 64]` (one per signal number,
Linux's 64); `libc/src/spawn.rs:148` `STOPPED: [AtomicU64; 32]` (a lock-free sample of stopped children for the signal check; one past
it is still found by `waitpid` and the port: a cache, not a count); `compat.rs:1437` `d_name: [u8; 256]` (Linux `NAME_MAX`); `term.rs:32`
`c_cc: [u8; 32]` (Linux `NCCS`); `compat.rs:2350` `CTIME_BUF`; `spawn.rs:784` `VFORK_BUF`; `file.rs:245` `STD`; `psync.rs:509,535`;
`fd.rs:929-932` `DATA_BUDGET` (sized to the job's queued-bytes allowance, OD374; quota-defaults owns that allowance); `compat.rs:593`
`AGAIN_TRIES` and `rt/src/direct.rs:19` `MAX_TRIES` (retry bounds, AC6); `rt/src/service.rs:857,860` `BATCH`, `PACKETS` (work per wake);
`rt/src/net.rs:32` `LATE`; (`rt/src/net.rs:29` `REPLY_MAX` 4096 is not kept: it is raised by NLIM4 (OD411), not here); `rt/src/blk.rs:32` `DATA_BYTES` (the block ring's data area, SIO3); `hsearch`'s fixed `nel` table
(POSIX's and glibc's, T154). `sockshim/` and `libsys/` hold no fixed tables. `environ` is a leaked `Vec`.

## Design (OD408)

1. **Streams** (`file.rs`): an intrusive doubly linked list, as musl's: `File` gains `prev` and `next` (`*mut File`) and `popen_pid:
   c_int` (0: not a `popen` stream); `OPEN` becomes
   `Mutex<*mut File>` (the head). `fopen`, `fdopen` and `tmpfile` link at the head (O(1), cannot fail: the EMFILE branch goes; the only
   refusals left are `malloc`'s ENOMEM and the descriptor table's EMFILE, as glibc's); `fclose` unlinks (O(1)); `flush_all` walks under
   the lock as today. Same mutex, same callers: the lock order does not change. `FOPEN_MAX` becomes 16 (glibc's: what POSIX
   *guarantees*, not a cap); `sysconf(_SC_STREAM_MAX)` (5) answers 16, as glibc's. **`popen` and `pclose` keep no list** (scan review
   2026-12-16: `libc/src/spawn.rs:1238` `POPEN: Mutex<Vec<(FILE, pid)>>` is searched and shifted by `pclose`, and was bounded only by the
   64 streams this item removes): `popen` stores the child's pid in the stream's `popen_pid` (as musl's `pipe_pid`); `pclose` reads it in
   O(1), EINVAL (22) when it is 0 (not a `popen` stream), then `fclose` and `waitpid` as now. `POPEN` and its unchecked `push` go.
2. **atexit** (`stdlib.rs`): `static ATEXIT: Mutex<Vec<extern "C" fn()>>`; `atexit` pushes after `try_reserve(1)` (refused: returns -1)
   and is thread-safe; `run_atexit` pops one entry under the lock and calls it with the lock released, until the list is empty, so a
   handler registered by a handler runs next, last-first, as now and as glibc (holding the lock across the call would deadlock that
   case). `sysconf(_SC_ATEXIT_MAX)` (87) answers `i32::MAX` (glibc's).
3. **Thread keys** (`thread.rs`), no count, and no search for a free key (scan review 2026-12-16: `position(|u| !u)` from key 0,
   `thread.rs:1295`, is O(keys) per create once there is no count): `KEY_USED` becomes `Mutex<fdtable::Ids>`, a new pure type in `fdtable` (the
   pure crate of libc's tables, host-tested; libc itself builds only for the user target): `struct Ids { next: u32, freed:
   BinaryHeap<Reverse<u32>>, live: Vec<bool> }`, methods `take() -> Option<u32>` and `give(id) -> bool`. `pthread_key_create` pops the lowest freed key (a freed key is reused lowest first, as
   now) or takes `next` and increments it; `live` (indexed by key, grown with `try_reserve` when `next` passes its length) is what
   `pthread_key_delete` checks and clears (deleting a key not live is EINVAL, as glibc) before pushing it on `freed`. Both are O(log
   freed); `freed` and `live` are grown with `try_reserve` before anything changes (refused: EAGAIN from create, POSIX's code; delete
   reserves `freed`'s room at the create that made the key, so it cannot fail). On the process's heap, under the same mutex. Per thread, the first 32 values stay inline
   (`keys: [*mut c_void; 32]`, the hot path unchanged) and the rest are in `more: *mut Vec<*mut c_void>`, owned by the thread's `Tcb`,
   grown by `pthread_setspecific` (refused: ENOMEM, a POSIX error of that call), freed with the `Tcb`; `pthread_getspecific` of a key past
   the thread's length is NULL. No `PTHREAD_KEYS_MAX` in `limits.h` (POSIX allows omitting an indeterminate limit);
   `sysconf(_SC_THREAD_KEYS_MAX)` (74) answers -1 with errno untouched. Key destructors and stale values after delete and re-create stay
   T52's.
4. **select** (OD393): `FD_SETSIZE` 1024 (`poll.rs`, `sys/select.h`). `select(n, ...)` accepts `0 <= n <=` the soft RLIMIT_NOFILE
   (EINVAL otherwise, as Linux's `n > max_fds`) and reads and writes each non-null set as `n.div_ceil(64)` words at the pointer (a caller
   with descriptors past 1023 passes a larger allocation, as on Linux). Only those words are written back (`:1105` already does).
5. **sysconf** (`compat.rs`) adds, with their `#define`s in `unistd.h`: `_SC_STREAM_MAX` (5), `_SC_ATEXIT_MAX` (87), `_SC_THREAD_KEYS_MAX` (74) as above, `_SC_NPROCESSORS_CONF` (83) and
   `_SC_NPROCESSORS_ONLN` (84) from the system page's `HARTS_ONLINE` (`libsys/src/page.rs:19`). `_SC_ARG_MAX` stays as today (EINVAL) and
   `limits.h` `ARG_MAX` stays 131072: both are LLIM3's, which makes the 2 MiB limit true. Unknown names stay EINVAL.

No ABI or wire change; no new lock.

## Acceptance check (written first)

A new C program `libc/tests/c/limits.c` with a Linux-host transcript `limits.expected` (`scripts/posix_tests.py --limits-c`, built and
compared live on Linux by `--wait-self-test` in the epic gate's `host (rest)` job, as `pollmany.expected`), run on the OS as
`ctest limits` in the shell test (`scripts/s4e_shell_test.py`), under a few seconds:
- **2,000 streams at once**: `setrlimit(RLIMIT_NOFILE)` soft 2,100, then `fdopen(dup(p[1]), "w")` 2,000 times on one pipe (a `dup` shares
  the description: no new handle or kernel object, so it fits the shell session's 256-object job), a line written to each,
  `fflush(NULL)`, every `fclose`; the reader counts 2,000 lines: "2000 streams". Plus 100 `fopen`s of one file under `/tmp`. Fails today
  at 64 (EMFILE).
- **1,000 `atexit` handlers**, the last of which registers one more: the handlers print the order (the transcript pins it). Fails today
  at 32.
- **2,000 thread keys** made, set and read back in two threads, then deleted: "2000 keys". Fails today at 32.
- **select past 1024**: three pipes whose read ends are `dup2`'d to descriptors 1,050, 1,300 and 1,500 (soft limit raised first), sets of
  `1501.div_ceil(64)` words on the heap, written one at a time in a known order: each `select(1501, ...)` reports exactly the ready ones;
  `select(FD_SETSIZE + 1, ...)` with an `fd_set` and no descriptor past 1023 is accepted; `n` over the soft limit is EINVAL. Fails today
  (EINVAL past 256).
- **200 `popen` streams at once** (`popen("exit N", "r")` for N = 0..199 by `/bin/sh`'s `exit`, the transcript's figures), closed by
  `pclose` in reverse order: each returns its child's status `N << 8`; then `pclose` of an `fopen` stream is -1 with EINVAL. Fails today
  past 64 streams.
- **Keys at two sizes, step-counted**: `fdtable/tests/ids.rs` drives `Ids` as `pthread_key_create` and `_delete` do: creates `K` = 10,000 and `K` =
  100,000 keys, deletes every third, creates `K / 3` again: the entries inspected per create are at most `2 + log2 K` (a test-only
  counter on the heap's sift steps; the old `position` scan inspects about `K / 2`), the keys reused are the freed ones lowest first, and
  deleting a key twice is EINVAL.
- `sysconf(_SC_ATEXIT_MAX) > 0`, `_SC_STREAM_MAX >= 8`, `_SC_THREAD_KEYS_MAX` is -1 or at least 1024 (printed as the predicate, so
  glibc's 1024 and our -1 agree), `_SC_NPROCESSORS_ONLN >= 1`, `FD_SETSIZE == 1024`.

Mutation checks (PR description): put back the 64-entry list: the stream case fails at 64; hold the lock across the handler call in
`run_atexit`: the re-registering handler deadlocks (the step's timeout names it).

## Tests and docs to update in the same PR

`libc/tests/c/fdthreads.c:563-565` and `fdthreads.expected` (the refusal past `FD_SETSIZE` becomes acceptance up to the soft limit; the
host branch at `:563` goes). TEST-TOOLS.md: a `ctest limits` row; the `ctest fdthreads` row. A dated note on `work/T52.md` is already
there (keys). OD393 is built: the PR says so.

## Review and gates

Default review. No lock census. About 800 to 1,000 lines (libc ~330, `fdtable::Ids` and its test ~110, the C test and its transcript ~420, scripts and
docs ~100).
