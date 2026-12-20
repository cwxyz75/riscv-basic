---
id: STR13
kind: slice
title: "Real file locks: fcntl record locks and flock, held through a channel that releases them when the holder dies, with blocked waits ended by a message"
area: fs
horizon: long
complexity: H
change_risk: M
epic: streams
blocked_by: [STR9]
refs: [STR0, OD379, OD426, T142, T147, FS-SPEC, S4-SPEC, FILE-STATUS]
---

## Today

`fcntl(F_SETLK/F_SETLKW/F_GETLK)` and `flock` succeed and lock nothing (`libc/src/fd.rs:1965-1975`, `libc/src/posix2.rs:339`), so two SQLite writers can corrupt
a database. `st_ino` is a hash of the path (`fd.rs:2180`), so it cannot name a file.

**The rules.** POSIX locks belong to the process, cover ranges that split and merge, are not inherited by `fork`, and **all go when the process closes any
descriptor of the file**. `F_SETLKW` fails with EDEADLK on a cycle and EINTR on a signal. `flock` belongs to the open description and covers the whole file; the two kinds ignore each other.

## The change

1. **A pure crate `filelock`:** per file, granted ranges in a map by start, and waiters in arrival order. `request(owner, kind, range) -> Granted | Queued(ticket) | Deadlock`,
   `unlock`, `drop_owner`, `test`. A release examines only waiters whose range overlaps it, through an interval index, and grants in arrival order.
2. **Who owns a lock.**
   - **`flock`: the file's connection.** It already belongs to the open description: `dup`, `fork` and a started program (DSC2) share it, and the last close ends it. So `(flock 9; ...) 9>lock` works, where the program that locks exits and its starter must go on holding. An owner made at lock time would die with the locker.
   - **`fcntl`: a channel per process and file.** `LOCK_OWNER` on a file connection carries one end; the server binds its end for PEER_CLOSED, which releases everything that owner holds and grants waiters. **The process sends its lock operations on that channel**, whichever descriptor it used, so a second open of the file reaches the same owner and no number names one (it could be forged).
3. **Operations** in `fileserver`: `LOCK(kind, range, wait)`, `UNLOCK`, `TESTLOCK`, `LOCK_CANCEL(ticket)`. **LOCK always answers at once**: granted, busy, or queued with a ticket. No call is held open. This replaces the "held call" noted in T142; the grant still lives as a handle does, as OD379 asks.
4. **Waiting.** A LOCK that may wait **carries one end of a channel of its own**. When it is granted the server writes one message on that end and closes it. libc waits there, with signals, through `sig::wait_any`. One wait, one channel: on a channel shared by threads, or for `flock` by processes, one sleeper would take another's grant.
   On a signal it sends `LOCK_CANCEL`; if the answer says the grant came first, the call succeeds, else EINTR. The server dying is PEER_CLOSED: ENOLCK.
5. **Which file.** STAT, FSTAT **and READDIR** all return the server's node id, and `st_ino` is it in every call. `st_dev` becomes an id of the server's volume, the same in `stat` and `fstat` and in every process (today `fstat` gives 0 and `stat` a handle number, `fd.rs:2221`, :2339). SQLite compares the two to notice a moved file. libc's map of `fcntl` owners is keyed by both.
   `close` of any descriptor of a file with `fcntl` locks sends UNLOCK of everything first, so the release is done when `close` returns.
6. `fork`'s child closes its copies of the `fcntl` owner channels in `fd::fork_child`, so the parent's death still releases them. `exec` keeps `fcntl` locks (SGN9 passes the channels).
7. **Deadlock:** owners carry a token (the koid of one event per process). The server follows waits-for edges from the requester, at most one step per owner, when it queues. Cycles across two servers are not found: document it.

## Acceptance

- **Host:** `filelock/tests/model.rs`: random requests by five owners against a byte-array reference, for grants, splits, merges and fairness; a cycle of three is
  refused. **Work count:** an unlock with 10,000 waiters on other ranges examines none of them. **Mutation checks:** grant out of order; skip the merge.
- **C, against the host** (`libc/tests/c/locks.c`): two processes over overlapping ranges; close of a second descriptor drops the locks; `fork` does not inherit fcntl locks and shares flock's; EDEADLK; EINTR; a child locks an inherited descriptor with `flock` and exits, and the parent still holds it. `stat` equals `fstat` on `(st_dev, st_ino)`, and files of two servers never compare equal.
- **Suite:** `a_killed_holder_frees_its_locks_and_the_waiter_is_granted`, `two_threads_waiting_for_two_locks_each_get_their_own`, `two_sqlite_writers_keep_the_database_whole` (the host's `sqlite3` checks integrity).
- T142 (1) and T147 (2)'s `flock` part are struck. Default review; Opus on `filelock`.
