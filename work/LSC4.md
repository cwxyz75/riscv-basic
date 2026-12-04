---
id: LSC4
kind: slice
title: "libc-scale 4: sockets with separate read and write locks, poll without the socket lock (T100 (1)); channel_call in the net, blk and launch clients"
area: libc
horizon: long
complexity: M
change_risk: M
epic: libc-scale
blocked_by: [LSC3]
refs: [LSC0, OD280, T100, R4, docs/prompts/sync-scale.md]
---

**What.**
1. **Socket locks.** A socket's mutex is held for the whole of a blocking `recv` or `accept` (`libc/src/socket.rs` about lines
   398-411). So a `send` from another thread, and `poll` (which locks every socket in `sock_ready`, about line 904), wait behind
   it.
   - Split the state into a receive half and a send half, each with its own lock, and a small shared part.
   - A blocking call holds no lock while it waits.
   - `poll` reads the signals without taking either lock.
   - Strike T100's part (1) with a dated note in `work/T100.md`.
2. **RPC clients.** The net client (`rt/src/net.rs` about lines 106-160), the blk client (`rt/src/blk.rs` about lines 61-74) and the
   launcher client (`rt/src/launch.rs` about line 50) each write, then `object_wait`, then read, and drop a reply whose
   transaction id does not match.
   - Use `channel_call`: one system call, the server lent the caller's priority (DC1), and replies matched by the kernel.
   - The fs client already does this.
   - R4's step 1 asks for "the typed request/reply client". If this change is that client, say so in `work/R4.md` with a dated
     note; if not, leave R4 as it is.

**Acceptance, written first.**
- `ctest sockets` extended with a test where one thread blocks in `recv` on a TCP socket while another `send`s on it and a third
  `poll`s it. The send and the poll return while the recv is blocked, shown by the peer's echo, not by time. The transcript is the
  host's.
- The existing network, blk and launcher suite and shell tests stay green; they are the check that the clients still work.
- Suite: a net request made from a thread at a raised priority lends it to netd (DC1's existing test pattern), which fails today
  because there is no `channel_call`.

**Review.** Default. **PR.** One PR into `epic/libc-scale`.
