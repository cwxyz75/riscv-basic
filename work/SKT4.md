---
id: SKT4
kind: slice
title: "Socket buffers have the size the program asks for; sendmsg, recvmsg, readv, writev, MSG_PEEK, FIONREAD, F_SETPIPE_SZ and atomic pipe writes work on every stream"
area: libc
horizon: long
complexity: M
change_risk: M
epic: sockets
blocked_by: [SKT1]
refs: [SKT0, OD411, OD429, OD442, Q-PIPEWRITE, T100, IPK2, IPK3, OD454]
---

## Today

- `readv` and `writev` loop over plain calls (`libc/src/search.rs:344-380`), so a vector is not one write. `sendmsg` and `recvmsg` do not exist. `MSG_PEEK` is refused (`socket.rs:840`).
- `SO_RCVBUF` and `SO_SNDBUF` reach `netd`'s TCP buffers (OD411) and never the kernel socket's 64 KiB.

## The change

1. `readv`, `writev`, `sendmsg`, `recvmsg` (no ancillary data until SKT8), `recvmmsg` and `sendmmsg` as loops over them. Streams use `socket_readv` and `socket_writev`; files use the stream's (STR1); datagrams gather into one message. `IOV_MAX` is 1,024.
2. **`MSG_PEEK`**, `MSG_WAITALL`, `MSG_TRUNC`, `FIONREAD` (the SOCKET topic, or a channel peek for a datagram's size) and `SIOCOUTQ`.
3. **Pipes:** a write of at most `PIPE_BUF` passes `ATOMIC`. `F_SETPIPE_SZ` and `F_GETPIPE_SZ` use `socket_set_capacity`: libc rounds up to a power of two and keeps Linux's limit of 1 MiB. The kernel has no such figure.
4. **Network sockets:** `SO_RCVBUF` and `SO_SNDBUF` set `netd`'s buffer as today, clamped and doubled as Linux reports, and libc sets its own end's capacity (`socket_set_capacity`) to the same figure, so a large window is not throttled by 64 KiB. **The stack never grows a client's end (OD442 (2)).** `netd` may grow its own receive buffer by autotuning, and the window it advertises counts its own buffer's free room plus the client end's free room, read from the SOCKET topic on its end. Record it in S9-SPEC's differences from Linux (done in the amendment): a program that wants a larger window than the default sets `SO_RCVBUF`.
5. **`SHUT_RD` on a `socketpair`:** the peer's `send` fails with EPIPE: set a user bit on the peer (IPK1), which libc's write path reads after SHOULD_WAIT and `poll` maps. This ends OD401 (2)'s recorded gap.
6. A refused **socket** write is never QUOTA now; delete what handled it in `rt::io`, `rt::net` and libc's socket and pipe paths. **A file write's QUOTA stays** (STR25, STR10): with `a2` 1 it is what makes the file library ask for room.

## Acceptance

- **C, against the host** (`libc/tests/c/msgs.c`, `pipes.c`): vectors with empty and 1,024 segments; peek then read; two writers of 4,096-byte records into one pipe never interleave; `F_SETPIPE_SZ`.
- LTP's `sendmsg`, `recvmsg`, `readv`, `writev` and `pipe` cases where they build; list the others with the reason.
- **Suite:** `a_large_receive_buffer_fills_past_64_kib`, `a_nonblocking_pipe_write_is_all_or_eagain`.
- Throughput over loopback before and after, at 64 KiB and 1 MiB buffers, in the PR. T100's items (3) and (4) are struck. Default review.
