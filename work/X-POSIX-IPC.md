---
id: X-POSIX-IPC
kind: topic
title: "The remaining POSIX IPC: shm_open on a memory server of its own, System V shared memory and semaphores, message queues"
area: libc
horizon: someday
refs: [OD387, docs/records/ipc-libc-rationalization-2026-12-14.md]
---

The last rows of the rationalization's "Missing POSIX interfaces". All of it is user space over calls that exist, so it can follow the freeze.

- `shm_open` and named semaphores are files under `/tmp` today and work. A `/dev/shm` directory of memfsd's, with its own account, would give them the usual place.
- `shmget`, `semget`: integer keys over the same directory; semaphores on shared futexes. Old PostgreSQL and X's MIT-SHM use them.
- `mq_open` and its family: a channel behind a node (SKT6), with priorities. Rarely used.

Not planned in detail: no port we have needs it.
