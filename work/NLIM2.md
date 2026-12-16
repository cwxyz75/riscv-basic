---
id: NLIM2
kind: slice
title: "net-limits 2: netd's memory budget from RAM and its job; accounts in bytes, not counts; Linux's buffer figures and autotuning grants; orphans and TIME-WAIT from RAM"
area: net
horizon: long
complexity: H
change_risk: H
epic: net-limits
blocked_by: [NLIM1, QDEF2]
refs: [NLIM0, OD411, OD406, OD104, KLIM9, QDEF2, S9-SPEC, NET-SPEC, R-SPEC, T96, T98]
---

**Today.**
- `proto/src/net.rs:103-123` `limits`: `CONNS_PER_ACCOUNT` 32, `POOL_CONNS` 256, `STREAM_BYTES_PER_ACCOUNT` 512 KiB, `POOL_STREAM_BYTES`
  4 MiB, `STREAM_BUF_DEFAULT` 16 KiB, `STREAM_BUF_MIN` 4 KiB, `STREAM_BUF_MAX` 64 KiB, `STREAM_RCV_BUF_MAX` 65,535. Used in
  `init/src/bin/netd.rs:884-896` (`clamp_bufs`), `:1945-1953` (each service connection's account), `:2072-2078` (the pool).
- `svc::Limits.stream_bytes` is a `u32` (`svc/src/accounts.rs:17`): a RAM-derived pool on a large machine overflows it. QDEF2 widens it
  to `u64`; this ticket relies on that.
- netd reserves `snd + rcv` in full when a connection is made (`netd.rs:1118`, `:1498`); nothing grows.
- `netcore/src/tcp.rs:31` `MAX_CONNS` 512 (`:493`, `:807`); `:25` `ORPHAN_MAX` 32 (`:656-666`); `:23` `TIME_WAIT_RECORDS` 64 in a
  `VecDeque` searched linearly (`:186`, `:364`, `:419`, `:734-752`, `:1050-1054`, `:1102`). S9-SPEC 6.3's 512 KiB orphan byte bound is
  not enforced (T96 (1)); the orphan cap is a fixed 32 for everybody (T98 (5)); service connections together can reserve the whole
  4 MiB pool (T98 (6)).
- netd's `held_socks: Vec<(koid, peer)>` (`init/src/bin/netd.rs:204`) is searched with `iter().any` on every socket admitted (`:981-988`:
  each `Connect`, stream `Open` and posted accept) and `retain`ed on every one let go (`:996`); `POOL_CONNS` bounds it at 256 today.
- `netcore/src/tcp.rs:656-666`: the oldest orphan to reset is found by walking `orphans` past those already reset, which stay in the set
  until their entry goes; `:419-421` the TIME-WAIT check of `tcp_port_in_use` matches `(lport, remote, rport)` without the local address.
- netd runs in `netsup`'s job (`init/src/bin/netsup.rs:926-976`) and holds no job handle: it cannot read any limit.
- `libc/src/socket.rs:951-952,996-997`: `SO_RCVBUF`/`SO_SNDBUF` store and report the raw value; netd clamps it to 4 to 64 KiB.
- Pinned by `proto/tests/net_accounts.rs:23-151` (512 KiB, 4 MiB, 32, 256), `proto/tests/wire.rs:783-787`; `init/src/net_tests.rs:1475-1500`
  (Q6: exactly 31 endpoints, then Quota), `:2143-2230` (16 default streams fill 512 KiB; four 128 KiB accepts in 512 KiB), `:3639-3647`
  (`PER_ACCOUNT` 14, "an account holds 32 channels"), `:2204`, `:3785` (posts of `65536, 65535`).

**Design.**
1. **netd's own job.** `netsup` creates `netd_job = job_create(job, NO_LIMITS)` (as for the driver, `netsup.rs:494`), spawns netd in it
   with `rt::spawn::spawn_in`, and passes a duplicate of `netd_job` with INSPECT only under a new role `Role::OwnJob = 59` in
   `proto/src/startup.rs` (the largest today is `MemdAttach = 58`; numbers from 0x1000 are IOL4's interrupt roles), documented there
   ("the job the program runs in, INSPECT only: for reading its limits"). The job has no limit of its own (OD406): its parent's limits are what bound it.
2. **The budget, read once at start (KLIM9).** `ram` = `rt::sys::machine()`'s `MachineInfo::ram_pages` x 4096. `room` =
   `rt::sys::job_usage(own_job, Reading::PagesInForce)`'s `pages_room` (of `(pages_in_force, pages_room)`: the smallest room along the
   chain and the machine's commit), with `own_job` the `Role::OwnJob` handle, x 4096 x 3/4 (a quarter left for netd's own heap, tables and
   fragmentation). **Pool `P = min(ram * 3/32, room)`** (Linux's `tcp_mem[2]` is 3/32 of RAM). Pressure (Linux's `tcp_mem[0..1]`): on above
   `2P/3`, off below `P/2`. `ehash = roundup_pow2(ram / 131072)` (Linux's one established-hash slot per 128 KiB); **`max_orphans = max_tw =
   ehash / 2`** (Linux's `tcp_init`). On the 256 MiB test machine with an unlimited job: P = 24 MiB, 1024 and 1024. A failed reading ends
   netd with a new exit code `EXIT_NO_BUDGET` (no stand-in figure); netsup reports it as it reports the others.
3. **Accounts are bytes.** `svc::Limits.stream_bytes` is a `u64` with `u64::MAX` meaning none of its own, and a child may be looser
   than its parent in any field that is none of its own: both are QDEF2's (this ticket only uses them). The pool (ROOT) gets `stream_bytes = P`, `conns = u32::MAX`. Each service connection's account (`netd.rs:1945-1953`) gets `conns =
   u32::MAX`, `stream_bytes = u64::MAX`: **no limit of its own; what the pool allows** (OD411; NET7 as amended). Every connection netd
   holds (endpoint, stream, listener, posted accept) charges `CONN_BYTES` to `stream_bytes` when added and refunds it exactly when it goes:
   `CONN_BYTES = size_of::<StreamState>() + netcore::tcp_record_bytes() + HELD_SOCK_BYTES`, rounded up to a multiple of 64, where
   `tcp_record_bytes()` = `size_of` of netcore's `Entry` (with its `Conn`) plus two B-tree slots (`conns` and `by_tuple`: key plus value
   each), and `HELD_SOCK_BYTES` is one slot of each of netd's held-socket indexes (step 3a: 16 bytes in `held`, 8 in `held_peers`, plus
   B-tree overhead per slot, counted as for `tcp_record_bytes`). A UDP or echo endpoint charges `size_of::<Endpoint>()` plus one B-tree
   slot, rounded the same way (it holds no socket). Delete `CONNS_PER_ACCOUNT`, `POOL_CONNS`, `STREAM_BYTES_PER_ACCOUNT`, `POOL_STREAM_BYTES`.
3a. **Held sockets are indexed, not listed** (connections are no longer counted, so the list would grow without bound and every `Connect` would
   cost a walk of it). `held_socks: Vec<(u64, u64)>` becomes `held: BTreeMap<u64 koid, u64 peer>` and `held_peers: BTreeSet<u64 peer>`,
   in a small pure struct `proto::net::HeldSocks` (in `proto` because `init` has no host tests; netd uses it) with `admit(koid, peer)
   -> bool` and `forget(koid)`. `admit` refuses when `held.contains_key(koid) || held_peers.contains(&koid) || held.contains_key(peer)`
   (the three cases of `netd.rs:983-984`: the same socket, the peer of one held, a socket whose peer is held), else inserts in both;
   `forget` removes `koid` from `held` and its peer from `held_peers`. netd is single-threaded: no lock. Each costs `O(log n)`; the memory
   is inside `CONN_BYTES` above, so it is charged to the stream's account like the rest of the connection.
4. **Buffer figures** (`proto::net::limits`, Linux's sysctls): `SND_BUF_DEFAULT` 16,384 (`tcp_wmem[1]`), `RCV_BUF_DEFAULT` 131,072
   (`tcp_rmem[1]`), `BUF_MIN` 4,096 (`tcp_*mem[0]`), `BUF_SET_MAX` 212,992 (`rmem_max`/`wmem_max`: the most an explicit size gets),
   `SND_BUF_AUTO_MAX` 4,194,304 (`tcp_wmem[2]`), `RCV_BUF_AUTO_MAX` 6,291,456 (`tcp_rmem[2]`). Replace `STREAM_BUF_*` and
   `STREAM_RCV_BUF_MAX`. **Wire unchanged:** `Connect`/`Accept`'s `snd_buf`/`rcv_buf` of 0 means the default and autotuned (`*_max` = the
   auto max); non-zero means explicit, clamped to `[BUF_MIN, BUF_SET_MAX]`, locked (`*_max` = the value). `clamp_bufs` becomes this and
   builds NLIM1's `TcpConfig`.
5. **The reservation is the current size; growth is a grant.** A connection is charged `CONN_BYTES + tcp_charged_bytes(id)` when it is made
   (the same points as today: `Connect`, a SYN taking an accept). In each pass, after the core calls and before `egress`, netd takes
   `take_tcp_buffer_wants()`; for each want it grants the growth if the pool is not under pressure and `charge_stream(account, delta)`
   succeeds, then calls `tcp_grow`; otherwise it counts `tcp_grow_refused` and leaves the connection as it is (not an error). A released
   connection refunds its current size. `refresh_accept_gates` uses the posted accept's starting size (it is replaced in NLIM3).
6. **Refusals.** A full pool is `NoBuffers` (libc `ENOBUFS`, as Linux past `tcp_mem[2]`); an account with a limit of its own (none is made
   today) still answers `Quota`.
7. **Orphans** (`netcore`): `ORPHAN_MAX` is replaced by `Core::set_tcp_limits(TcpLimits { max_orphans, max_tw })` (default: unlimited, for
   host tests). **`orphans` holds only live orphans:** `tcp_reset_orphan` removes `(orphan_since, id)` from `orphans` when it sets
   `orphan_reset` (keeping `orphan_since` on the entry; `tcp_remove`'s removal of an absent row is harmless), and the work-loop reset of an
   orphan holding unread data (`tcp.rs:1148-1152`) goes through `tcp_reset_orphan` instead of setting the flag by hand. So `orphans.len()` is
   the live count (`tcp_orphan_count`), and past `max_orphans` the oldest live orphan is `orphans.first()`, reset in `O(log n)`, with no
   walk past reset ones; a `#[doc(hidden)]` counter `orphan_visits` counts the orphan rows read to choose one. **An orphan's bytes stay charged to its own account until the connection is released**, exactly as a stream's:
   nothing is moved to ROOT and nothing walks an account's orphans. The account cannot close while charged (`svc::Accounts::close` refuses
   while `stream != 0`) and netd already closes it when its last charge is refunded (`netd.rs:1526-1530`, through `charged:
   BTreeMap<ConnId, (AccountId, bytes)>`). The pool counts every account's charges, so P is exact. There is no separate orphan byte pool
   (T96 (1)).
8. **TIME-WAIT** (`netcore`): `BTreeMap<Four, TimeWaitRec>` beside the existing `time_wait_timers` set; every linear search becomes a lookup
   by the full four-tuple `(local, lport, remote, rport)`, `tcp_time_wait_count` its `len`. That includes `tcp_port_in_use` (`tcp.rs:419-421`,
   called once per ephemeral-port probe): it looks up `(local, port, remote, rport)` with the connect's local address, as `by_tuple` is
   looked up beside it; the old match without `local` goes (a record holds a four-tuple, which is what RFC 9293 reserves). The expiry loop
   (`:1102`) and `tcp_input` (`:734`) look up the timer's or segment's key; the oldest record is no longer forgotten to make room (`tcp.rs:1050-1052` goes). Past `max_tw` a new TIME-WAIT is not kept: the connection closes at once, counted `tcp_tw_overflow`
   (Linux's "time wait bucket table overflow"). Records charge nothing to accounts: they are bounded by `max_tw`.
9. **`MAX_CONNS`** is deleted with the checks at `tcp.rs:493` and `:807` and `ConnectError::TooMany` (`status_of_connect_error` at
   `netd.rs:877` loses that arm): connections are bounded by the bytes each charges in netd, or by the caller in host tests.
10. **libc** (`libc/src/socket.rs:951-952,996-997`): `setsockopt(SO_RCVBUF|SO_SNDBUF, v)` stores `clamp(v, BUF_MIN, BUF_SET_MAX)`, which goes
    to the stack as the explicit, locked size; `getsockopt` returns twice the stored value (Linux's observable doubling); never set, it
    returns `RCV_BUF_DEFAULT`/`SND_BUF_DEFAULT`. The "applies at the next `connect` or `listen`" rule (T100 (4)) stays.
11. **Stats.** `proto::net::netd_stat` gains gauges `POOL_BYTES` (P), `POOL_USED`, `POOL_PRESSURE` (0 or 1), `MAX_ORPHANS`, `MAX_TW`,
    `RCV_BUF_LARGEST` (the largest receive buffer any connection has had); netcore counters `tcp_grow_refused`, `tcp_rcvbuf_grown`,
    `tcp_sndbuf_grown`, `tcp_tw_overflow`. All through the existing `GetStats`. The reply
    stays far inside `rt::net`'s `REPLY_MAX` (4096; NLIM4 raises it to 16,388): `GetStats` is `4 + 12 x pairs`, about 75 pairs today
    (netcore's counters, the ring's 11, netd's 3), about 100 with this epic's, so about 1,200 bytes; 4096 holds 341 pairs.
12. **Not here: the transmit queue.** The TCP work loop's room check (a connection leaves the work queue only when the transmit queue,
    the loopback queue and the frame budget have room) is NLIM4's, which changes those queues; this ticket leaves `tcp_poll`'s loop as it is.

**Acceptance check (written first; each fails today).**
- `proto/tests/net_accounts.rs` (H19's independent recomputation, extended): random histories of connect, grow, release, orphan and account
  close over a `u64` pool with accounts that have no limit of their own; the model recomputes usage from the history: refunds exact, the
  pool never exceeded, a growth refused exactly when the model says. Fails: counts, and growth is not modelled.
- `netcore/tests/tcp.rs`: `orphans_past_max_orphans_reset_the_oldest` (max 3); `time_wait_past_max_tw_is_not_kept` (max 2: the third closes
  with no record, `tcp_tw_overflow` 1); `a_time_wait_record_is_found_among_a_thousand`.
  `a_burst_of_releases_resets_the_oldest_live_orphan_each_time` (step count at two sizes): `max_orphans` 10, then 100 and 1,000 draining
  connections released in one batch with no poll between: each reset is `orphans.first()` before it, `tcp_orphan_count` never exceeds
  the max, and the orphan entries read (a `#[doc(hidden)]` counter `orphan_visits`) grow by one per release at both sizes. Fails today:
  reset orphans stay in the set and each release walks past them.
  `time_wait_blocks_only_its_own_four_tuple`: with 1,000 records, one of them `(L, 5000, R, 80)`, `tcp_connect` from local port 5000 to
  `R:80` is `AddrInUse` and to `R:81` succeeds; `tcp_visits` does not change (the check is two map lookups, not a walk of the records).
- `proto/tests/net_accounts.rs` `held_sockets_are_indexed` (step count at two sizes): `HeldSocks` counts its map operations in a
  `#[doc(hidden)]` counter; with 100 and then 10,000 pairs admitted, the same koid, a held socket's peer and a socket whose peer is held
  are each refused, `forget` frees both, and every `admit` costs at most 5 map operations and every `forget` at most 2, at both sizes.
  Fails today: the struct does not exist (netd's list is walked).
- Suite, `init/src/net_tests.rs` `net_stream_buffers_grow_and_come_back` (new, registered in `suite.rs`):
  (a) `POOL_BYTES` equals `min(machine pages x 4096 x 3/32, pages_room x 4096 x 3/4)` computed by the test from its own MACHINE and JOB
  readings of the stack's job;
  (b) over loopback, 16 MiB from client to server with default buffers, the server reading at once: `tcp_wscale_on >= 2`,
  `tcp_rcvbuf_grown >= 1`, `RCV_BUF_LARGEST > 65535`, SHA-equal;
  (c) after both ends close and the orphans drain, `POOL_USED` is back to its value before (NET13, NET22).
- Suite, `net_stream_quotas_and_bad_handles` and `net_clients_are_confined` Q6 rewritten against a stack whose job has a small page limit
  (`start_full_opts` gains a page limit for the stack's job, set so P is about 1 MiB): default streams are opened until `NoBuffers`, their
  count equal to `P / (CONN_BYTES + charged bytes of a default stream)` within one; a second client then also sees `NoBuffers` (the pool is
  shared, NET7 as amended); closing everything gives `POOL_USED` back exactly. Q6 opens UDP endpoints to `NoBuffers` and checks the count
  against P and the endpoint's charge the same way.
- `ctest sockets` (`libc/tests/c/sockets.c`): `SO_RCVBUF` set to 32,768 reads back 65,536; never set reads 131,072; set to 1,000,000 reads
  back 425,984.

**Tests and docs in the same PR.** The tests above; `proto/tests/wire.rs:783-787` (the new figures); `init/src/net_tests.rs:2204,3785`
(explicit `65536, 65535` posts become `131072, 131072`), `:3639-3647` (`PER_ACCOUNT`'s comment: no count); `netcore/tests/tcp.rs` uses of
`TooMany`. INVARIANTS.md: NET7 becomes "a limited account cannot exceed its limit; every account's connections are charged in bytes; the
pool bounds the stack and is shared by accounts that have no limit of their own"; NET13 ("reservation" is the current size; a growth is
charged before it happens; a refused growth changes nothing); NET22 unchanged. SYSCALLS.md and TEST-TOOLS.md: no change.

**Review and gates.** **Fable** (accounting in the stack: NET7, NET13); its own feature PR. No kernel locking: no census. About 1,300 lines.
