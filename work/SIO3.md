---
id: SIO3
kind: slice
title: "server-io 3: block I/O by ring with multi-sector requests; fsd serves cache misses without blocking other clients; multi-page pager supply"
area: fs
horizon: long
complexity: H
change_risk: M
epic: server-io
blocked_by: [SIO2]
refs: [SIO0, OD278, OD280, FS-SPEC, S4-SPEC, F5A, docs/prompts/sync-scale.md]
---

**What.**
1. **The block protocol** (`proto::blk`) gains a ring transport (SIO1): requests and completions as records, data in a shared
   buffer VMO the client owns.
   - A request may cover up to the protocol's limit (`MAX_IO_SECTORS` is 16 today; raise it to at least 256 sectors, 128 KiB,
     and record the figure in an OD entry).
   - The channel protocol stays for control (attach, discard and info, F5A).
   - The block server (the virtio-blk driver's server) serves the ring.
2. **fsd** uses it through SIO2's pipelined pattern.
   - A cache miss issues its read and returns to the loop. The request that needed it continues when the completion arrives.
     Other clients' requests that hit the cache are served meanwhile.
   - Read-ahead of the next extent on sequential access.
   - The per-call `Vec` allocation of `rt/src/blk.rs` goes.
3. **Pager supply.** fsd's pager supplies a run of pages with one `vmo_create` of the run's size and one `pager_supply`, not four
   calls per 4 KiB page (`init/src/bin/fsd.rs` about lines 129-132). The `retry` helper's `thread_yield` spin (about lines 88-98)
   becomes a wait on the condition it retries for. Find which status it retries on; a quota or pressure wait uses the memory
   pressure object.

**Acceptance, written first.**
- Host: the blk ring codec and the fsd cache's miss continuation logic (doofs or proto tests), against the synchronous version as
  the reference: same bytes, any completion order.
- Suite `a_cache_miss_does_not_stall_other_clients`: client A reads an uncached file while client B reads a cached one. B's 100
  reads complete while A's first is outstanding, shown by an fsd counter or ordering, not by time.
- The existing fs suites, the crash harness and the SQLite port stay green.

**Review.** Default. **PR.** One PR into `epic/server-io`.

**2026-12-14 (OD380).** In this ticket too, as the first user of a ring between processes:
- `rt::ring` between processes is a VMO plus a channel: the waiter's port has the doorbell (a new event doorbell) and the channel's PEER_CLOSED
  bound. The futex doorbell cannot be used across processes, and the `port_queue` doorbell not across a trust boundary. Acceptance: a test in
  which the peer dies while the other side sleeps, and the wait ends.
- A ring lends no priority. Today fsd's `channel_call` lends the block driver the caller's priority (INVARIANTS DC1); SIO2's pipelining and this
  ring end that. Say so in the PR, with what priority the driver runs at (T268).
