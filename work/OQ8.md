---
id: OQ8
kind: slice
title: "TEST-TOOLS and TESTING rows, shard lists, the epic's ABI folded to 41.0, and the closing commit for the one-queue tickets"
area: testing
horizon: long
epic: sockets
blocked_by: [OQ5, OQ6, OQ7, SC1, SC3, SC4]
refs: [OD464, OD465, OD466, D32, SKT8]
---

The design, the acceptance checks written first, the models and negative controls, the migration order and the risks are in `docs/records/onequeue-plan-2026-12-26.md`; read it first, and its header (the owner's answers of 2026-12-26 override the plan: peek returns duplicates through `channel_read` DUP, one ABI bump 41.0 for the epic). manager.

Rules as for every ticket (`docs/prompts/engineer.md`, `CONCURRENCY.md`): the acceptance check first; no stand-ins or deferrals; the epic gate is the check; reviews as the table says.
