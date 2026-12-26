---
id: SC1
kind: slice
title: "`Abort` and `SetOption` of a stream's endpoint become calls with an answer; `setsockopt` returns the stack's status; netd's drain of the endpoint channel before it chooses FIN or RST is deleted"
area: net
horizon: long
epic: sockets
blocked_by: [OQ5]
refs: [OD467, OD464]
---

Design, acceptance checks and draft amendment text: `docs/records/split-conduits-audit-2026-12-26.md` (read it first); the owner's answers are OD467. audit finding SC1 (candidate 1): `rt/src/net.rs:1151-1158`, `libc/src/socket.rs:752, 1758`, `daemons/src/bin/netd.rs:2424-2439`. Needs an S9-SPEC amendment (draft in the audit), applied by the manager when this ticket starts. Review: Opus.

Rules as for every ticket (`docs/prompts/engineer.md`, `CONCURRENCY.md`): acceptance check first; no stand-ins or deferrals; the epic gate is the check.
