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
   - Per resolving entry the queued packets are bounded in bytes, `UNRES_QLEN_BYTES = 212_992`, the oldest dropped (`arp_queue_dropped`).
     `ARP_CACHE_MAX`, `ARP_PENDING_PER_ENTRY` and `ARP_PENDING_TOTAL` are deleted (Linux has no total).
   - A counter `neigh_visits` (entries examined) like `tcp_visits` (T330).
2. **Frame queues** (Linux's device queue lengths): `TX_QUEUE_MAX = 1000` (`txqueuelen`), `LOOPBACK_QUEUE = 1000` (`netdev_max_backlog`,
   lo's queue too). **Frame byte budget:** `Core::set_frame_budget(bytes)` bounds the sum of the bytes of every frame the core holds
   (unresolved queues, TX, TCP loopback, UDP loopback; `Core::frame_bytes()`); past it a new frame is dropped and counted
   (`frame_budget_drops`). Host default: unlimited. netd sets it to `P / 8` (NLIM2's pool) and charges that much to the pool (ROOT) at
   start, so the pool arithmetic stays exact and a datagram storm to absent neighbours cannot grow netd past its budget.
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

**Review and gates.** Default review. No kernel locking: no census. About 600 lines.
