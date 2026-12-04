---
id: SIO5
kind: slice
title: "server-io 5: netd and netcore driven by readiness: a ready queue from the port's keys, timer indices, endpoint maps (T330, T332)"
area: net
horizon: long
complexity: M
change_risk: M
epic: server-io
blocked_by: [SIO4]
refs: [SIO0, OD280, T330, T332, T67, NET-DESIGN, docs/prompts/sync-scale.md]
---

**What.** T330's and T332's proper fixes, as written in those items, plus readiness.
- **A ready queue.** netd's port keys say which stream is ready (today they only set `self.more`, netd.rs about line 1815). Keep a
  ready queue of stream ids, filled from the keys, and pump only those.
- **No speculative work.** No round-robin over every stream, no zero-filled 16 KiB stack buffers per idle visit, no collection of
  every id per pass.
- **Indices.**
  - `stream_retry_deadline` becomes a timer index.
  - `refresh_accept_gates` runs only when accounts or accepts changed.
  - `netcore`'s TCP gets a timer index and an orphan set (T330).
  - UDP and echo endpoints get maps (T332).
- **No idle poll.** The 10 ms safety poll (`POLL_TICKS`) goes. netd sleeps until its next timer or an event.

**Acceptance, written first.**
- netcore host tests: the timer index and endpoint maps against the scans, kept as test oracles.
- Suite `idle_netd_does_not_wake`: with 100 idle connections, netd's wake count over a stretch with no traffic is zero apart from
  the TCP timers that are due. Read from a netd counter.
- A cost row: per-packet work in netd does not grow from 16 to 256 idle connections (counted operations, netd's own counter).
- The network suites, the httpd and fetch tests and the lossy-relay tests stay green.

**Review.** Default. **PR.** One PR into `epic/server-io`. Close T330 and T332 with the epic.
