---
id: SKT8
kind: slice
title: "SCM_RIGHTS passes any descriptor over AF_UNIX at its place in the stream, and SO_PEERCRED names the peer"
area: libc
horizon: long
complexity: H
change_risk: M
epic: sockets
blocked_by: [SKT3, SKT7]
refs: [SKT0, DSC2, DSC5, IPK3, OD392, OD408]
---

## The change

1. **What is sent** is a DSC2 bundle: one channel that holds a record and the handles of each descriptor. So any number up to Linux's `SCM_MAX_FD`, 253, rides as **one** handle (a file alone is two handles or three, and 253 would not fit a message). Past 253 is EINVAL.
2. **Message sockets:** the bundle's handle rides in the record's own message. Nothing else is needed.
3. **Streams: the bytes sent with rights travel in the side message, with them.** The side channel carries `{offset, bytes (at most 32 KiB), bundle}`, where `offset` is `peer_written` (IPK3) read under the description's send lock. More bytes than that go to the socket after it, as a normal short or continued write.
   So one `channel_write` sends both or neither: a full side channel is EAGAIN or a wait for WRITABLE with **nothing sent**, and a program that tries again does not send the rights twice. `sendmsg` with rights and no byte of data is refused, as on Linux.
4. **The receiver**, for each read:
   1. reads this end's `written` and `read` from the SOCKET topic;
   2. **peeks** the side channel (IPK3). It is left queued, so every process that holds the socket sees it;
   3. if the front's offset is at or before `read`, the message is due: take it and give its bytes, and its descriptors if the call has room for them; else close them and set `MSG_CTRUNC`;
   4. otherwise reads at most `min(written, offset) - read` bytes from the socket. Step 1 comes before step 2, so a message queued in between is never read past.
   - The read's own lock is per description (a user bit of its event cannot serve): two processes reading one stream may split bytes as on Linux, and the channel gives each side message to one of them. The process that takes bytes and loses the race for the message looks again from step 1.
   - Two *processes* writing at once: another's bytes may be queued between reading `offset` and sending, and rights may then come a little late. Never early, lost or doubled. Document it.
   - `poll` binds READABLE of both. `FIONREAD` counts both. `MSG_PEEK` peeks both. `MSG_CMSG_CLOEXEC` sets DSC1's bit.
5. **epoll descriptors** are refused (EINVAL): a set cannot be rebuilt in a process with other numbers. Record the difference.
6. **Never received:** closing the channel closes the queued handles in the kernel. For a socket sent over itself, the collector already finds channels reachable only from each other's queues (INVARIANTS IF1): write a test that it does, for a listener queued in its own channel.
7. **Credentials.** The kernel does not vouch for a sender, and a handle proves nothing: a program could send its child's. So the process server does. `connect` and `socketpair` carry a one-use ticket from it: `TICKET()` on the caller's own connection (SGN6) gives a number, and the receiver asks `WHO(ticket)` at the first `SO_PEERCRED`. `SCM_CREDENTIALS` is checked the same way.
   Until SGN6 lands, `SO_PEERCRED` and `SO_PASSCRED` are ENOPROTOOPT, which programs handle. Leave that answer here; SGN7 replaces it. uid and gid are the session's, and the manual page says they are not authority.

## Acceptance

- **Host:** `unixshim/tests/rights.rs`: random writes, reads and rights against a reference: each set arrives with its byte, exactly once, through EAGAIN and tries again, with one and two reading processes, and every handle is used or closed. **Mutation checks:** peek the side channel before reading `written`; send the rights apart from their bytes.
- **C, against the host** (`scm.c`): a file, pipe, socket and memfd passed and used; 253 at once; a short read before the rights; `MSG_PEEK` with rights pending.
- **Suite:** `a_listener_passed_to_a_worker_accepts`, `handles_never_received_are_closed`, `a_socket_queued_in_itself_is_collected`.
- Default review; Opus on the stream placement.
