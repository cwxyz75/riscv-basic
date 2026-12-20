---
id: SKT5
kind: slice
title: "A connected UDP socket is filtered in the stack, and a received datagram is copied once"
area: net
horizon: long
complexity: M
change_risk: L
epic: sockets
blocked_by: [SKT1]
refs: [SKT0, OD442, T100, S9-SPEC]
---

## Today

`connect` on a UDP socket stores the peer in libc only (`socket.rs:432-438`). Other senders' datagrams are queued, charged and then thrown away on receive (:626-633), so anyone can fill a connected socket. A receive allocates twice and copies three times (`rt/net.rs:283`, :366). No ICMP error reaches a program.

## The change

1. **`CONNECT_UDP`**, a call: `netcore` keeps the peer in the endpoint and drops others' datagrams before they are queued, counting them. Connecting to `AF_UNSPEC` clears it. Datagrams already queued stay, as on Linux, and libc's own check goes.
2. The endpoint table's lookup becomes: exact (local, remote), then wildcard, both by map.
3. **Errors:** a "port unreachable" for a connected endpoint sets a user bit on its channel and the pending error, taken by `QUERY` (SKT1). `netd` lowers the bit when `QUERY` takes the error, as Linux clears `POLLERR` once `SO_ERROR` is read (OD442 (3)). `netcore` sends that ICMP message for its own closed ports, loopback included, rate-limited as Linux does (one a second per peer after a burst of six).
4. **Receive:** read the channel straight into the caller's buffer with a vector: the 16-byte header apart, the payload in place. `MSG_PEEK` uses the channel peek (IPK3). `MSG_TRUNC` returns the real length.

## Acceptance

- **Host:** `netcore/tests`: 10,000 datagrams from strangers leave a connected endpoint's queue and charge at zero, and a lookup's cost does not grow with the number of endpoints.
- **Suite:** `a_stranger_cannot_fill_a_connected_udp_socket`, `a_send_to_a_closed_port_is_connection_refused_at_the_next_call`.
- **C, against the host:** `udp.c`: connect, reconnect, disconnect, peek, truncation. **Count:** no allocation on receive.
- T100's item (6) is struck. Default review.
