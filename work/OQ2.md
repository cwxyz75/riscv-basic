---
id: OQ2
kind: slice
title: "The kernel carries rights in a socket: `socket_create` RIGHTS, `socket_writev` with a handle, `socket_readv` RIGHTS and the bound, peek with duplicate, `channel_read` PEEK|DUP, hot gates, the collector, the SOCKET topic, kfuzz, SYSCALLS, INVARIANTS"
area: kernel
horizon: long
epic: sockets
blocked_by: [OQ1]
refs: [OD464, OD465, OD466, D32, SKT8]
---

The design, the acceptance checks written first, the models and negative controls, the migration order and the risks are in `docs/records/onequeue-plan-2026-12-26.md`; read it first, and its header (the owner's answers of 2026-12-26 override the plan: peek returns duplicates through `channel_read` DUP, one ABI bump 41.0 for the epic). Fable review and the lock census; plan sections 2.2 to 2.6 and the acceptance checks of OQ2; OD466 (2): peek duplicates and `channel_read` DUP.

Rules as for every ticket (`docs/prompts/engineer.md`, `CONCURRENCY.md`): the acceptance check first; no stand-ins or deferrals; the epic gate is the check; reviews as the table says.
