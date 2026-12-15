---
id: NLIM3
kind: slice
title: "net-limits 3: Linux's listen backlog (SOMAXCONN 4096) as an accept queue in netd; one posted accept per accept; httpd serves every connection and waits on a port"
area: net
horizon: long
complexity: H
change_risk: H
epic: net-limits
blocked_by: [NLIM2]
refs: [NLIM0, OD411, OD406, OD104, S9-SPEC, T97, T101]
---

**Today.**
- `netcore/src/tcp.rs:21` `MAX_POSTED_ACCEPTS` 16 (`tcp_post_accept`, `:446-462`); `Listener.posted: VecDeque<(cookie, cfg, admitted)>`
  (`:157-164`). A SYN with no admitted posted accept is dropped (`:788-806`). The admission gate `tcp_set_accept_ok` (`:589-597`) is driven
  by netd's `refresh_accept_gates` (`init/src/bin/netd.rs:1321-1351`), which walks every posted accept of every listener on each dirty pass
  (`gates_dirty`: `:219`, `:1117`, `:1244`, `:1400`, `:1489`, `:1507`, `:1976`). `proto::net::limits::POSTED_ACCEPTS_MAX` 16
  (`proto/src/net.rs:122`; `netd.rs:1208`).
- The backlog *is* the posted accepts, and the client creates a channel pair and a socket pair for each **at `listen`**:
  `libc/src/socket.rs:505` posts `min(backlog, 16)`, `rt/src/net.rs:605` likewise; `libc/include/sys/socket.h:40` `SOMAXCONN 16`. At
  Linux's 4096 that would be 16,384 kernel objects charged to the program at `listen` (T97 (1)).
- `init/src/bin/httpd.rs:21` `MAX_CONNS` 8 (backlog `:140`, accept loop `:153`); it naps 2 ms when idle (`:283`, T101 (2)) and scans every
  connection on each wake.
- Pinned by `netcore/tests/tcp.rs:275-340` (`a_listener_holds_at_most_sixteen_posted_accepts_and_closing_it_drops_the_half_open`,
  `without_a_posted_accept_a_syn_is_dropped_silently...`), `proto/tests/wire.rs:787`, `init/src/net_tests.rs:2129-2230` (backlog 16),
  `net_httpd_for_the_host` (four downloads at once).

**Design (OD411: an accept queue in netd, as Linux; reverses OD104's "a posted accept is the backlog").**
1. **Wire.** `Open{TcpListener}` carries `backlog: u32` after its existing fields (`proto::net` encode, decode and the goldens in
   `proto/tests/wire.rs`). netd clamps it to `[1, SOMAXCONN]`; `proto::net::limits::SOMAXCONN = 4096` (`net.core.somaxconn`).
   `POSTED_ACCEPTS_MAX` and `MAX_POSTED_ACCEPTS` are deleted.
2. **`netcore` listener.** `Listener { addr, port, backlog, cfg (the listener's default buffers, from netd), posted: VecDeque<(u32 cookie,
   TcpConfig)>, queue: VecDeque<ConnId> (ESTABLISHED, not yet accepted), half_open: usize, last_starved }`. The `admitted` flag,
   `tcp_set_accept_ok` and the gate are deleted.
3. **Admission.** A trait `Admission { fn admit(&mut self, l: ListenerId, bytes: usize) -> bool; }` is passed to `ingress` and `egress`
   (loopback delivery happens there); a refusal changes nothing. Refunds stay with the existing `Released` event, which now carries the
   bytes the connection was admitted for.
   - **SYN:** if `half_open + queue.len() < backlog` and `admit(l, CONN_BYTES)` (a half-open record, as Linux's request sock), the
     connection is created in SYN-RECEIVED **with no buffer storage** (`Conn::accept_unbuffered`: the SYN-ACK advertises `min(rcv_buf,
     65535)` unscaled, and the WS shift for `rcv_buf_max`); otherwise the SYN is dropped, `tcp_listen_overflow` counted, `AcceptStarved`
     at most once a second (as today). `CONN_BYTES` is what NLIM2 defined; netcore takes it as `Core::set_conn_bytes`.
   - **The handshake's last ACK:** the connection needs its buffers (`tcp_charged_bytes` of the listener's `cfg`, or of the posted accept's
     config if one is waiting): `admit(l, bytes)`. Granted: `Conn::provide_buffers`, ESTABLISHED, and any data on that ACK is taken.
     Refused: the ACK is ignored and the connection stays SYN-RECEIVED until the peer retransmits or the 7 s SYN-ACK give-up drops it
     (Linux with `tcp_abort_on_overflow = 0`), counted `tcp_listen_overflow`.
4. **Accepting.** An ESTABLISHED connection takes the oldest posted accept at once (`Accepted`, as today: the accept's buffer sizes apply
   by growing to them if larger, never shrinking); with none it waits in `queue`, receiving into R (the window is honest) and keeping a FIN
   for after the accept. A posted accept that arrives while `queue` is not empty takes the oldest at once. `tcp_cancel_accept` is
   unchanged. Closing the listener resets every queued and half-open connection it holds (Linux does the same).
5. **netd.** Implements `Admission` over the listener's account and the pool (NLIM2's `charge_stream`, pressure ignored for the SYN
   record, honoured for buffers like a growth). `refresh_accept_gates`, `gates_dirty` and `self.accepts`' walk are deleted: a pass no
   longer costs the posted accepts. Posted accepts have no count; each charges `CONN_BYTES` to the account; the client pays its channel and
   socket pair (NET14). The listener's default buffers come from the `Open`'s existing `snd_buf`/`rcv_buf` fields (0: defaults, autotuned).
6. **libc and `rt::net`.** `listen(fd, n)` opens with `backlog = clamp(n, 1, SOMAXCONN)` (`n <= 0` gives 1; Linux clamps to somaxconn) and
   posts **one** accept; each `accept` (and each `Accepted` that `poll`/`epoll` readiness consumes) posts the next.
   `rt::net::Net::listen_stream(port, backlog, ...)` sends the backlog and posts one. `SOMAXCONN` in `libc/include/sys/socket.h` is 4096.
7. **`httpd`.** Listens with `SOMAXCONN`; `MAX_CONNS` is deleted; connections live in a `BTreeMap<u64, Conn>` keyed by a counter. One port
   with bindings: the listener's channel READABLE, each connection's socket READABLE, PEER_CLOSED, and WRITABLE only while it has output.
   It waits with the earliest connection deadline (head 15 s, exchange 30 s, drain 1 s) or with none, and serves only the keys that
   fired plus the deadlines due: no 2 ms nap, no scan of every connection. A refused post or accept (`QUOTA`, `NO_MEMORY`: its job is full)
   stops accepting until a connection ends.

**Acceptance check (written first; each fails today).**
- `netcore/tests/tcp.rs`:
  - `a_listener_queues_its_backlog_of_connections_before_any_accept`: backlog 3, nothing posted, 5 SYNs from different ports: 3
    handshakes complete, 2 SYNs dropped (`tcp_listen_overflow` 2, one `AcceptStarved`); data from a queued peer is acknowledged and held;
    3 posts give 3 `Accepted` in SYN order with the data readable.
  - `admission_is_asked_at_the_syn_and_at_establishment`: a refusal at establishment leaves SYN-RECEIVED; at 7 s the connection is dropped
    with one `Released` carrying the record's bytes.
  - `closing_a_listener_resets_its_queue_and_half_open`.
  - These replace `a_listener_holds_at_most_sixteen_posted_accepts_and_closing_it_drops_the_half_open`; `without_a_posted_accept_a_syn_is_dropped_silently...`
    becomes the backlog-0-equivalent (backlog 1, one queued, the next dropped).
- `ctest sockets` (`libc/tests/c/sockets.c`): `SOMAXCONN == 4096`; `listen(l, SOMAXCONN)`, then 64 nonblocking connects all become writable
  (connected) **before** the server calls `accept`; then 64 accepts each read their client's byte.
- Suite `net_httpd_for_the_host`: the host client (`host_httpd_client` in `scripts/os_boot_test.py`, changed by this ticket's engineer as
  part of the acceptance check) runs 32 downloads at once (today 4), all SHA-equal within the exchange time; and `httpd`'s process CPU
  time (`object_get_info` PROCESS `cpu_ns`) grows by less than 3 ms over 3 s idle (the 2 ms nap costs about 1,500 wakes).

**Tests and docs in the same PR.** The tests above; `proto/tests/wire.rs` (the `Open` golden, `SOMAXCONN`); `init/src/net_tests.rs:2129-2230`
(the starvation assertion becomes the backlog's) and `:3403-3628` (posting by hand: semantics unchanged); `libc/tests/c/epoll.c:568,630`
(listener readiness still comes from `Accepted`). INVARIANTS.md: NET13 ("a segment from the network never makes netd use memory a local
client did not reserve": the listener's backlog is that reservation, asked per SYN and per establishment); NET5 (the backlog bound).

**Review and gates.** **Fable** (the accept flow and accounting); its own feature PR. No kernel locking: no census. About 1,000 lines.
