---
id: Q-FA9
kind: decision
title: A supervisor's wait (port_wait, object_wait, a blocking read, channel_call) can be refused NO_MEMORY: what should a supervisor do then, when it may neither retry for memory nor exit
area: kernel
horizon: near
refs: [FA9, FA0, OD422]
---

**Seen (FA9's review, by reading; not observed).** `object_wait`, `port_wait` and `channel_call` answer NO_MEMORY when the kernel cannot make the
thread's wait record (SYSCALLS.md, `object_wait`). The supervisors treat that as they treat any failed wait, from before FA9:

- `sessiond` returns 42 (the session port's wait), and reads a refused console read as "the terminal is gone" (47).
- `volmgr` returns 6 (its supervision port).
- `netsup` goes round its loop again with no deadline, so it spins while the refusal lasts.

OD422 says a supervisor keeps running through a refused restart or login, and CONCURRENCY rule 4 forbids waiting or retrying for memory, so a
daemon has no good answer of its own. **To decide:** whether a thread's wait record should be reserved (by the kernel at thread creation, or by
an explicit call at the daemon's start-up) so that a daemon's steady-state wait cannot be refused, or what the daemon should do instead.
