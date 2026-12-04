---
id: LSC3
kind: slice
title: "libc-scale 3: rt::sync::Condvar with a waiter count and requeue; pthread_rwlock prefers writers, with targeted wakes"
area: libc
horizon: long
complexity: M
change_risk: M
epic: libc-scale
blocked_by: [LSC2]
refs: [LSC0, OD280, OD265, OF5, docs/prompts/sync-scale.md]
---

**What.**
1. **`rt::sync::Condvar`** (`rt/src/sync.rs` about lines 143-151) today wakes `u32::MAX` on `notify_all`, and both notifies always
   make a system call.
   - Add a waiter count, so a notify with no waiters makes no call.
   - `notify_all` wakes one waiter and requeues the rest onto the mutex's word with `futex_requeue`, as the pthread condvar does
     (OD265 (4)).
2. **`pthread_rwlock`** (`libc/src/psync.rs` about lines 262-276 and 369-376) lets a reader in whenever no writer holds the lock,
   so writers can starve, and a writer's unlock wakes every reader plus one writer.
   - **Prefer writers (OD280, D10):** a reader waits while a writer waits.
   - **Wake:** a writer's unlock wakes one writer if one waits, else every waiting reader (all of them may enter together); a
     last reader's unlock wakes one writer. Use the bitset waits already there.
   - `pthread_rwlockattr_setkind_np(PTHREAD_RWLOCK_PREFER_READER_NP)` keeps reader preference for programs that ask. Add the
     declaration to the headers.
   - Process-shared rwlocks (OF5) keep working: the same word layout or a versioned one, recorded in an OD entry.

**Acceptance, written first.**
- Loom tests of `rt::sync::Condvar` where `rt::sync` builds on the host. If it does not, a host model of the protocol in a pure
  module.
- `ctest rwlock` (new):
  - a stream of readers keeps the lock read-held; a writer arrives and gets the lock before readers that arrived after it (the
    order is shown by a log the threads append to under the lock, not by time);
  - with `PREFER_READER_NP` the late readers go first;
  - the transcript is the host's (glibc's `PREFER_WRITER_NONRECURSIVE_NP` is the host's writer mode: the program sets it on the
    host build to get the same order; say so in the test).
- The Open POSIX `pthread_rwlock_*` and `pthread_cond_*` directories run through `posix_tests.py` (already fetched). Add them to the
  lists if they are not there, with skips explained.
- `ctest pshared` stays green.

**Review.** Default. **PR.** One PR into `epic/libc-scale`.
