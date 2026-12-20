---
id: IPK3
kind: slice
title: "Kernel: socket_readv and socket_writev, peeking at a socket and at a channel front message, and a SOCKET topic with the bytes ever written and read"
area: ipc
horizon: long
complexity: M
change_risk: M
epic: ipc-kernel
blocked_by: [IPK2]
refs: [IPK0, T364, SYSCALLS]
---

## The change

1. **`socket_readv` / `socket_writev(socket, args, size)`**: a versioned record `{ iov pointer, count, flags }`. At most 1,024 segments (more is INVALID_ARGS) and 64 KiB in all, so the work is one write's. Gather into IPK2's staged pages and scatter from claimed pages, with no lock held. Flag `ATOMIC` as IPK2's. `socket_read` and `socket_write` become the one-segment form of the same code.
   The trap's staging today assumes one pointer and length (`kernel/src/user/trap.rs:485-496`): give it a form that gathers a vector, reading the vector itself once.
2. **`PEEK`** on `socket_readv`: copies without taking. It must not advance the end's `taken` count, or a concurrent read restarts for nothing.
3. **`PEEK` on `channel_read`**: the front message's bytes, its size and its handle count; no handle moves and nothing is held. With another reader holding the front message it answers as that reader's hold does now.
4. **The SOCKET topic** (10): bytes queued for this end, its capacity, the peer's free room, shut-down state of both ways, and **`written` and `read`**: bytes ever queued to and taken from this end, 64 bits, **and the same two for the peer's end** (`peer_written`, `peer_read`). SKT8 places passed handles by them, and `SIOCOUTQ` is their difference.
   Read both ends in one pair hold. INSPECT is not in a socket's default rights: add it.

## Acceptance

- **Host:** vectored calls equal the plain calls over the joined bytes, for random splits with empty segments; a peek then a read return the same bytes; `written - read` equals what is queued.
- **Loom:** a peek racing a read: bytes of one moment, and the read never restarts because of it.
- **Suite:** `a_vector_of_1025_segments_is_refused_before_anything_moves`, `a_peek_leaves_the_handles`, `the_socket_topic_counts_every_byte`.
- `info_calls.rs`, `abi_conformance`, `kfuzz-gen`, `syscall-tests.tsv`. ABI additive. **Fable review.**
