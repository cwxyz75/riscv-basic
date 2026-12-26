---
id: SC3
kind: slice
title: "A kernel shut-read: `socket_shutdown(socket, how)` gains READ, which shuts the peer's write side in the kernel, plus one signal for 'this end's write side is shut'; libc's stream `SHUT_RD` uses it (one act, no event flag and no second write); the stack discards the bytes that arrive after a client's `SHUT_RD` and keeps the connection (BSD)"
area: kernel
horizon: long
epic: sockets
blocked_by: [OQ4, OQ6]
refs: [OD467, OD464]
---

Design, acceptance checks and draft amendment text: `docs/records/split-conduits-audit-2026-12-26.md` (read it first); the owner's answers are OD467. audit finding 3 (`libc/src/fd.rs:791-794`); OD467. Needs KERNEL-V1-SPEC and S9-SPEC amendments and a USER-VIEW-SPEC line (drafts in the audit), applied by the manager when this ticket starts; under the epic's single ABI bump (41.0). Review: **Fable** and the lock census.

Rules as for every ticket (`docs/prompts/engineer.md`, `CONCURRENCY.md`): acceptance check first; no stand-ins or deferrals; the epic gate is the check.
