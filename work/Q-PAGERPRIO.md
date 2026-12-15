---
id: Q-PAGERPRIO
kind: decision
title: "A vmo_read or vmo_write that misses waits on fsd's pager, which inherits no priority: how is CONCURRENCY rule 3 met?"
area: fs
horizon: long
refs: [OD383, OD380, SIO4]
---
Rule 3 (`docs/reference/CONCURRENCY.md`): where one known thread will do what is waited for, it inherits the waiter's priority. Before SIO4 a `read` or
`write` of a file was a `channel_call`: the thread that read the request ran at the caller's priority while it served it (DC1; a request still queued
behind others lent nothing). Since SIO4 a read, or a write inside the size, is `vmo_read` or `vmo_write` on the file's pager VMO. A page that is there
costs no wait at all. A page that is not makes the kernel ask the pager and wait: `fsd` is the one thread that will answer, and the kernel does not
know it is, so it lends nothing. Faults on mapped files have waited like this since before SIO4 (T316).

**Priorities today (read in the code, not measured).** A process's first thread starts at 10, or the job's maximum if lower
(`ksys/src/thread.rs`, `start_register`; `init` itself: `kernel/src/user/loader.rs`), and a new thread inherits its creator's. No server calls
`thread_set_sched`: `fsd`, `blkd`, `memd` and an ordinary client all run at 10. `launcher` lets a program raise its own threads as far as 20
(`PROGRAM_MAX_PRIO`). The C library has no call for it (`setpriority` is declared in `sys/resource.h` and not implemented; no `nice`, no
`pthread_setschedparam`), so today only a program that makes the system call itself, or a root job's thread, is above the default. So with every thread at its default there is no inversion. It appears when a client has raised itself to 11..20 (or runs higher
from a root job) and other threads between 10 and that priority keep the harts busy: they run ahead of `fsd` while the client waits for it.

**Which?**

1. **A kernel donation to the pager.** The pager (or its VMO) names a thread, and a fault or copy that waits lends that thread its priority. It meets
   rule 3 as written. Cost: a new ABI way to name the thread (a spec change), a donation edge for a waiter that is not in a call (the graph, its
   cycle check and its teardown, in DC1's code), on the fault path. A wait on the block device behind `fsd` is lent on only where `fsd` calls
   `blkd`; its ring requests lend nothing (OD380).
2. **A priority ceiling, no kernel change.** `fsd` and `blkd` set themselves above what their clients may reach: at least 21, in the normal band
   (at most 31). Both are needed, because requests `fsd` sends `blkd` by the ring lend nothing. For launched programs, capped at 20, this removes
   the inversion on the CPU: no program's thread can keep `fsd` or `blkd` off a hart. It does not cover a client above the ceiling (a root job's
   thread, or one in the real-time band), and it does not reorder `fsd`'s queue: one thread serves requests one at a time, so a high client still
   waits for the request under way and those before its own, as it does today. Cost: low-priority clients' reads are served at the ceiling, so a
   program at 10 that reads heavily runs `fsd` and `blkd` ahead of another program's threads at 11..20, with no budget to stop it (the inversion turned
   round). Rule 3 says the one known thread *inherits*: the owner would have to narrow it to accept a fixed priority. `memd` asks nothing of `fsd`'s
   read path and is left where it is. Not tried: that the jobs `fsd` and `blkd` start in allow 21 is expected (they are root services) and unchecked.
3. **Accept it and narrow rule 3** to say that a wait for a pager lends nothing. Cost: none to build. A raised client's miss can wait as long as
   threads between 10 and its priority run.
4. **Keep the protocol path for callers that need the donation** (`libc` uses `READ` and `WRITE` for a thread above the default priority). Cost:
   `libc` must know the thread's priority (a call, or a word kept from `thread_set_sched` that another thread or a donation can make stale), those
   callers pay a message per read, and their faults on mapped files still lend nothing.
