---
id: SKT1
kind: slice
title: "A TCP connection state is user bits on its socket and a record in netd that any holder can query; connect is a call, linger is netd decision, and every blocking socket call waits in one place and hears signals"
area: net
horizon: long
complexity: H
change_risk: M
epic: sockets
blocked_by: [IPK0]
refs: [SKT0, OD207, OD376, OD420, OD442, T100, S9-SPEC]
---

## Today

- `netd` sends CONNECTED, CONNECT_FAILED, PEER_FIN and RESET on the stream's channel (`proto/src/net.rs:590-614`). `rt::net::Stream` reads them into `Notes` (`rt/src/net.rs:705-840`) and tells other threads by an event; `wait_known` (:845) makes a port for every wait.
- FIN goes first and the socket's shutdown second, so that a reader can tell a clean end from a reset (`netd.rs:2373-2380`).
- Only libc knows the addresses, the pending error, the buffer sizes, linger and `TCP_NODELAY` (`socket.rs:162-217`). `SockObj::drop` aborts a connection with `SO_LINGER` 0 (:310).
- A blocked `recv`, `accept` or `connect` waits in `rt::net`, so no signal handler runs, and an interrupt becomes TimedOut, then EAGAIN (`rt/net.rs:298`, :878, :955, :994).

## The change

1. **Bits** on the client's socket end, set by `netd` with `object_signal_peer`: USER_0 connected, USER_1 connect failed, USER_2 clean end (FIN), USER_3 reset. Levels, never cleared. `netd` sets the bit, **then** shuts or closes the socket, so IPK1's order rule gives what the FIN-first rule gave.
   `netd`'s copy of the socket needs SIGNAL_PEER: check it in `admit_socket` (:1149). `netd` dying leaves PEER_CLOSED with neither USER_2 nor USER_3: that is a reset.
2. **`CONNECT` is a call** that carries the socket end and answers at once: started, or refused with a status. The outcome is a bit.
3. **`QUERY`** on any endpoint channel: state, local and remote address, buffer sizes, options, and the pending error, which is **taken once, in `netd`**, so `SO_ERROR` is shared by all holders. `netd` already keeps the record in `Phase::Over` until the channel closes.
   libc may cache the two addresses of a connected socket: they cannot change.
4. **`SET_OPTION`**: `TCP_NODELAY`, buffer sizes, `LINGER_ABORT`. `stream_closed` (:1598) aborts instead of draining when that is set, at the last holder's close. libc's abort on drop goes. A positive linger time: `close` first sends `WATCH_DRAIN`; `netd` raises USER_4 when every byte the socket holds has been acknowledged, **with nothing shut down**, and libc waits for it up to the program's own time, then closes. Another holder of the socket goes on undisturbed; Linux would not wait at all in that case, so record the difference (kept by OD442 (6): a positive linger makes this close wait even if another process holds the socket).
5. **One place to block.** `rt::net` offers calls that try once and the object and signals to wait for. libc waits through `sig::wait_any` (`sig.rs:527`) with the program's `SO_RCVTIMEO` or `SO_SNDTIMEO` as the only deadline: EINTR on a handler, EAGAIN only on that deadline.
   Rust programs use a thin waiting wrapper in `rt::net`, over `object_wait`.
6. **poll and epoll:** `sockshim::signals_to_watch` maps the bits; `connect_watch` and the event go.
7. Delete `Notes`, `wait_known`, `CONNECT_KNOWN`, `END_KNOWN`, the four notice codes and the PEER_FIN wait in `end_of_stream`. Notice codes 16 to 21 and op `0x84` are **retired, never reused** (OD442 (4)): leave them as reserved constants in `proto::net` with a comment, and a golden test that no op or code takes their numbers.

## Acceptance

- **Host:** `netcore` and `sockshim/tests/shim.rs`: a table from (bits, socket signals) to `poll` events and errno, checked against Linux's rules written out in the test.
- **Suite:** `two_threads_and_two_handles_see_one_reset`, `a_clean_end_is_never_taken_for_a_reset` (1,000 connections over the lossy relay), `so_error_is_taken_once`, `a_lingering_close_waits_for_the_peer_and_leaves_another_holder_alone`, `a_stack_that_dies_resets_every_connection`, `a_signal_ends_a_blocked_recv_accept_and_connect_with_eintr`.
- **C, against the host:** `sockets.c` with nonblocking connect by `poll`, `SO_LINGER` both ways, `SO_RCVTIMEO`.
- **Mutation check:** shut the socket before setting the bit. **Count:** a blocking read that has to sleep makes no port.
- The PR states lines deleted. Default review; Opus on `netd`'s part.
