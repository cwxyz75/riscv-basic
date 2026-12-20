---
id: SKT3
kind: slice
title: "TCP, listening and UDP sockets cross fork, exec and posix_spawn like any descriptor"
area: libc
horizon: long
complexity: M
change_risk: M
epic: sockets
blocked_by: [SKT2]
refs: [SKT0, OD389, DSC2, DSC3]
---

## Today

`socket::fork_child` calls `forget_sockets` and closes the network connection (`libc/src/socket.rs:127`, `fd.rs:1036`), although the child's cloned handles are valid. SKT1 and SKT2 removed the reasons: no state is read once, and no accept is prepared in advance.

## The change

1. Delete `forget_sockets` and `forget`. A `fork` child uses its cloned handles. Keep the `/svc/net` connection: the kernel gives each call its own reply, so two processes may share it.
2. **Bundle record** (DSC2): type, channel, socket end, time-outs, `SO_REUSEADDR` as set, and the description event (DSC3). Everything else comes from `QUERY` at first need. Time-outs are copied, where Linux shares them: record that difference.
3. A process that gets a socket and has no `/svc/net` view can use that socket and make no new one. Say so in USER-VIEW-SPEC's amendment.
4. **UDP receive** across processes: the `reading` lock is per process, and its comment says the channel stays readable while another reader copies. NR8 made READABLE count only what can be taken: check that two processes blocked in `recvfrom` do not spin, and delete the comment.
5. epoll sets over `fork` keep OD400 (7): each side has its own set. Record that an edge is told to both.

## Acceptance

- **Suite:** `a_child_finishes_its_parents_connection` (the parent exits first), `a_child_that_exits_leaves_the_parents_connection_alone` (with `SO_LINGER` 0 set), `an_exec_ed_program_serves_an_inherited_listener`, `two_processes_receive_from_one_udp_socket_without_spinning` (system calls counted).
- **C, against the host:** `libc/tests/c/prefork.c`, a pre-forked echo server; `inetd`-style start with the connection as 0, 1 and 2.
- Default review.
