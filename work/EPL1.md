---
id: EPL1
kind: slice
title: "epoll 1: epoll_create1, epoll_ctl, epoll_wait, epoll_pwait over one port; poll and select over a cached port per thread with no cap on the wait"
area: libc
horizon: long
complexity: M
change_risk: M
epic: epoll
blocked_by: [LSC0]
refs: [EPL0, OD280, OD277, T100, S9-SPEC, docs/prompts/sync-scale.md]
---

**What.** Linux's epoll in libc (`sys/epoll.h`; the constants and struct layout are Linux's for riscv64).

**An epoll fd** is an open-file object (LSC2) that owns one port. `epoll_ctl`:
- **ADD** binds the target descriptor's object(s) with the mask mapped from the events. A socket may need its stream and its
  control channel; the mapping is a table in the code and in the PR description. The key is the fd and its generation.
- **MOD** rebinds. **DEL** unbinds.
- Closing the target's last descriptor ends its bindings, as Linux removes a closed file's registration. A binding ends with its
  handle (L21c); `dup`ed descriptors share a handle, so the open-file object decides.
- `EPOLLONESHOT` is ONESHOT, re-armed by MOD.
- `EPOLLRDHUP` maps to the peer-closed and write-closed signals.
- `EPOLLEXCLUSIVE`: a port already wakes one waiter per item.
- `EPOLLET` answers EINVAL until EPL3.
- An epoll fd added to an epoll set answers EINVAL (OD277: a port cannot bind a port).

**`epoll_wait`** is one `port_wait_many` for up to `maxevents` (in chunks of the kernel's capacity). It maps keys back to the
`epoll_data` the caller gave. A descriptor closed while ready is skipped.

**`poll` and `select`** keep a port per thread, cached in the thread block.
- Each call diffs the requested set against the bindings already in the port, and binds or unbinds only the difference.
- The wait is the caller's timeout, with no one-second cap: today's `deadline.min(now()+1000)` goes.
- Signals interrupt through the signal port (LSC5).
- `select`'s limit is `FD_SETSIZE` (1024).

**Acceptance, written first.**
- `ctest epoll` (new, `libc/tests/c/epoll.c`) with pipes, socketpairs, TCP over loopback and a timer:
  - level reports while readable;
  - ONESHOT reports once until MOD;
  - DEL stops reports;
  - closing a registered descriptor removes it;
  - RDHUP on peer close;
  - two threads in `epoll_wait` on one set with one event: one wakes;
  - EINVAL for an epoll fd added to a set, and for EPOLLET.

  The transcript is the host's.
- `ctest pollmany` (new): `poll` over 1000 pipes, of which 3 become ready in a known order, 100 times. The program counts its own
  `poll` calls. Then a system-call count per `poll` with nothing changed: a constant, read from the libc's counter in a test build,
  where today it is O(N).
- The existing `ctest sockets` and the shell test stay green.

**Review.** Default. **PR.** One PR into `epic/epoll`.
