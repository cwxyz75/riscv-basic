---
id: OQ4
kind: slice
title: "libc moves to rights-in-socket: unix.rs, unixrights.rs, socket.rs, fd.rs, `fdbundle` version, the hello wire version, peek with duplicates; `scm.c` tightened and run on a Linux host"
area: libc
horizon: long
epic: sockets
blocked_by: [OQ2, OQ3]
refs: [OD464, OD465, OD466, D32, SKT8]
---

The design, the acceptance checks written first, the models and negative controls, the migration order and the risks are in `docs/records/onequeue-plan-2026-12-26.md`; read it first, and its header (the owner's answers of 2026-12-26 override the plan: peek returns duplicates through `channel_read` DUP, one ABI bump 41.0 for the epic). plan OQ4; one PR because the wire formats move together; needs a Linux host or container for scm.expected; checkpoint smoke after it.

Rules as for every ticket (`docs/prompts/engineer.md`, `CONCURRENCY.md`): the acceptance check first; no stand-ins or deferrals; the epic gate is the check; reviews as the table says.
