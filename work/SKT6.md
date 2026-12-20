---
id: SKT6
kind: slice
title: "A bound local socket is a node in the file tree that holds its channel, so paths, permissions, stat and unlink work on it as on any file"
area: fs
horizon: long
complexity: M
change_risk: M
epic: sockets
blocked_by: [IPK0]
refs: [SKT0, OD398, OD434, OD441, OD442, STR8, S4-SPEC, USER-VIEW-SPEC]
---

**The owner's decision (OD434, 2026-12-20):** a bound local socket is a node in the file tree, as on Unix, and not an entry in the registry. Programs bind under `/tmp` and in directories of their own, and `unlink`, `chmod` and `stat` the path; the registry has none of that and keeps to system services.

## The change

1. **`Kind::Socket`** in `memfs`: a node with a name, mode, owner and times, and one handle: the write end of the bound socket's channel.
2. Two operations in `fileserver` (STR8):
   - `MKSOCK(name, mode, type, flags)` with that handle: CREATE on the directory, EXISTS if the name is taken. The server keeps the handle. `type` is stream, datagram or seqpacket. Flag `WITH_OWNER`: the server binds PEER_CLOSED and removes the node when the owner goes (for abstract names).
   - `CONNSOCK(path)`: WRITE on the node's path as for an open; answers the type and a duplicate with WRITE, WAIT, INSPECT, SIGNAL_PEER, TRANSFER and DUPLICATE (a connected datagram socket is itself passed on). It never waits for the owner.
3. STAT gives `S_IFSOCK`; `OPEN` of it answers a new status `IS_SOCKET` (OD442 (8)), added to `proto::file::status` and listed in FILE-STATUS, which libc maps to ENXIO; `unlink`, `rename` and `chmod` are the ones every node has.
4. **The owner's death leaves the node**, as on Unix: a `connect` then finds the channel's peer closed and fails with ECONNREFUSED; `bind` to the same name is EADDRINUSE until someone unlinks it.
5. The account that made the node pays for it, the handle included, as for any node.
6. **`/run`** is a directory of the session's memfsd, made at session start, writable by its programs. **A program started with a new scope** (`NEW_SCOPE`, SGN6 (4), OD441) gets a `/run` of its own: its starter makes a fresh directory of the session's memfsd, binds it at `/run` in the program's namespace, and removes it when the program ends. Every other program, one in the default confined namespace included, uses its session's `/run` (OD442 (9)). fsd refuses `MKSOCK` with NOT_SUPPORTED (`EOPNOTSUPP`): a disk cannot hold a channel.

## Acceptance

- **Host:** `memfs/tests/model.rs` gains the kind; `fileserver/tests/protocol.rs` gains the two operations, with every right refused in turn. A removed node closes its handle (counted).
- **Suite:** `a_socket_node_outlives_its_owner_and_refuses`, `a_directory_without_create_refuses_a_bind`, `a_program_in_a_new_scope_has_a_run_of_its_own` (it cannot see the session's `/run`), `a_job_in_the_default_confined_namespace_uses_the_sessions_run`, `open_of_a_socket_node_is_enxio`.
- `ls -l` shows `s`; `find -type s` finds it, in the shell test. Default review.
