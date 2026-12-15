---
id: Q-LIBCWAIT
kind: decision
title: "The C library's waiting: the per-process lock on the sleep path, older waits that break the lock rules, and the limit on live fork children"
area: libc
horizon: long
refs: [LSC5, OD377, T354, docs/reference/CONCURRENCY.md]
---
Raised while building LSC5 (`epic/libc-scale`, PRs #1074 and #1075). Code references are to that epic.

**1. The sleep path takes one lock per process.** A signal check no longer does (#1075). A call that is about to sleep takes
`libc/src/reactor.rs`'s `STATE`, the lock over the process's waiter list, once to register and once after each wake, so threads that sleep on
unrelated objects serialise briefly on it. It is not held while they sleep. A single-threaded process waiting on one object, with no port or
signal channel, takes none. This does not meet CONCURRENCY rule 7. Choose:
- (a) accept it;
- (b) redesign around a lock-free table of waiter slots, with a compare-and-swap leader handoff and a count of takers in flight (new shuttle
  models; not a small change);
- (c) change the kernel so that one wait covers a thread's own object and the shared port (not designed or checked).

**2. Older defects in the C library, found in passing and not fixed.** Should they be fixed, and in which epic?
- `waitpid`'s look always takes the one `CHILDREN` lock.
- `poll` caps each sleep at 1 s (CONCURRENCY rule 2).
- `stream_write` naps and retries on `NoMemory` (rules 2 and 4).
- `poll` treats pipes as always ready, so `poll` and `select` only really wait on sockets (POSIX).

EPL1 (OD387) settled the second point (no cap) and the fourth (pipes, `socketpair`s and the standard streams are waited for) for `poll`
and `select`. The first and third stand.

**3. A process cannot have more than about 63 live `fork` children.** The 64th `fork` fails with `EAGAIN` at the 64-link copy-on-write limit
(INVARIANTS COW3). Read from the code, not confirmed by a boot. Is that limit acceptable for `fork`, or should it be lifted?

Also older, noted for completeness: `posix_spawn` file actions work only between the three standard streams.
