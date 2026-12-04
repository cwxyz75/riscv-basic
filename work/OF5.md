---
id: OF5
kind: slice
title: Process-shared synchronisation in the C library: mutexes, condition variables, semaphores, barriers, read-write locks, robust mutexes
area: libc
horizon: long
complexity: M
change_risk: M
epic: object-finish
blocked_by: []
refs: [OBJ0, OD265, OF4, T74, T244, S11-MMAP, S11-FORK, LIBC2]
---

**Folds in** T244 (closed into this item in the planning PR; `git show e9dbab8b:work/T244.md`): `rt_start` stores a thread's `a0` in
a process-wide `START_ARG`, so `start_arg()` returns whichever thread stored last. Keep the argument per thread (hand it to
`app_main`, or keep it in the thread's `tp` slot) and remove the global.

**What.** The libc half of OF4, as the kernel half's acceptance from user space:
- `pthread_mutexattr_setpshared`, `pthread_condattr_setpshared`, `pthread_barrierattr_setpshared`, `pthread_rwlockattr_setpshared` and
  `sem_init` with `pshared` (today `semaphore.h` returns ENOSYS for it), on the SHARED futex flag; named semaphores (`sem_open`) if the
  libc has a way to a shared mapping by name (otherwise record it as a tidy item with its reason, not a silent gap).
- Robust mutexes: `pthread_mutexattr_setrobust`, `EOWNERDEAD`, `pthread_mutex_consistent`, `ENOTRECOVERABLE`, on the PI futex's
  owner-died bit (OF4: a robust mutex is a PI futex whatever its protocol).
- `pthread_cond_broadcast` by `futex_requeue` (wake one, requeue the rest onto the mutex), private and shared, and the wait paths
  on the bitset where read-write locks and conditions gain from it.
- `PTHREAD_PROCESS_PRIVATE` behaviour unchanged and still on the private fast path.
- The default `pthread` objects stay the size POSIX programs expect (`sizeof` checks in the header tests).

**Oracle.** Independent of the code written here: the Open POSIX Test Suite's tests for those attributes and calls, through
`scripts/posix_tests.py` (LTP 20240524, fetched by `make fetch-third-party` as for `mmap` and `fork`; add the new directories to its list
and its `--self-test`), and host-compiled C programs in `libc/tests/c/` that print the same transcript on Linux. A shell-test line
runs a forked child and its parent on a shared mutex and a shared semaphore at `-smp 2` and `-smp 4`.

**Acceptance.** Every listed Open POSIX test passes or is listed in `libc/tests/c/*.skipped` with its reason (a skip for "needs a
feature the OS refuses by design" only); the shell-test line; no `ENOSYS` left for `pshared`; T244's test (two threads started at the
entry with different arguments each read their own). Docs: `docs/records/LIBC-GAPS.md` and the libc header comments.

**Status at the epic's landing (built in #784; open for the oracle only).** The libc half is built and merged: process-shared mutex,
condvar, barrier, rwlock and semaphore, `sem_open`, robust mutexes, requeue broadcast, T244 (see OD273 and `LIBC-GAPS.md`). Left,
and the reason this item stays open: the Open POSIX Test Suite oracle was never run, because its sources are not fetched in the
engineer's checkout and fetching needs the owner's permission. To finish: `FETCH_ONLY=posixtest make fetch-third-party`, then
`scripts/posix_tests.py --pshared-write` to commit `libc/tests/c/pts.pshared.expected`, list any skips in `pts.pshared.skipped` with
reasons, and fix what fails. Until then CI runs no Open POSIX test for this group. Also note: `pthread_cond_t` grew from 4 to 16
bytes (requeue needs the mutex address), against this item's "sizes unchanged" (OD273).
