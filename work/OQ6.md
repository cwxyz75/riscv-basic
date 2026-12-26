---
id: OQ6
kind: slice
title: "The kernel deletions: PARTIAL, the token, PREFIX_FREE, part_busy, `UPTO`, the side-channel wire, their models, controls and tests; the epic's ABI is 41.0"
area: kernel
horizon: long
epic: sockets
blocked_by: [OQ4]
refs: [OD464, OD465, OD466, D32, SKT8]
---

The design, the acceptance checks written first, the models and negative controls, the migration order and the risks are in `docs/records/onequeue-plan-2026-12-26.md`; read it first, and its header (the owner's answers of 2026-12-26 override the plan: peek returns duplicates through `channel_read` DUP, one ABI bump 41.0 for the epic). Fable review and the census; plan section 3; lists that name deleted things (REQUIRED, Makefile control lists) change with them.

Rules as for every ticket (`docs/prompts/engineer.md`, `CONCURRENCY.md`): the acceptance check first; no stand-ins or deferrals; the epic gate is the check; reviews as the table says.
