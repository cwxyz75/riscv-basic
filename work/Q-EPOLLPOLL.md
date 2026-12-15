---
id: Q-EPOLLPOLL
kind: decision
title: "`poll` and `select` of an epoll descriptor are refused (EINVAL); Linux answers when the set has events"
area: libc
horizon: long
refs: [EPL1, OD277, OD400, docs/reference/SYSCALLS.md]
---
Raised by the review of EPL1. On Linux an epoll descriptor is itself pollable (readable while events wait), which a program uses to put
one event loop inside another's `poll`. Here an epoll set is a port, and a port cannot be bound to a port (OD277), so a `poll` that has
other descriptors to wait for cannot also wait for it. The library fails the whole call with `EINVAL`, as `epoll_ctl` does for the same
reason. libuv, mio, libevent and nginx do not nest (OD277); no program here does.

Choose:
- (a) keep the refusal;
- (b) the library waits for the inner set's descriptors in the outer one (no kernel change; a registration made while the outer wait
  sleeps must reach it);
- (c) the kernel lets a port's READABLE be bound (reopens OD277).
