---
id: KLIM15
kind: slice
title: "A channel end's queue maps hold no blocks until the first message, and give them back when the queue drains"
area: kernel
horizon: long
complexity: M
change_risk: H
epic: kernel-limits
blocked_by: []
refs: [KLIM0, KLIM6, KLIM14, OD406, OD407, CONCURRENCY]
---

**Owner decision (2026-12-15): lazy allocation for the FMaps.** KLIM6 (PR #1135) made a channel end's inbound queue two FMaps (by serial, and by
(txid, serial)). Each keeps a floor of blocks from the end's creation (`CHANNEL_RECORD_BYTES`: 4 blocks per map plus fixed overhead; 16.6 KB of
heap per pair against a counting allocator), so that a put-back after a read never allocates. It is charged correctly, but it is real heap on
every end, including the many that never receive a message (the kernel's end of an exception channel, one end of a one-way channel, a
bootstrap channel after its one message). The boot log showed an idle child going from 23,024 to 37,232 bytes of heap, about 14 KiB, and the
128 MiB swap-map test no longer fit on the 256 MiB boot (PR #1136 made that test tolerate NO_MEMORY on thin-RAM boots).

**The design.**
- An end made empty holds no blocks. The first message allocates the floor, at the write, where NO_MEMORY is already an answer. A write that
  cannot get the floor is refused as it is today for a lack of memory, and the sender's charge is undone.
- When the queue drains to empty, the floor is released (a drain has nothing left to put back), so a channel that carried one message
  (a bootstrap channel) goes back to holding nothing.
- Once a message is queued the floor exists, so the put-back guarantee of KLIM6 holds from then on: no allocation after a read, no refusal
  at a place that cannot be refused.
- The release at drain runs where a read ends. State what lock or section it runs under; free in slices if it can be large (a floor is
  4 blocks per map, so it is small). No lock, flag or busy bit is added.
- `CHANNEL_RECORD_BYTES` shrinks to the fixed overhead of an empty end; the floor's bytes are charged with the first message and credited at
  the release. Read KLIM6's lowering, trimming, charge and audit logic first: it may assume the floor exists from creation.
- KLIM14 (a minimum capacity) is independent of this change; they may land in either order.

**Acceptance check (written first).** Host: an empty channel end holds no heap blocks (the counting allocator); the first write allocates the
floor and a read after it never allocates (a failing allocator after the write); a drain returns the floor; a write that cannot allocate the
floor fails and leaves the charge undone. Suite: the idle child's heap after boot is within a few hundred bytes of its figure before KLIM6
(report both figures in the PR); the swap test's `NO_MEMORY` tolerance (PR #1136) is removed and the 2^30 attach is required to succeed on the
256 MiB boot again if the room is there, or the PR says what room is still short.

**Review and gates.** Fable (memory ownership, the put-back guarantee). Lock census if a lock or wake path moves.
