---
id: OSP1
kind: slice
title: "obj-split 1: pure refactor: one resolve, two-object operations in ObjId order, UserState grouped by lock domain, and a source check"
area: sched
horizon: long
complexity: M
change_risk: M
epic: obj-split
blocked_by: []
refs: [OSP0, OD276, T70, SCHED-SMP-SPEC, docs/prompts/sync-scale.md]
---

**What.** T70's plan, section 3, PR 1, with no change of behaviour.
- **One resolve.** One `resolve(table, handle, kind, rights) -> ObjRef` in `kcore::ipc`. The `*_of` family (`vmo_of`, `job_of`,
  `process_of`, ...) and every direct `handles.get(h)` site go through it. T70 section 1 lists 12 sites; re-grep.
- **Order by `ObjId`.** Every operation on two objects names them in `ObjId` order in its `kcore` signature (`channel_write_from`,
  `port_bind_flags_in`, the pair operations).
- **Group by domain.** `UserState`'s fields are grouped behind accessors into the domains of SCHED-SMP-SPEC amendment (b):
  - the slot allocator and koids (per-hart caches and an atomic after OSP5, OD316);
  - handle tables (`HT`);
  - per object (`OBJ`, `PORTQ`);
  - timers (`TIMERQ`);
  - process table.

  Each accessor's doc comment names its future lock.

**Acceptance, written first.**
- A source check in `scripts/check_docs.py` (with a self-test that plants a violation): no `handles.get(`, `Registry::get` or
  `get_mut` outside `kcore::ipc` and `kcore::object`. It fails today on the direct sites.
- Existing `ipc_model.rs`, `handle_model.rs`, `observer_model.rs` and `ksys/tests` unchanged and green (CI).

**Review.** Default. **PR.** One PR into `epic/obj-split`.
