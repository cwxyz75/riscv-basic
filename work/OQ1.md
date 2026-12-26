---
id: OQ1
kind: slice
title: "`RightsQ` (a fixed ring of 64 rights records) in `kcore::sockbuf`, the ABI constants and flags, the `rt` wrapper signatures"
area: kernel
horizon: long
epic: sockets
refs: [OD464, OD465, OD466, D32, SKT8]
---

The design, the acceptance checks written first, the models and negative controls, the migration order and the risks are in `docs/records/onequeue-plan-2026-12-26.md`; read it first, and its header (the owner's answers of 2026-12-26 override the plan: peek returns duplicates through `channel_read` DUP, one ABI bump 41.0 for the epic). one-queue plan section 2.2 to 2.4; additive: nothing uses it yet.

Rules as for every ticket (`docs/prompts/engineer.md`, `CONCURRENCY.md`): the acceptance check first; no stand-ins or deferrals; the epic gate is the check; reviews as the table says.
