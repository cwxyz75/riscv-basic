---
id: OF4
kind: slice
title: Shared futexes in the kernel: a SHARED flag, a (VMO, offset) key, requeue, a bitset wait and wake, shared PI futexes with owner-died
area: sched
horizon: long
complexity: H
change_risk: H
epic: object-finish
blocked_by: [OF3]
refs: [OBJ0, OD265, OD151, T74, OD68, SCHED-SMP-SPEC, OD133, INVARIANTS, T258, T70]
---

**Folds in** T74 (closed into this item in the planning PR). **Read T74's plan of 2026-11-24 first** (`git show e9dbab8b:work/T74.md`):
it has the verified current state (the private key is `(pid, address)`, `kcore/src/futex.rs:17`; the reserved flag bit is **not
enforced**: `futex_wait` reads `a[0..=2]` only, so a caller that sets it silently gets a private futex), where the wait and wake
paths are, and a design for the shared key. Check its line numbers against the code: they are two weeks old, and AC3 to AC7 and the
reclaim epic moved things.

**Why.** Now that `MAP_SHARED` and `fork` exist (posix-memory), process-shared mutexes, condition variables, semaphores, barriers and
read-write locks, and SQLite's shared-memory file, need a futex that two processes can sleep and wake on through one shared page.
Real OSes have it: Linux's futex is shared unless FUTEX_PRIVATE, FreeBSD's `_umtx_op` keys by (VM object, offset), macOS has a SHARED
flag on `os_sync_wait_on_address`. Linux and glibc also have `FUTEX_REQUEUE`, bitset waits and robust and PI process-shared mutexes;
without requeue `pthread_cond_broadcast` wakes every waiter at once.

**Owner's answers (OD265).**
- **(a) A SHARED flag, enforced; key (VMO, byte offset in the VMO)** resolved at wait and wake from the region that contains the
  address. Not a physical-frame key (the frame under an offset changes with decommit, a pager's page, copy-on-write). The key's VMO
  identity is the koid (CNT1: never reused), not a registry slot; check `Region.vmo` (`kcore/src/aspace.rs`).
- **Already decided by the owner (OD151, 2026-11-24, amends OD68):** a shared futex is keyed by the VMO and the offset; **only a process with a
  *writable* mapping of the VMO may wake it** (an authority rule: waking is a write); the flag is refused on a copy-on-write child mapping. Until
  the shared keys are built the reserved bit answers NOT_SUPPORTED and the other spare bits INVALID_ARGS: check that this small change was
  made (T74's plan says it was not) and make it in this PR if not.
- **A mapping whose page can change identity refuses the flag**: a PRIVATE or SNAPSHOT child, and any page a copy-on-write write
  would replace (INVALID_ARGS or BAD_STATE: the engineer chooses by SYSCALLS' error order and records it). A shared mapping of a
  pager's VMO (a file) is allowed; the wait's "blocking: a page a pager owes" class stays.
- **`futex_requeue`** (Linux's `FUTEX_CMP_REQUEUE`): wake some, move some to another word, only if the first word still holds the
  expected value; both words private or both shared.
- **A bitset on wait and wake** (a 32-bit mask; the plain calls are the all-ones mask), as read-write locks and condition variables use.
- **Shared PI futexes** (`futex_lock_pi` and `futex_unlock_pi` with the flag): priority inheritance across processes, and the
  **owner-died** bit when the owner thread or process ends holding the word (the PI path has the bit today for private words;
  `forget_process*` finds sleepers by `key.0 == pid`, so a shared key needs the sleeper's pid recorded beside it, T74 design item 2).
- **Robust process-shared mutexes are PI futexes** (no robust list in the kernel): libc maps `PTHREAD_MUTEX_ROBUST` to the PI path
  whatever the protocol (OF5). POSIX permits it.

**Design points.**
- The shared bit takes the full path first (T74 design item 5); a quiet shared path is an optimisation only if a measurement asks for
  it (K6 and the private fast paths gain one flag test and nothing else). Any other flag bit: INVALID_ARGS.
- The wake translates nothing today (the address need not be mapped): a shared wake needs the region lookup under the caller's
  `AS` lock, no fault; no region is INVALID_ARGS.
- Reclaim and pinning: a key by (VMO, offset) is independent of residency, so dropping clean pages does not lose sleepers; a wait on
  a dropped page goes through the pager as any touch does.
- Requeue and the table's locks: take the two buckets in a fixed order (by key); the lock order INVARIANTS K5 does not move.
- Memory: no allocation on wake or requeue; a sleeper's record is the thread's own (class N).
- Quadratic exit work (T258, a separate item) is not made worse: a shared sleeper of a dying process is found by an index, not a scan.

**Acceptance.** OBJ0's table rows: `futex_model.rs` extended to shared keys, requeue and bitset against a reference (mutation: a
key that includes the pid; a requeue that loses a waiter; a bitset that ignores the mask); loom for wake against requeue against
destroy; the suite rows (two processes, one shared VMO, wait and wake across them; a forked child sharing a `MAP_SHARED` mapping; the
flag refused on a private or SNAPSHOT mapping; requeue moves waiters; a shared PI word with the owner killed gives owner-died).
SYSCALLS (the flag word and the two new calls, errors in order), INVARIANTS, `syscall-tests.tsv`, `abi-conformance`, the version
bump, OD for the engineer's choices. The libc half is OF5. **A checkpoint smoke by hand after this PR merges into the epic** (it
covers OF1 to OF4; OBJ0 says why only one).
