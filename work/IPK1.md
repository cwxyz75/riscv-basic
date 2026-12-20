---
id: IPK1
kind: slice
title: "Kernel: object_signal_peer sets user bits on the other end of a channel or socket, the owner clears its own, and a bit set before a close is seen no later than the close"
area: ipc
horizon: long
complexity: M
change_risk: H
epic: ipc-kernel
blocked_by: [DSC0]
refs: [IPK0, OD397, OD380, OD311, T357, INVARIANTS, SYSCALLS]
---

## Today

- User bits 24 to 31 (`USER_MASK`) exist on events only, set by `event_signal` (`kcore/src/ipc.rs:3923-3955`). `object_wait` and `port_bind` already accept them on any object.
- A channel's or socket's signals are derived from its state by `signal_word(o, peer)` (`kcore/src/ipc.rs:4319-4339`) and stored in the slot by the settle (`kcore/src/observe.rs:2138-2260`).
- `with_pair_settled(id, peer, f)` applies `Settled.asserted` to **its first argument only**.

## The change

1. `Channel` and `SocketEnd` gain `user: u32`, ORed into `signal_word`.
2. **`object_signal_peer(handle, clear, set)`**, right SIGNAL_PEER (bit 11, free today), in the default rights of both kinds. Bits outside `USER_MASK` are INVALID_ARGS. It calls `with_pair_settled(peer, Some(me), ..)` with
   `asserted: set`, so an EDGE binding reports a set **even when the bit was already up**. PEER_CLOSED if there is no peer; NOT_SUPPORTED if the peer end is the kernel's own (a pager's or an exception channel). The peer keeps its bits after this end closes.
3. **`event_signal` becomes `object_signal`**, accepting channel and socket ends for the caller's *own* bits, with the existing SIGNAL right. Add SIGNAL to the socket's default rights. Without this a level doorbell could never be lowered by its reader. Keep the old name as an alias in `rt` for one release of the tree, then remove it in the same PR's last commit.
4. **Order.** `socket_shutdown`, close and this call take the same pair locks, so a bit set first is seen no later than WRITE_CLOSED or PEER_CLOSED. Write it as INVARIANTS K1-ORDER, with the test that pins it.
5. Both calls are hot calls: no global lock, no allocation (`is_hot`, `kernel/src/user/hot.rs:90`).

## Acceptance

- **Host** (`kcore/tests/observer_model.rs`, `port_model.rs`): random sets and clears from both ends, against a reference, for level, ONESHOT and EDGE bindings.
- **Loom** (`hot_concurrency.rs`): set then close against a waiter bound to both bits: never the close alone. Negative control: settle the bit outside the pair's hold.
- **Suite:** `a_peer_signal_wakes_a_port_and_an_object_wait`, `a_second_set_is_a_second_edge`, `a_reader_lowers_its_own_bit`, `a_handle_without_signal_peer_is_refused`, `the_peers_bits_outlive_the_signaller`.
- `rights_kinds.rs`, `rights_table.rs`, `abi_conformance`, `kfuzz-gen`. Census boot. **Fable review.**
