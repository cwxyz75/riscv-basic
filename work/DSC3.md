---
id: DSC3
kind: slice
title: "O_NONBLOCK and the half-close state belong to the open description and are shared by every process that holds it, through one kernel event per crossed description"
area: libc
horizon: long
complexity: M
change_risk: M
epic: descriptors
blocked_by: [DSC2]
refs: [DSC0, OD401, OD403, CONCURRENCY]
---

## Today

`O_NONBLOCK` and `SHUT_RD` are fields of each process's copy (`Stream`, `SockObj`; OD401 records the difference). Linux shares them: a program that sets `O_NONBLOCK` on an inherited pipe changes it for its parent too, and shells rely on that being so.

## The change

1. `struct Shared(AtomicU64)` in each description: **one word that holds either the local flags (low bit 1) or the handle of its description event**. Setting a flag and sharing are both a compare-and-swap on it, so neither can miss the other. `share()` makes an event with the flags it read, then swaps the handle in; if the word changed it sets the event to the new flags and tries once more with them, and if another thread shared first it closes its own.
   Then it rings the description's local `Watchers`: a thread asleep since before the share has no binding on the event, and must wake, bind it and sleep again, or it would never hear a `SHUT_RD` from the other process.
   `fork` (before the handles are cloned) and the bundle call `share()` for each description they pass.
2. Bits: USER_0 `O_NONBLOCK`, USER_1 `SHUT_RD`. `fcntl(F_SETFL)` and `shutdown` write them with `event_signal`; `F_GETFL` reads them with `object_signals`.
3. **The fast path stays free.** A read or write looks at the flag only after the kernel answered SHOULD_WAIT, when it must choose between EAGAIN and sleeping. An unshared description reads its local field.
4. **A sleeper hears a change.** A blocking call on a shared description binds USER_1 (`SHUT_RD` ends a read), and `poll`'s registration binds it too, in place of the process-local `Watchers` mark for that cause.
   `O_NONBLOCK` set by another process does not end a sleep already under way, as on Linux.
5. The event's koid is the description's identity across processes: use it for `flock`'s owner check in tests and for `kcmp`-like comparison in `epoll`.
6. `fork_prepare`'s walk is over the descriptors of the process that forks, once per fork, as it is now.

## Acceptance

- **Host, loom** (`waitcore/tests/`): two threads sharing at once; a set racing a share loses no bit; a reader asleep before the share hears the other side's `SHUT_RD`. Negative control: set locally after the publish.
- **C, against the host** (`libc/tests/c/shareflags.c`): a child sets `O_NONBLOCK` and the parent sees it, over `fork` and over `exec`; `shutdown(SHUT_RD)` in one process ends the other's read.
- **Count:** a pipe read that finds bytes makes one system call, shared or not.
- OD401's recorded difference is closed. Default review.
