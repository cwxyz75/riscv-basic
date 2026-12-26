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

**Changed by OD467 (owner, 2026-12-26; audit `docs/records/split-conduits-audit-2026-12-26.md`, findings 1 and 2, report 2.3):** (a) the parked message in the record's channel carries `{version, body}` together with the handles, so no reader pairs one version's body with another's handles; state the commit and repair order (a committer that dies mid-commit leaves a reader without the claim the older consistent record until the next claim) and test a holder killed mid-commit; (b) `unixd` flips the change bit on the record channel `R` itself at a commit, and `bind`'s `BOUND` likewise, so a holder killed between its commit and the flip cannot leave other processes' polls asleep on a change that happened (the flags event no longer carries `CHANGED_*` for unixd state). Review: **Fable** (raised from Opus).
