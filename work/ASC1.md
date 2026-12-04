---
id: ASC1
kind: slice
title: "as-scale 1: the node-major MapperWalk, and the decommit, reclaim aging and swap-out on it (T335 slice A)"
area: kernel
horizon: near
complexity: M
change_risk: M
epic: as-scale
refs: [T335, OD275, ML1, KW1, TLB2, SCHED-SMP-SPEC, docs/prompts/sync-scale.md]
---

**What.** T335 section 3 (3), "New: one walker for all of them", and section 5 row A. Factor the three owner-major walks over a VMO's
list of mappings (the decommit's part B in `ksys/src/proc.rs`, reclaim aging in `ksys/src/reclaim.rs`, swap-out in `ksys/src/swap.rs`)
into one pure, node-major `MapperWalk { vmo, first, pages, cursor, bound }` in `kcore`, with `next(&Vmos) -> Option<owner>` and the
per-owner apply as a closure. Delete the three copies and `next_mapper`'s per-step descent over descendants. Behaviour is unchanged:
each step holds one owner's `AS`, then the family, applies, shoots down by that space's `ran_on` read after the change (TLB2), lets
go, and passes a switch point.

**Acceptance, written first.**
- `kcore/tests/cow_rmap_model.rs`, the walker part of T335 section 4 check 2: random families and spaces against a reference that
  visits every owner of every node. Every owner whose window meets the range is visited at least once; ML1 (`audit_maps`) holds
  after every step.
- The negative controls of check 2 that concern the walker each fail: the bound read before the change; stopping at the first
  owner; owner-major walking that skips a second node.
- Cost: a PRIVATE parent with many mapped children walks in O(mappings), not O(descendants x owners). Checked in the model by
  counting steps.
- The existing decommit, reclaim and swap tests stay green (CI).

**Review.** Default. **PR.** One PR into `epic/as-scale`.
