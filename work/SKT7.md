---
id: SKT7
kind: slice
title: "AF_UNIX sockets: streams, datagrams and sequenced packets, bound to a path, abstract or paired"
area: libc
horizon: long
complexity: H
change_risk: M
epic: sockets
blocked_by: [SKT4, SKT6]
refs: [SKT0, OD398, OD401, UV9, DSC2]
---

## The design

A bound socket is **one channel**: its read end in the owner's descriptor, its write end in the node (SKT6). There is no server in the data path.

| Call | What it does |
|---|---|
| `bind` | makes the channel and the node, which programs `chmod` next |
| `listen` | raises user bit "listening" for those who hold the write end, and keeps the backlog in the node |
| `connect`, stream | makes a socket pair and a side-channel pair, and writes one message with `{hello, address}` and the peer's two halves. The connector pays for both |
| `accept` | one `channel_read`. READABLE means exactly "a connection waits", and any process holding the listener can take it |
| `sendto`, datagram | writes one message `{sender's name, bytes}` to the node's channel |
| `socketpair`, datagram or seqpacket | a channel pair; one message is one record |

## The change

1. `libc/src/unix.rs`, with a pure core `unixshim` (address parsing, message headers, errno tables) tested on the host. Two entries: `UnixStream` (socket end, side channel) and `UnixMsg` (channel end).
2. **`connect`** checks the node's type (EPROTOTYPE) and the "listening" bit (ECONNREFUSED without it, or with the peer closed).
   **Full listener:** a channel's capacity is at least 74,344 bytes, hundreds of connects, so it cannot be the backlog. `connect` reads the queue's length (the CHANNEL topic) and compares it with the backlog the node gave. Full: EAGAIN if nonblocking, else wait for user bit "room" on its handle, which **each `accept` asserts** with `object_signal_peer`. Two connects at once may pass the check together, so the backlog is exact to the number of processes connecting at that moment: say so.
3. **Names.** A path goes through the namespace to `MKSOCK` or `CONNSOCK`. An abstract name (first byte NUL) maps to a node in a hidden directory of the session's `/run`, its bytes in hex (they may hold `/` and NUL), made `WITH_OWNER`.
4. **Datagrams:** a full receiver makes the sender wait for WRITABLE. A `connect`ed datagram socket keeps the peer's channel. A short read truncates and sets `MSG_TRUNC`. The largest message is the channel's 64 KiB less the header: `EMSGSIZE` past it.
5. **Seqpacket over a path:** as a stream's connect, with a channel pair in place of the socket pair.
6. `getsockname`, `getpeername`, `SO_TYPE`, `SO_ACCEPTCONN`, half-close by `socket_shutdown`; for message sockets a zero-length end marker and a user bit.
7. Bundle records for both kinds; `fork` needs nothing.

Several processes blocked on one listener all wake for a connection, as SKT2 records; here a loser costs one `channel_read`.

## Acceptance

- **C, against the host** (`libc/tests/c/unix.c`): all types; path, unnamed and (against a kept Linux transcript) abstract; `bind` then `chmod` then `listen`; a connect before `listen`; a stream connect to a datagram name; backlog of 1 and of 5, refusal, stale name, truncation, half-close, pre-forked `accept`.
- LTP's `socketpair`, `connect`, `bind` and `accept4` cases where they build.
- **Suite:** `a_unix_stream_moves_a_mebibyte_with_no_message_to_a_server`, `a_connect_to_a_full_listener_waits_for_an_accept`, `four_processes_accept_from_one_unix_listener`.
- UV9 closes with SKT6 and this. Default review; Opus on `unixshim`.
