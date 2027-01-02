---
id: LF7
kind: slice
title: "poll, select, epoll, sockets and AF_UNIX in libc reserve up front and refuse with the call's errno"
area: libc
horizon: long
complexity: M
change_risk: H
epic: libc-falloc
blocked_by: [LF2, LF4, DL8]
refs: [LF0, CONCURRENCY]
---

Slice G of the `libc-falloc` epic (LF0; `docs/records/libc-falloc-plan.md`). Slice letters in the text: A=LF1, B=LF2, C=LF3, D=LF4, E=LF5, F=LF6, G=LF7, H=LF8.

Files: `libc/src/poll.rs` (45), `socket.rs` (13), `unix.rs` (35).

- `poll`/`select` reserve their scratch from `nfds` up front and refuse with the call's errno.
- `epoll_wait` has no memory error, so `epoll_ctl` reserves what reporting that registration will need.
- Acceptance: the sweep's `poll`, `select`, `epoll_ctl`, `epoll_wait`, `socket`, `bind`, `connect`, `accept4`, `socketpair`, `sendmsg` with rights and `recvmsg` scenarios.
