---
id: SKT9
kind: slice
title: "A ring between processes rings on its channel own signal bit, and NET-SPEC says the doorbell rule the code follows"
area: net
horizon: long
complexity: M
change_risk: M
epic: sockets
blocked_by: [IPK0]
refs: [SKT0, OD378, OD380, OD397, T357, IPK1, NET-SPEC]
---

## Today

A ring between processes is a VMO, a channel and a separate event for each side, with the event and the channel's PEER_CLOSED bound to one port (OD380; `rt/src/ring.rs`, `EventBell`). `netd` and `netdrv`, and fsd and blkd, use it. NET-SPEC 5.5 still says "ring only if the ring was empty", which loses a wake-up (T357); the code rings whenever the flag reads 1.

## The change

1. **`ChannelBell`** in `rt::ring`: ring is `object_signal_peer(channel, 0, bit)`; the sleeper binds its own end for `bit | PEER_CLOSED` with EDGE, so it need not clear the bit and each ring is an edge (IPK1). The flag protocol of `kcore::ring` is unchanged.
2. Move `netd` and `netdrv`, then blkd and its clients. Their setup passes one handle less a side. Delete `EventBell`.
3. `netdrv`'s 10 ms safety poll (OD386 kept it): with the edge bound before the flag is raised and the ring rechecked after, name the case it still covers. If there is none, delete it and say so to the owner in the PR; if there is one, fix that case with its event.
4. NET-SPEC 5.5's amendment: the producer rings whenever the consumer's flag reads 1. Close T357.

## Acceptance

- **Loom:** `kcore/tests` ring models with the new bell: bind, raise the flag, recheck, sleep, against publish and ring. Negative control: recheck before the flag.
- **Suite:** `a_ring_peer_that_dies_wakes_the_sleeper_through_the_same_binding`, the existing ring, network and block tests.
- System calls per packet under load are no more than before (`net_tcp_churn`'s counters, in the PR). Default review.
