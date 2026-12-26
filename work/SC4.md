---
id: SC4
kind: slice
title: "A terminal read peeks, then reads up to the in-band end-of-file boundary; the process-local `PENDING` read-ahead is deleted, so the next program on the terminal sees the bytes"
area: libc
horizon: long
epic: sockets
blocked_by: [OQ4]
refs: [OD467, OD464]
---

Design, acceptance checks and draft amendment text: `docs/records/split-conduits-audit-2026-12-26.md` (read it first); the owner's answers are OD467. audit finding 4 (`libc/src/fd.rs:3260, 3346`); OD467. Review: Opus.

Rules as for every ticket (`docs/prompts/engineer.md`, `CONCURRENCY.md`): acceptance check first; no stand-ins or deferrals; the epic gate is the check.
