---
id: NLIM4
kind: slice
title: "net-limits 4: the neighbour table at 1024 in maps, frame queues of 1000 under a frame byte budget, GetArp at 1024, and a 4096-entry DNS cache with real TTLs"
area: net
horizon: long
complexity: M
change_risk: M
epic: net-limits
blocked_by: [NLIM2]
refs: [NLIM0, OD411, OD406, NET-SPEC, S9-SPEC, T101]
---

**Today.**
- `netcore/src/lib.rs:36` `ARP_CACHE_MAX` 64 in a `Vec<ArpEntry>` (`:212`): every `lookup` and `learn` runs `retain` over the whole cache
  and a linear `find` (`:662-700`); eviction is a linear `min_by_key`. `resolving: Vec<Resolving>` is searched linearly (`:566-610`, the
  ARP timers in `poll`), and `earliest_with` takes a linear `min`. `:38-39` `ARP_PENDING_PER_ENTRY` 4 and `ARP_PENDING_TOTAL` 16
  (`:576-588`). `:46` `TX_QUEUE_MAX` 64 frames (`:645`). `netcore/src/tcp.rs:27` `LOOPBACK_QUEUE` 32 (TCP `:912`, `:1156`; UDP `lib.rs:522`).
- `netcore/src/lib.rs:433-436`: closing an endpoint walks every pending packet of every unresolved neighbour; `:275`, `:588` sum the
  queues on each call. `netcore/src/tcp.rs:1139-1175`: with the transmit queue full, each pass pops, visits and re-queues every queued
  connection without sending.
- `proto/src/net.rs:115` `ARP_MAX` 64 bounds `GetArp`'s reply (`:675-700`). The client reads every reply of the stack's service channel
  into a buffer of `REPLY_MAX` 4096 bytes (`rt/src/net.rs:29`, used at `:166` and `:238`): a reply of 1,024 rows (16,388 bytes) would not fit.
- `dns/src/lib.rs:230-262`: `CACHE_ENTRIES` 16 in a `Vec`, a linear `find`, a `retain` per call, the oldest evicted; `MAX_TTL_SECS` 300.
  `rt/src/resolve.rs:117-121` caches every answer for 60 s because `Step::Done` (`dns/src/lib.rs:276`) carries no TTL (T101 (3)).
- Pinned by `netcore/tests/scripted.rs:262-281`, `netcore/tests/simulation.rs:144-152`, `proto/src/net.rs:905-907`, `dns/tests/dns.rs:259-284`.

**Design.**
1. **Neighbours** (Linux's `gc_thresh3` 1024 entries and `unres_qlen_bytes` 212,992 per unresolved neighbour).
   - `arp: BTreeMap<Ip, ArpEntry>` and `arp_expiry: BTreeSet<(Instant, Ip)>`; expired entries are popped from the front of the set when the
     table is looked at, so a lookup costs `O(log n)` and expiry costs only the expired.
   - `resolving: BTreeMap<Ip, Resolving>` and `resolve_timers: BTreeSet<(Instant, Ip)>`; `earliest_with` reads the first.
   - `NEIGH_MAX = 1024` counts resolved **and** resolving entries (Linux counts INCOMPLETE ones). Full: evict the resolved entry that expires
     soonest (`arp_evictions`); with only resolving entries left, a new resolution is refused and its packet dropped (`arp_table_full`).
   - **Pending packets are numbered and indexed by endpoint.** Each `Pending` gets a `seq: u64` from a core counter that only grows.
     `Resolving.queue` becomes `BTreeMap<u64 seq, Pending>` (the oldest is `pop_first`) with `Resolving.bytes: usize`, the sum of its
     packets' lengths, kept up to date at every insert and removal. Beside it, `pending_by_ep: BTreeMap<(EpId, u64 seq), Ip>` has a row for
     each queued packet that carries a cookie (a UDP or echo send). Per resolving entry the queued packets are bounded in bytes,
     `UNRES_QLEN_BYTES = 212_992`: while `bytes` plus the new packet's would exceed it, `pop_first` drops the oldest (`arp_queue_dropped`).
     **Every removal of a pending packet** (that drop, the flush in `learn`, the give-up in `poll`, an endpoint's close) removes its
     `pending_by_ep` row and subtracts its length from `Resolving.bytes` and from the frame total (step 2), so the three always agree.
     **`close(ep)`** takes the range `pending_by_ep.range((ep, 0)..=(ep, u64::MAX))` and, for each row, removes that `seq` from that
     neighbour's queue; a neighbour whose queue becomes empty is removed from `resolving` and its row from `resolve_timers`. It reads only
     the closing endpoint's packets: today's walk of every neighbour's queue (`lib.rs:433-436`) is deleted. The core is single-threaded
     (netd's one pass): no lock. Each index row is charged with its frame: the frame total counts a pending packet as its length plus
     `PENDING_OVERHEAD` (a `const`, the `size_of` of the `Pending` and two B-tree slots, rounded up to 64).
     `ARP_CACHE_MAX`, `ARP_PENDING_PER_ENTRY` and `ARP_PENDING_TOTAL` are deleted (Linux has no total).
   - A counter `neigh_visits` (entries examined: neighbour rows and pending packets read) like `tcp_visits` (T330).
2. **Frame queues** (Linux's device queue lengths): `TX_QUEUE_MAX = 1000` (`txqueuelen`), `LOOPBACK_QUEUE = 1000` (`netdev_max_backlog`,
   lo's queue too). **Frame byte budget:** `Core::set_frame_budget(bytes)` bounds the bytes of every frame the core holds (unresolved
   queues, TX, TCP loopback, UDP loopback). The total is **a running count, never a sum**: a field `frame_bytes: usize` on `Core`, added to
   at every enqueue (`queue_frame` into `outq`, `route` into a neighbour's queue, `tcp_emit` into `loopback`, the UDP send into `udp_loop`)
   and subtracted at every dequeue, drop, flush and close (`egress` taking from `outq`, `tcp_poll` delivering `loopback` and `udp_loop`,
   step 1's removals); `Core::frame_bytes()` returns the field, `O(1)`. `pending_len` (`lib.rs:275`, a sum over every neighbour) becomes a
   second running count, `pending_frames`, kept beside it. Past the budget a new frame is dropped and counted (`frame_budget_drops`).
   Host default: unlimited. netd sets it to `P / 8` (NLIM2's pool) and charges that much to the pool (ROOT) at start, so the pool arithmetic
   stays exact and a datagram storm to absent neighbours cannot grow netd past its budget. A `#[doc(hidden)] Core::check_frame_bytes()`
   recomputes both counts by scanning every queue and compares (a test's oracle, as `tcp_check_indices` is; never called by netd).
   **The TCP work loop checks for room before it takes a connection** (this ticket owns it because it changes the queues and adds the
   budget; NLIM2 leaves the loop alone and says so). Today a connection is popped from `work`, finds `outq` or `loopback` full, sends
   nothing and is put back, so with the queue full a pass visits every queued connection for nothing (`tcp.rs:1139-1175`). The loop
   becomes: while `work` is not empty and there is room (`outq.len() < TX_QUEUE_MAX`, `loopback.len() < LOOPBACK_QUEUE`, and
   `frame_bytes + FRAME_MAX <= budget`), pop the front and send up to `SEGMENTS_PER_CONN`; when room runs out, stop, leaving the rest queued
   in order (a connection stopped mid-send goes to the back as today). `tcp_next_deadline` already returns "now" only with room, so a full
   queue costs no pass until `egress` frees some.
3. **`GetArp`.** `proto::net::limits::ARP_MAX = 1024` (equal to `netcore::NEIGH_MAX`; a unit test asserts it): the reply is `4 + 16 x 1024`
   bytes, inside `MAX_MSG_BYTES`. `rt/src/net.rs`'s `REPLY_MAX` becomes `4 + 16 * proto::net::limits::ARP_MAX` (16,388; a `const`
   expression, so it follows `ARP_MAX`), the largest reply of the service channel; `GetStats` (about 1,200 bytes after NLIM2) stays
   below it. libc-limits' LLIM2 relies on this ticket raising it.
4. **DNS cache** (systemd-resolved's figures: 4096 entries, TTL at most 2 h). `dns::Cache` = `BTreeMap<Vec<u8>, (Vec<[u8; 4]>, u64)>` (the
   name lower-cased, no final dot) and `BTreeSet<(u64 expires, Vec<u8>)>`; `get` pops expired entries from the set's front, then looks up;
   `put` replaces; at `CACHE_ENTRIES = 4096` it evicts the entry that expires soonest (resolved evicts by `until`). `MAX_TTL_SECS = 7200`.
   **The TTL comes out of the query:** `Step::Done(Result<(Vec<[u8; 4]>, u32), Failure>)`, the TTL being the smallest of the answer's address
   records and the CNAME records that led to them; `rt/src/resolve.rs` caches with it (the 60 s stand-in goes).

**Acceptance check (written first; each fails today).**
- `netcore/tests/scripted.rs`: `the_neighbour_table_holds_1024_and_evicts_the_soonest_to_expire` (a /20 subnet, 1,025 neighbours learned);
  `an_unresolved_neighbour_queues_212992_bytes_and_drops_the_oldest`; `a_table_full_of_resolving_entries_refuses_a_new_one`;
  `the_tx_queue_holds_1000_frames`; `the_frame_budget_drops_and_counts`; `a_lookup_examines_one_entry` (1,024 entries, 1,000 lookups:
  `neigh_visits` at most 1,000 plus the expired). The existing ARP-cache test at `:262-281` is replaced.
- `netcore/tests/scripted.rs` `closing_an_endpoint_reads_only_its_packets` (step count at two sizes): 10 and then 1,000 unresolved
  neighbours, each with 50 queued packets from endpoint A and one from endpoint B; closing B adds at most 2 per B packet to `neigh_visits`
  at both sizes, every A packet is still queued in order, and `frame_bytes()` fell by exactly B's packets. Fails today: no counter, and
  `close` walks every queue.
- `netcore/tests/simulation.rs`: every scripted and simulated step (the storm, the lossy seeds) is followed by `check_frame_bytes()`; a
  property test of 300 seeds of random sends, ARP replies and timeouts, closes and `egress` calls does the same. Fails today: the method
  does not exist.
- `netcore/tests/scripted.rs` `a_full_transmit_queue_costs_no_visits` (step count at two sizes): 100 and then 2,000 connections with data
  queued and the TX queue full: one `poll` adds 0 to `tcp_visits` at both sizes; after `egress` frees 8 frames, the next `poll` adds at
  most 2 (the connections that fill them, in order). Fails today: every queued connection is visited.
- `netcore/tests/simulation.rs:144-152`: the storm's bounds become the new figures and the frame budget.
- `proto/src/net.rs` unit test: 1,024 rows round-trip; a count of 1,025 is refused.
- `rt/src/net.rs`: a compile-time check beside `REPLY_MAX`, `const _: () = assert!(REPLY_MAX >= 4 + 16 * ARP_MAX && REPLY_MAX >= 4 + 12 * 341);`
  (a full ARP table, and 341 stats pairs), and `proto/src/net.rs`'s unit test asserts `encode_arp` of 1,024 rows is exactly `4 + 16 * ARP_MAX`
  bytes. Fails today: 4096 < 16,388, the build stops.
- `dns/tests/dns.rs`: `the_cache_holds_4096_and_evicts_the_soonest_to_expire`; `ttl_is_capped_at_two_hours`;
  `a_lookup_reports_the_smallest_ttl_of_its_answer` (a CNAME with TTL 30 to an A record with TTL 600 gives 30). The existing
  `the_cache_expires_evicts_and_ignores_case` keeps its case and expiry checks with the new figures.
- No QEMU test: it is all host logic (TESTING.md).

**Tests and docs in the same PR.** The tests above. INVARIANTS.md NET5: the bounds it names become 1024 neighbours with 212,992 bytes
each while unresolved, device queues of 1000, and the frame budget. SYSCALLS.md, TEST-TOOLS.md: no change.

**Review and gates.** Default review. No kernel locking: no census. About 800 lines.
