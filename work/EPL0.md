---
id: EPL0
kind: slice
title: "The epoll epic (umbrella): epoll over one port, poll and select over a cached port, eventfd, timerfd, signalfd, and EPOLLET"
area: libc
horizon: long
complexity: M
change_risk: M
epic: epoll
blocked_by: [LSC0]
refs: [OD275, OD277, OD280, T100, S9-SPEC, docs/prompts/sync-scale.md]
---

**Purpose.** The second userspace epic (OD280; read `docs/prompts/sync-scale.md`). An event loop over 10,000 sockets costs about 30,000
system calls per iteration today, because `poll` builds a port and binds every descriptor on every call, and caps the wait at one
second (`libc/src/socket.rs` about lines 875-950). There is no epoll, eventfd, timerfd or signalfd, which libuv, mio, libevent and
nginx expect. A port already has epoll's shape (level and one-shot bindings, user packets, batches), so these are libc over it.

It starts when `libc-scale` has landed, because it builds on LSC2's open-file objects. EPL3 also needs the kernel's EDGE bindings
(WOB3), so it waits for `wake-observers`.

## The children, in order

| # | Item | What | Size (lines of diff) | Review | Blocked by |
|---|---|---|---|---|---|
| 1 | EPL1 | epoll (level, ONESHOT, RDHUP, EXCLUSIVE); `poll` and `select` over a cached port per thread with no cap on the wait | 900-1400 | default | none (the epic starts after LSC0) |
| 2 | EPL2 | eventfd, timerfd, signalfd | 700-1100 | default | EPL1 |
| 3 | EPL3 | EPOLLET over the kernel's EDGE bindings | 200-400 | default | EPL2, WOB0 |

## How each is checked

Each is a C program built for the host (Linux, in CI) and for the OS, printing the same transcript: the mechanism of `ctest mmap`
(`TEST-TOOLS.md`). The programs order events by pipes and handshakes, not by time. Each `ctest` step stays under a few seconds in the
shell test's budget.

## Done

Every child merged, and the epic gate green on the pull request into `main`. There is no checkpoint smoke. The manager closes the
children and this item, and strikes T100's part (2) ("`poll` creates a port per call") with a dated note in `work/T100.md` (or
closes T100 if every part is then done).
