---
id: SIO0
kind: slice
title: "The server-io epic (umbrella): rt::ring, pipelined back-end calls, block I/O by ring, clients reading files through the file's VMO, netd driven by readiness"
area: ipc
horizon: long
complexity: H
change_risk: M
epic: server-io
refs: [OD275, OD278, OD280, T330, T332, T67, T331, FS-SPEC, S4-SPEC, NET-DESIGN, docs/prompts/sync-scale.md]
---

**Purpose.** The third userspace epic (OD278 D4, OD280 D7 and D8; read `docs/prompts/sync-scale.md`). The servers are single-threaded
(kept, OD280) but they block on their back ends. Today:
- fsd's block client does one 4 KiB block per request, with three system calls and an 8 KiB allocation, so one client's cache
  miss stalls every other client;
- fsd supplies pages to its pagers at four system calls per page;
- file data goes through channels in 16 KiB pieces with about four copies;
- netd pumps connections round-robin on a 10 ms poll.

This epic gives servers a shared-memory ring for bulk traffic (`rt::ring`), pipelined back-end calls, block I/O by ring, file data
through the file's own VMO, and a readiness-driven netd.

It may start at once, beside the kernel epics. SIO4 waits for `libc-scale` (it uses LSC2's open-file objects). When `ipc-fast` has
landed, IPF3 makes the rings' futex doorbells cheaper with no change here.

## The children, in order

| # | Item | What | Size (lines of diff) | Review | Blocked by |
|---|---|---|---|---|---|
| 1 | SIO1 | `rt::ring`: a shared-VMO ring with a futex or port-packet doorbell; netd and netdrv on it | 700-1100 | default | none |
| 2 | SIO2 | A pipelined client in `rt` (outstanding requests by transaction id); fsd's and netd's back-end calls use it | 600-1000 | default | SIO1 |
| 3 | SIO3 | Block I/O by ring with multi-sector requests; fsd serves misses without blocking other clients; multi-page pager supply | 900-1400 | default | SIO2 |
| 4 | SIO4 | File data through the file's pager VMO: `read` is `vmo_read`, a write inside the size is `vmo_write` | 900-1400 | **Fable** (rights) | SIO3, LSC0 |
| 5 | SIO5 | netd and netcore driven by readiness: a ready queue from the port's keys, timer indices, endpoint maps (T330, T332) | 700-1100 | default | SIO4 |

## How each is checked

| Item | Host | Suite or shell test | QEMU only |
|---|---|---|---|
| SIO1 | ring logic under loom (SPSC and MPSC) with negative controls | netd and netdrv suites | none |
| SIO2 | pipelined client against a fake server over in-memory channels | fs and net suites | none |
| SIO3 | blk protocol and fsd cache logic on the host (proto, doofs) | `a_cache_miss_does_not_stall_other_clients` | none |
| SIO4 | none new | `ctest files` transcript; SQLite with the host's answers; `a_read_only_open_cannot_write` | none |
| SIO5 | netcore timer and endpoint indices against scans | the network suites; `idle_netd_does_not_wake` | none |

## Done

Every child merged with its review, and the epic gate green. There is no checkpoint smoke. The manager closes the children, this item,
T330 and T332 (`work.py done T330 "built in SIO5" <PR>`, the same for T332).
