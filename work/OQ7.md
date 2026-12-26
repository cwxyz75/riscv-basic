---
id: OQ7
kind: slice
title: "`unixd`'s record holds no handles: they are parked in the record channel and read with `channel_read` PEEK|DUP; the cycle through `unixd` is fixed"
area: libc
horizon: long
epic: sockets
blocked_by: [OQ4]
refs: [OD464, OD465, OD466, D32, SKT8]
---

The design, the acceptance checks written first, the models and negative controls, the migration order and the risks are in `docs/records/onequeue-plan-2026-12-26.md`; read it first, and its header (the owner's answers of 2026-12-26 override the plan: peek returns duplicates through `channel_read` DUP, one ABI bump 41.0 for the epic). plan 2.7 as changed by OD466 (2): no take-and-park; the acceptance test `a_shared_description_sent_into_its_own_queue_is_collected` must fail before the change.

Rules as for every ticket (`docs/prompts/engineer.md`, `CONCURRENCY.md`): the acceptance check first; no stand-ins or deferrals; the epic gate is the check; reviews as the table says.
