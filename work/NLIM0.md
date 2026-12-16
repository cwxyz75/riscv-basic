---
id: NLIM0
kind: slice
title: "The net-limits epic (umbrella): TCP window scaling and buffer autotuning; netd's memory from RAM, accounts in bytes; Linux's listen backlog; neighbour table, frame queues and DNS cache at Linux's figures"
area: net
horizon: long
complexity: H
change_risk: H
epic: net-limits
blocked_by: []
refs: [OD411, OD406, OD405, OD103, OD104, KLIM9, QDEF2, T364, S9-SPEC, NET-SPEC, T96, T97, T98, T101, T86, Q-SMOLTCP]
---

**Purpose.** The network stack's limits are the toy figures of S8 and S9: windows of at most 65,535 bytes, 16 KiB buffers, 512 KiB
and 32 connections per client, a 4 MiB pool, 16 posted accepts, 32 orphans, 64 TIME-WAIT records, 64 neighbours, 16 DNS entries,
8 `httpd` connections. Under the limits policy (OD406: limits are memory quotas, not counts; system ceilings derive from RAM or do not
exist; remaining fixed figures are Linux's) and the owner's decisions of OD411, this epic makes them Linux's:

- window scaling (RFC 7323 section 2 only: no timestamps, PAWS or SACK) and buffer autotuning to 6 MiB receive and 4 MiB send;
- a stream pool that is 3/32 of RAM (Linux's `tcp_mem[2]`), bounded by the room netd's job has;
- accounts charged in bytes, with no limit of their own: every client shares the pool (NET7 as amended);
- orphan and TIME-WAIT ceilings from RAM (Linux's `ehash / 2`);
- an accept queue in netd with `SOMAXCONN` 4096 (reverses OD104's "posted accepts are the backlog");
- 1024 neighbours (`gc_thresh3`), device queues of 1000 (`txqueuelen`, `netdev_max_backlog`), a frame byte budget;
- a 4096-entry DNS cache with real TTLs (systemd-resolved's figures), and an `httpd` bounded only by its job.

smoltcp is a test-only dependency of `netcore` (OD411), the independent peer for scaled windows that slirp cannot give.

**What is not this epic's.** The kernel socket buffer (`abi::limits::SOCKET_BUFFER`, 64 KiB) is not changed here (OD411 (10)):
sockets' capacity is OD388's, and T364's subject. The service runtime's per-account `conns`, `held_bytes`, `inflight` and `MAX_ACCOUNTS`, widening `svc::Limits.stream_bytes`
to `u64` with "none of its own" (QDEF2), and the launcher's IPC quota, are the quota-defaults epic's. Kept as hardware, wire or work bounds (OD406): `netring::SLOTS`/`SLOT_SIZE`, `netdrv`
`QSIZE`, `SEGMENTS_PER_CONN`, netd's `N_RX`, `M_TX`, `P_STREAMS` and `PIECE`, `TCP_MSS`, `UDP_MAX`, `FRAME_MAX`, the `nettcp` timers,
the DNS and `http1` parse bounds. The netd-to-client data path does not cap big windows: the window is R's free space inside netd,
and the per-pass `PIECE` bound re-queues the stream, so it bounds fairness, not throughput.

**Order.** After kernel-limits' KLIM9 (the MACHINE topic and the JOB topic's limit in force) and quota-defaults' QDEF2 (`stream_bytes`
as `u64`, "none of its own"), which NLIM2 needs. **NLIM1 needs nothing
from the kernel and may start at once.** NLIM3 and NLIM4 follow NLIM2, in either order.

## The children, in order

| # | Item | What | Size (lines of diff) | Review | Blocked by |
|---|---|---|---|---|---|
| 1 | NLIM1 | Window scaling, growable buffers, autotuning decisions, scalable out-of-order ranges (`netwire`, `nettcp`, `netcore`); the smoltcp peer | 950-1350 | **Fable** | none |
| 2 | NLIM2 | netd's budget from RAM and its job; accounts in bytes; Linux buffer figures and growth grants; orphans and TIME-WAIT from RAM; libc `SO_*BUF`; held sockets indexed | 1100-1500 | **Fable** | NLIM1, KLIM9, QDEF2 |
| 3 | NLIM3 | `SOMAXCONN` 4096 with an accept queue in netd; one posted accept per `accept`; `httpd` unbounded and port-driven | 900-1300 | **Fable** | NLIM2 |
| 4 | NLIM4 | Neighbour table 1024 in maps, frame queues 1000 and a frame budget, `GetArp` 1024, DNS cache 4096 with TTLs; the TCP work loop's room check | 700-900 | default | NLIM2 |

None touches kernel locking: no lock census.

## How each is checked

| Item | Host | Suite or C test | QEMU only |
|---|---|---|---|
| NLIM1 | `netwire` option tests, `nettcp/tests/wscale.rs` and `autotune.rs`, the range model, `a_big_window_fills_a_long_fat_link`, `netcore/tests/smoltcp_peer.rs` | none (slirp negotiates no scaling: S9-SPEC 3.2) | none |
| NLIM2 | `proto/tests/net_accounts.rs` history model, `netcore` orphan and TIME-WAIT tests | `net_stream_buffers_grow_and_come_back`, the rewritten quota tests, `ctest sockets` | none |
| NLIM3 | `netcore` backlog and admission tests, `http1` deadline index | `ctest sockets` backlog, `net_httpd_for_the_host` (32 at once, idle CPU) | none |
| NLIM4 | `netcore` scripted and simulation, `proto` `GetArp`, `dns` cache | none | none |

Engineers' CI only builds (OD405): each ticket's acceptance host test is run once by its engineer, targeted; host tests and model
checkers run at the epic gate.

## Done

Every child merged with its review, and the epic gate green (the loopback stream test shows scaling and growth at one, two and four
harts). The manager closes the children and this item, and strikes the parts of T96, T97, T98, T101 and T86 that their notes assign to
these tickets (closing an item whose parts are then all closed).
