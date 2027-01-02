# LIBC-GAPS: what the programs we want still need from the libc

Measured 2026-11-17 with `scripts/libc_gap_survey.py` over every program in `third_party/fetched` (syntax-only compiles against
`libc/include`; the survey's limits are in its header and in `UV0-GAP-SURVEY.md` section 10: configuration macros are absent, so the
counts are lower bounds; "declared" is not "implemented"). This is the work list for "a complete libc, phase 1" (`WORK-PLAN.md`
plan 2, item 3); the owner's long-range goal is the whole C standard library as the survey can measure it, then the POSIX base.

| Program | Files | Undeclared functions | Constants | Headers | Notes |
|---|---|---|---|---|---|
| kilo, sqlite | 3 | 0 | 0 | 0 | built and running |
| tcc | 7 | 0 | 0 | `dlfcn.h` | `dlopen` is refused by design (no dynamic linking: UV Q2) |
| gzip | 12 | `getopt_long`, `unlinkat` | `O_SEARCH` | `getopt.h` | built with shims in `third_party/compat` |
| dash | 28 | `stat64` family | 20 | `getopt.h`, `histedit.h` | needs `fork` (S11); `histedit.h` is the optional line editor |
| busybox | 242 | `crypt`, the `utmpx` calls, `tzset` | 30 | none | built (about 90 applets) |
| coreutils | 30 | 26 (below) | 48 | `alloca.h`, `getopt.h` | gnulib: needs the `*at` family and wide characters |
| gnutar | 24 | 22 (below) | 27 | `alloca.h`, `strings.h`, `sys/file.h`, `sysexits.h`, `localcharset.h` | gnulib; see TIDY-UP T145 |

## The functions, ranked by how many programs want them

1. **The `*at` family** (`fstatat`, `unlinkat`, `faccessat`, `fchmodat`, `fchownat`, `linkat` (refused), `mkdirat`, `mkfifoat`
   (refused), `mknodat` (refused), `readlinkat`, `renameat`, `symlinkat`; `O_SEARCH`): needed by coreutils, gnutar, gzip. The
   libc already has `openat` over the path code, so each is a thin wrapper.
2. **`getopt_long`** (and `getopt.h`): gzip, coreutils, dash, tar. Written for the gzip port in `third_party/compat/getopt_long.c`;
   it belongs in the libc.
3. **`error`, `error_at_line`** (`error.h`): coreutils, tar.
4. **`execlp`/`execvp`/`execl...`**: coreutils, tar. Over the spawn grant.
5. **Small string and stdio items**: `bcmp`, `bcopy`, `index`, `rindex` (`strings.h`), `creat`, `ftello`, `fscanf`, `isblank`,
   `strtold`, `strxfrm`, `fpurge`, `mkostemp`, `sigwait`, `pthread_sigmask`, `tzset`.
6. **Headers**: `alloca.h`, `strings.h`, `sys/file.h` (`flock`: refused or advisory no-op), `sysexits.h` (constants only),
   `getopt.h`.
7. **Wide characters** (`wchar.h`, `wctype.h`, `uchar.h`): `mbrtowc`, `wcrtomb`, `mbsinit`, `iswspace` and friends, `wcwidth`; `wint_t`,
   `mbstate_t`. UTF-8 only (the system's one encoding, F6).
8. **Not planned**: `crypt`, `utmpx`, `dlopen` (no dynamic linking), `libedit` (an optional line editor), the 64-bit `stat64` names (a
   header alias is enough: `stat64` is `stat` here).

## Phase 1 (the batch for 2026-11-17 night)

Items 1 to 6 above and the UTF-8 core of 7, each with a C test (`libc/tests/c`, host libc as oracle where it can be) or a host test in
`cfmt`, and an entry in TIDY-UP for anything refused. Then re-run the survey (the counts above must drop), re-measure GNU tar and
record it in T145.

## Beyond phase 1 (the goal)

The rest of the C standard library as measured by a conformance corpus, not only by what our ports reference: `locale`, `regex`
(`pregex` exists), `iconv` (UTF-8 and ASCII/Latin-1), `setlocale`, `wordexp`, `mmap` for files and `fork` (S11, a separate decision),
and a portable test corpus (a public libc test suite is the oracle; which one is a decision for when phase 1 is done).

## Result of phase 1 (2026-11-17, same survey after the batch)

| Program | Undeclared functions before, after | Headers before, after |
|---|---|---|
| gzip | 2, 0 | 1, 0 |
| dash | 3, 0 | 2, 1 (`histedit.h`, optional) |
| coreutils | 26, 4 (`copy` and `S_TYPEIS*` are macros or its own, `strtold`) | 2, 0 |
| gnutar | 22, 0 (`fscanf` and `sigwait` were added after the first measurement) | 5, 1 (`localcharset.h` is gnulib's) |
| busybox | 5, 4 (`crypt` and the `utmpx` calls: not planned) | 0, 0 |

Built: the `*at` family (on the volume; `symlinkat` needs a file server with symlinks, which `memfsd` does not have yet), `getopt_long`
(`cfmt::getopt_long`, with the host's as oracle), `error`, `execl`/`execlp`/`execle`, `strings.h`, `creat`, `ftello`, `mkostemp`,
`pthread_sigmask`, `isblank`, `fpurge`, a no-op `flock`, `alloca.h`, `sysexits.h`, `stdbool.h`, `O_SEARCH`, the `stat64` names, and the
UTF-8 wide-character core (`cfmt::mb`, tested against `std`: `mbrtowc`, `wcrtomb`, `mbstowcs`, `wcstombs`, `wcs*`/`wmem*`, the `isw*`
classes, `towupper`/`towlower`, `wcwidth`, `uchar.h`), `fscanf`/`scanf` (over `cfmt::scan`, which now reports how much it used) and
`sigwait`. Not built: `strtold` (`long double` is a 128-bit float on this ABI), `crypt`, `utmpx`, `dlopen`, `libedit`.

## Phase 2, batch 1 (2026-11-18)

Survey re-run after phase 1 and before this batch: functions 8 (`crypt`, the three `utmpx` calls, `strtold`, and gnulib's `copy` and
`S_TYPEIS*`, which are its own or macros), constants and variables 104 distinct, headers 3 (`dlfcn.h`, `histedit.h`,
`localcharset.h`, none to be built). Most of the 104 are not libc: a program's own local names the survey cannot tell apart, and
configuration macros (`PACKAGE`, `VERSION`). The ones that are libc names, taken as this batch:

- the rest of POSIX's errno list with Linux's numbers and glibc's messages (`EROFS`, `EMLINK`, `EDQUOT`, `ETXTBSY`, `EFBIG`, `EPROTO`,
  `ESTALE`, `ECANCELED`, `EOWNERDEAD`, ... 23 names; the message table also gained the entries it was missing for 6, 8, 15, 16, 18, 19, 23,
  35, 37, 40 and the socket errors);
- `MB_CUR_MAX` (4: UTF-8), `LC_MESSAGES`, `AT_EACCESS`, `FNM_FILE_NAME`, `FNM_LEADING_DIR`;
- the termios names `VSTART`, `VSTOP`, `VSUSP`, `VEOL`, `CS5` to `CS7`, `FLUSHO`; `tcgetattr` now reports `VSTART` ^Q, `VSTOP` ^S and
  `VSUSP` ^Z (the console server's Ctrl-Z, OD124).

Checked on the OS in `ctest posix2` (the numbers against Linux's, every message present); the numbers and texts come from the Linux
headers and glibc, which the macOS development host cannot confirm, so they are not checked against a host run here. After: constants
and variables 87 distinct (busybox 30 to 20, coreutils 39 to 32, gnutar 23 to 20).

Not taken: `optreset` and `sys_siglist` (BSD and glibc-private names; dash and busybox have fallbacks), `ARPHRD_ETHER` and
`USER_PROCESS` (network device ioctls and `utmpx`, not planned), `strtold` (128-bit `long double`). The conformance corpus that
would measure the rest of the C library is still the owner's choice (which public libc test suite is the oracle); the plan does not
answer it.

## Phase 2, batch 2 (2026-11-18)

Header-level POSIX interfaces that need no new system support, each checked by the C transcript against the host's own libc (the
transcript harness compares the guest with a host build line by line): `<search.h>` (`insque`, `remque`, `lsearch`, `lfind`, the
`hsearch` family, `tsearch`/`tfind`/`tdelete`/`twalk`/`tdestroy`; T154 says where the tree differs from glibc's), `<sys/uio.h>`
(`readv`, `writev`), `<langinfo.h>` (`nl_langinfo`: `CODESET` is UTF-8, the one encoding), `<tar.h>`, `<cpio.h>` (constants) and
`<netinet/tcp.h>` (a wrapper: `TCP_NODELAY` was in `netinet/in.h`). The constants headers and `nl_langinfo` are not run against a host
(the macOS development host answers `nl_langinfo(CODESET)` differently and CI's Linux has no oracle step for them).

Still missing from the POSIX base list (headers that do not exist): `iconv.h` (UTF-8 and the single-byte sets), `wordexp.h`,
`monetary.h`, `nl_types.h`, `ftw.h`, `semaphore.h` (the OS has semaphores through `pthread`/futex but no `sem_*`), `syslog.h`,
`ulimit.h`, `complex.h`, `fenv.h`, `threads.h`, `aio.h`, `mqueue.h`, `sys/ipc.h` and the System V IPC set (not planned), `utmpx.h`
(not planned), `dlfcn.h` (not by design), `stropts.h`, `trace.h`, `fmtmsg.h`, `ndbm.h`.

## Phase 2, batch 3 (2026-11-18)

`<threads.h>` (C11 threads: `thrd_*`, `mtx_*`, `cnd_*`, `tss_*`, `call_once`) and `<semaphore.h>` (unnamed `sem_*`; `sem_open` and friends are
`ENOSYS`: no name to put a semaphore under), both header-only over the pthread layer, checked on the OS in `ctest posix2` (the macOS
development host has neither header, so the host transcript cannot cover them). Removed from the missing list above: `threads.h`,
`semaphore.h`.

## OF5 (2026-12-04): process-shared synchronisation, robust mutexes, requeue, named semaphores (object-finish)

The C library half of OF4's shared futexes (`libc/src/thread.rs`, `libc/src/psync.rs`; the headers carry the same text). What there is now, and what was missing before:

* **Process-shared objects.** `pthread_mutexattr_setpshared`/`getpshared`, `pthread_condattr_*pshared`, `pthread_barrierattr_*pshared`, `pthread_rwlockattr_*pshared` and `sem_init` with
  `pshared` (which was `ENOSYS`) put the object's futex on the VMO and offset of its word (`futex_flags::SHARED`): processes that map the memory (`MAP_SHARED`, a file's mapping, what a
  `fork` child inherits) lock, wait and wake on one object. `PTHREAD_PROCESS_PRIVATE` (the default) is the plain futex of the process, the same calls as before. Barriers, read-write
  locks, `pthread_mutex_timedlock`, `pthread_mutexattr_gettype` and the attribute getters did not exist: they do now (the barrier is destroyable as soon as every thread has returned from the
  wait; the read-write lock prefers readers, as glibc's default does, and waits with a **bitset**, readers and writers on one word, so that an unlock wakes the kind it wants).
* **Robust mutexes** are PI futexes (OD270): `pthread_mutexattr_setrobust`, `EOWNERDEAD` for the lock that finds the owner dead (the lock is held, the mutex inconsistent),
  `pthread_mutex_consistent`, `ENOTRECOVERABLE` for a mutex unlocked while inconsistent. The kernel poisons the word only when waiters were queued; a word whose owner died with none is
  found dead by the next lock (the kernel poisons it then). The mutex keeps its robust state in its own `kind` word, not in the futex word, so that the kernel can queue the waiters of a
  recovered mutex as on any lock. `PTHREAD_PRIO_INHERIT` makes a mutex a PI futex too; `PTHREAD_PRIO_PROTECT` (a ceiling) is `ENOTSUP`. A mutex that is not robust and whose owner died is
  `ENOTRECOVERABLE` to the next lock (held for good on any system; the call says so instead of sleeping for ever).
* **`pthread_cond_broadcast` by `futex_requeue`**: one waiter wakes and the rest move onto the mutex's word, so they wake one after another as it is unlocked and do not all fight for
  a lock the broadcaster holds. The lock a waiter comes back from the wait with is marked "with sleepers", which is what makes the unlock wake the next. A requeue is made only onto a plain
  mutex of the same sharing as the condition variable (a PI word's waiters are queued by the kernel's own unlock, which a plain requeue bypasses; there is no requeue-PI), and, for a
  shared condition variable, only onto a mutex in the same mapping (the two are found by their distance, valid in every process that maps the region: checked with `process_map_info`
  by each side); every other case, and a requeue that finds the word changed, wake everyone. A condition variable counts its waiters, so a signal or a broadcast with no waiter makes no
  call. The condition variables do not use bitsets (one kind of waiter). `pthread_cond_t` is 16 bytes (was 4): it keeps the mutex's word for the requeue.
* **Named semaphores** (`sem_open`, `sem_close`, `sem_unlink`; were `ENOSYS`): a semaphore is a page of a file under `/tmp` (`/tmp/sem.NAME`), as glibc keeps its in `/dev/shm`, mapped
  `MAP_SHARED`; the mapping is the file's VMO, so the semaphore is process-shared. The creator makes the file with `O_EXCL` and marks the semaphore ready last, an opener waits for
  the mark. One name in one process is one address until `sem_unlink`. The semaphores are in the C library and no longer header-only (the old `sem_t` over a mutex and a condition
  variable); `sem_t` is still 32 bytes.
* **POSIX shared memory and the semaphore limits** (found by the Open POSIX group, OF5): `shm_open` and `shm_unlink` (`sys/mman.h`; an object is a file `/tmp/shm.NAME`, as a semaphore is `/tmp/sem.NAME`; map the descriptor `MAP_SHARED`; descriptors are not close-on-exec in this library at all), `sysconf(_SC_SEM_NSEMS_MAX)` (-1, no limit) and `_SC_SEM_VALUE_MAX`; `sem_unlink` of a string that cannot be a name is `ENOENT`, as glibc says it. The Open POSIX process-shared group (`ctest pts pshared`, `libc/tests/c/pts.pshared.list`) runs 43 cases, all passing at one, two and four harts; the cases that do not run are in `pts.pshared.skipped` (`sem_init/7-1` for a limit this OS does not have; four deferred by the owner's direction: T334).
* **Shared objects in ordinary memory.** The kernel refuses a shared futex (BAD_STATE) in a mapping a write can replace the page of: every private or copy-on-write mapping, which is all the
  memory of a process that has forked (its globals, heap and stacks). POSIX lets a `PTHREAD_PROCESS_SHARED` object live anywhere, so a shared wait that is refused falls back to the private
  futex and a shared wake (while any wait has fallen back) also wakes the private key: such an object works among the threads of one process (it cannot be shared with another process,
  whose copy it is not), and its timed waits time out. A shared PI futex there has no such fallback (`EINVAL`). A condition variable's `pthread_cond_destroy` waits for the waiters a
  broadcast woke or moved (they touch it once as they leave). A read-write lock and a semaphore keep their sleeper counts in the same 64-bit word as the futex word (both types begin with an
  `unsigned long`), so that an unlock or a post is one atomic step.
* **Not as POSIX says.** A mutex that is not robust, whose owner died, is `ENOTRECOVERABLE` (POSIX: it deadlocks). `sem_wait` is not interrupted by a signal handler (`EINTR` is never returned).
* **Sizes** (pinned by `_Static_assert`s in `libc/tests/c/pshared.c`, built on the OS): mutex 24, mutex attribute 4, condition variable 16, barrier 32, read-write lock 16, `sem_t` 32.
* **`rt::start_arg` is per thread** (T244, folded in): `rt_start` keeps the argument in a block on the thread's stack that `tp` points to (when the creator gave the thread no `tp` of its
  own), and the C library's thread control block begins with the same two words. A thread that was started with a `tp` of its own answers 0.

Checked by `ctest pshared` (`libc/tests/c/pshared.c`: the same program on a Linux host, whose transcript is `pshared.expected`) in the shell test, and by the suite's
`threads_started_at_the_entry_each_read_their_own_argument` (T244). **The Open POSIX Test Suite's tests of these interfaces have not been run**: the sources were not at hand when OF5
was built (they are fetched, and fetching needs the owner's say). `libc/tests/c/pts.pshared.list` names the directories (`pthread_mutexattr_setpshared`, `pthread_condattr_setpshared`,
`pthread_barrierattr_setpshared`, `pthread_rwlockattr_setpshared`, `sem_init`, and optionally `sem_open`, `sem_close`, `sem_unlink`, the robust-mutex ones); `ctest pts pshared` runs every
`.c` in them but what `pts.pshared.skipped` names. The group is built and run only once its transcript is committed (`python3 scripts/posix_tests.py --pshared-write` with the sources
fetched: read the transcript, list in `pts.pshared.skipped` what the OS cannot pass for a reason of design, run the shell test), because a case that does not compile against the
C library's headers would stop the build of every program. The `fork/1-1`, `fork/14-1`, `fork/21-1` and `pthread_atfork/3-3` cases of `pts.skipped` named missing `sem_open` and
process-shared `sem_init` as their reason; both exist now, and the cases have not been run against them.

Not done: `pthread_mutexattr_setprioceiling` and the ceiling protocol, `pthread_condattr_setclock` (a timed wait is on the wall clock, which is time since boot here), requeue onto a
PI mutex, `pthread_spin_*`.


## EPL2 (2026-12-14): `eventfd`, `timerfd`, `signalfd` (OD403)

Built, with `sys/eventfd.h`, `sys/timerfd.h` and `sys/signalfd.h`; checked by `ctest fdkinds` against a Linux host's transcript.

Not done, and answered as follows. `TFD_TIMER_CANCEL_ON_SET` is `EINVAL`: nothing tells a program of a step of the wall clock. There is no wall clock in the C library
(`clock_gettime(CLOCK_REALTIME)` is time since boot), so a `CLOCK_REALTIME` timer is on the monotonic clock and `clockd`'s offset is not applied (`Q-LIBCWALL`). None of the three descriptors is
passed to a spawned program (a `fork` child has them). A signal passed on by the shell has `ssi_pid` 0: the sender is not told. `EPOLLET` is still `EINVAL` (EPL3).

## EPL3 (2026-12-14): `EPOLLET` (OD404)

Built: `EPOLLET`, with or without `EPOLLONESHOT`, for every descriptor epoll takes (the `EINVAL` of EPL1 and EPL2 above is gone). What differs from Linux is in OD404 (5): a
`socketpair`, TCP or UDP socket gives no `EPOLLOUT` edge for room that was never gone, and the terminal's read-ahead has no host oracle.

## T334 (2026-12-30): the Open POSIX process-shared group's skipped cases

Built, for the cases the group had left out: `setpwent`, `getpwent`, `endpwent` (the database is the session's one user), `sysconf` of `_SC_MAPPED_FILES`,
`_SC_THREAD_STACK_MIN`, `_SC_THREAD_PROCESS_SHARED` and `_SC_CLOCK_SELECTION`, `PTHREAD_STACK_MIN`, `pthread_condattr_setclock` and `getclock` (`CLOCK_MONOTONIC`
is honoured by `pthread_cond_timedwait`), EINVAL for a `pthread_cond_timedwait` time of bad nanoseconds, and EDEADLK for a lock call by the thread that holds a
read-write lock's write side (and EINVAL for a timed lock's bad nanoseconds). 32 cases more run; `pts.pshared.skipped` says why the other 12 do not.

Found and not changed. A program of the system's own (`/bin/ls`, not BusyBox's applet) that a C program `exec`s with its standard output redirected to a file or
`/dev/null` ends 1: only a C library program takes a descriptor. `pthread_setschedparam` and `sched_get_priority_min` are not built (SCHED-SMP-SPEC 5.9 maps the
first to `thread_set_sched`); of the four cases that call them,
three have no passing Linux verdict and the fourth (`rdlock/2-3`) passes there only by reader preference.

## 2026-12-31: thread scheduling (SCHED-SMP-SPEC 5.9)

Built: `pthread_setschedparam`, `pthread_getschedparam`, `pthread_setschedprio`, `pthread_attr_{set,get}{inheritsched,schedpolicy,schedparam,scope}`,
`sched_setscheduler`, `sched_getscheduler`, `sched_setparam`, `sched_getparam`, `sched_get_priority_min`, `sched_get_priority_max`, `sched_rr_get_interval`, and a
`fork` child runs as its parent's thread did. `SCHED_FIFO` and `SCHED_RR` priority 1 to 32 are base priority 32 to 63; `SCHED_OTHER` is the normal band. A
priority above the job's maximum is `EPERM`. What is reported is the base priority, not a lent one.

Differences from Linux, and what is not built. `SCHED_RR` does not rotate in the real-time band (the kernel stores the bit: T268, T107). Waiters of a plain
mutex, a condition variable, a semaphore and a read-write lock are not granted by priority (`pthread_rwlock_rdlock/2-3` and `pthread_rwlock_unlock/3-1` fail for
it). `exec` and `posix_spawn` start a program at its job's ordinary priority, not its caller's. A `sched_*` call naming another process, or a thread id, is
`EPERM` or `ESRCH`: a process holds no handle to another's thread. The priorities are 1 to 32, not Linux's 1 to 99. There is no `SCHED_BATCH`, `SCHED_IDLE`,
`SCHED_RESET_ON_FORK`, `nice`, `setpriority`, `posix_spawnattr_setschedparam` or priority-ceiling mutex.

Also (found in review): a thread that leaves a real-time policy for `SCHED_OTHER` is at the normal band's default (10), not where it was before;
`sched_rr_get_interval` answers 10 ms for `SCHED_RR`, which does not rotate; in a `vfork` child the calls that set scheduling succeed and do nothing
(the child runs in its parent's thread, and `exec` carries no scheduling). From a program's first attempt at a real-time policy its signal thread, watchdog and timers' notifier run at the top of the normal band (31), in a job whose maximum is 31 or more. A real-time thread that computes for ever does not stop a signal, but delays it: on the one hart it has, the signal thread runs in the normal band's share (NM1, at least 20 ms of each 100 ms window; a job's default budget is the whole window), so a signal waits up to some 80 ms, at worst about 160 ms, where on Linux it is at once; with a smaller budget the thread is demoted to 31 when it is spent and takes 10 ms turns with the library's threads. That is for the library's threads: the handler runs on the thread the signal goes to, and an ordinary thread (10) under real-time threads demoted to 31 waits as long as they compute. **A library lock has no priority inheritance** (signal table, timers' notifier, heap, thread start): a thread below 31 preempted in one, and then starved so by the program's real-time threads, holds off signal delivery and timers' functions for as long (work item T425). A `SIGEV_THREAD` function runs at the priority of the thread that made the timer, or its attributes' (glibc: the priority of the thread that made the process's first such timer). A priority the job no longer allows, or attributes that ask for one above it, lose the expiry's notification with no error.

Correction to the record above that `sem_wait` never returns `EINTR`: it does, after any handler, `SA_RESTART` or not (USER-VIEW-SPEC; Linux restarts it).

## Signal handlers left for good (handler-levels, OD513, OD514)

A handler's entry and each `jmp_buf` hold the thread's signal words whole, and a return, a changed `pc` or a `siglongjmp` puts them back. The entries
are in the thread's block. What is left:

* **A jump the library cannot see out of a handler** (the program's own assembly, `__builtin_longjmp`): the handler's words stand until the next push
  (a library call, or a signal) made where its entry is seen to be dead: above its frame on the same stack, off the alternate stack, or in its
  place. Until then an asynchronous cancellation waits and a kept call's slot stays taken. A handler over the program's own code has no entry and
  leaves nothing. `siglongjmp` is always seen: use it.
* **A stream held by a call that such a jump left** stays the thread's until the thread ends: its other calls go on using it, other threads wait for
  it, and `exit` and `fflush(NULL)` from another thread wait for it if it has output buffered. `siglongjmp` and a changed `pc` give it back at once.
* **Stacks of the program's own making** (user-level threads): nothing on one is inferred dead. An entry taken inside a library function that is no
  wait (a fault in `memcpy`) is never inferred dead on any stack. A stream's entry there goes when its very place is used again; eight left at eight places fill the thread's table, and a later call's stream is then not entered, so not even a seen exit lets it go before the thread ends. Stacks carved out of a thread's first stack (a local array) are not told from it. A stack given by
  `pthread_attr_setstack` is its thread's own, by the bounds given: what else lies in that mapping is not.
* **Eight** handlers with something of the library's under them, or eight waits, at once on a thread: at that no handler is run on it (the signal
  stays pending; a fault ends the process with `SIGSEGV`). A thread that jumps unseen out of handlers over library calls from 8 places on program-made stacks gets no more handlers. With 8 streams held at once a further take is not recorded, and a `siglongjmp` out of
  its call does not give that stream back.
* **User-level threads switched from a handler** are followed only last-in, first-out. A handler's return, or its changed `pc`, lets go of no
  stream taken since that handler was delivered, whoever took it. A `siglongjmp` reads the innermost handler the words name, which after a switch the
  library did not see may be another thread's: it can then let go of a stream of that thread's suspended call (kept: releasing by position
  instead would keep the stream of a coroutine that jumps out of its own stream call until its thread ends). The same can follow a changed `pc`
  once a return out of order has cut the other thread's handler entry: a later changed `pc` out of a wait goes back past its stream. A handler that loads another thread's
  context taken under it leaves the calls of those between, as the contract says. A context taken in a wait and resumed after it was left ends the
  process with the named line. At most 8 can be preempted inside a library wait.
* **A step inside a library function**: a handler that moves the `pc` of a context taken inside a library function ahead by at most 16 bytes, `sp`
  unchanged, stays in the function. A larger or backward move leaves it.
* A call left by a jump the library does not see, which had lifted the mark of an input wait around it (a handler's stream call over that wait),
  leaves the mark lifted: `exit` and `fflush(NULL)` then wait for that input, as after a `siglongjmp` out of such a call.
* The case #1697 left open, a `siglongjmp` out of a handler that interrupted a stream call, back into a handler over an input wait on that stream: narrowed, not closed. The jump is seen, so the call's hold is released and the wait's mark is put back if the call left nothing buffered. With output left buffered the mark stays lifted, so that no walk passes over it: `exit` and `fflush(NULL)` from another thread wait for the input, and the output is written as that wait ends. (`stdiolock` drives the case with nothing buffered; the other half is read from the code, `leave_holds` and `pop`.)
* A handler that loads (`setcontext`, or by writing its own context) the context of a handler taken in the program's own code (which leaves no entry), past library calls that other handlers made in between, is followed out of the call it interrupted only. The streams the others hold stay the thread's until it ends. What else they counted (a parked place, that the thread is in a call, a clock watched) goes at the next look that finds their entries dead by position; on a stack of the program's own making it stays, and with four parked places so taken the thread runs no more handlers. `main` does not follow it either (a frame's return there puts back the mask and the registers alone), so nothing that worked is lost.

## The main thread's end and a program's own stack (T52)

* `pthread_exit` from the main thread ends that thread alone; the last of the program's threads to end calls `exit(0)`. The
  library's own threads are not counted; a `SIGEV_THREAD` notification that is running is a thread of the program's, an armed
  timer with none running is not, so it does not keep the process alive (glibc's helper thread does).
* A thread on a stack given with `pthread_attr_setstack` has no guard below it, and the signal frames of its handlers go on it.
  `pthread_create` with a `SIGEV_THREAD` attribute takes its stack size only.
* The default stack stays 256 KiB (owner).
* After the main thread has ended, `fork` from the thread that is left is refused (`ENOSYS`), as from any thread but the first.

## `fork` from a signal handler (fork-frames)

* A server call whose request the server had read when the signal came is the parent's: in the child it ends with `EINTR`, also
  under `SA_RESTART` (Linux restarts it), and sends nothing. So does one whose request was still queued: it may carry the end of a
  reply channel that the parent's wait has too.
* A wait with a reply channel of its own (`flock` and `F_SETLKW`) is asked again by the child under `SA_RESTART`, and ends with
  `EINTR` there without it. A handler that forks while the library's cancel of such a wait, or the request for it, is under way
  leaves the child `EINTR`.
* Waits that sent nothing (a pipe, a mutex, a sleep) go on in both as on Linux.
* The handler, in the child, is shown the `ucontext` as the signal made it: a `pc` or a register that says an address of the
  system library says the parent's, and is moved as the handler returns. An integer of the program's that lay in the parent's
  library pages as the signal came is moved too.
* In a `fork` child made from a nested handler, loading the context of a handler further down, taken inside the system library, before that
  handler has returned, goes to the parent's address for the library and ends in `SIGSEGV`: only the returning frame's registers are moved.

## Running programs (DL4, OD517), 2027-01-01

* **`mprotect` that adds write access to a program's own text or read-only data is refused** (`EACCES`). Linux gives the process a private copy; here
  the pages are the program file's own, shared by every process that runs it and mapped from a handle that cannot write. A program that patches its own
  code (a software breakpoint set by itself, a self-relocating stub) does not work.
* **`execve` and `posix_spawn` look at the execute bit of a file named by a path** (`EACCES` without it): a `#!` script and an interpreter that is a
  path. A bare name or `/bin/name` is a program of the image, all marked, in a directory nothing can change.
* **No `fexecve` or `execveat`** (not declared). A program is started by its name in `/bin` or as a `#!` script by path.

