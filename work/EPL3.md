---
id: EPL3
kind: slice
title: "epoll 3: EPOLLET over the kernel's EDGE bindings"
area: libc
horizon: long
complexity: L
change_risk: L
epic: epoll
blocked_by: [EPL2, WOB0]
refs: [EPL0, OD277, OD280, WOB3, docs/prompts/sync-scale.md]
---

**What.** `EPOLLET` binds with the kernel's EDGE flag (WOB3; W-SPEC amendment of 2026-12-04 item 3), and `EPOLLET | EPOLLONESHOT`
with EDGE and ONESHOT. The EINVAL from EPL1 goes.

**Acceptance, written first.** `ctest epoll` gains:
- two writes before a wait give one report;
- a third write after the report gives another, though the pipe never emptied (Linux's behaviour; a transition-only edge would
  miss it);
- a reader that drains to EAGAIN then waits again gets the next write.

The transcript is the host's.

**Review.** Default. **PR.** One PR into `epic/epoll`.
