---
id: ASF1
kind: slice
title: "as-scale-2 1: the walker's step budget: MapperWalk::next does bounded work per hold (KW1)"
area: kernel
horizon: near
complexity: M
change_risk: M
epic: as-scale-2
refs: [ASF0, OD281, OD289, KW1, ML1, TLB2, T335]
---

**What.** OD281 states that one `kcore::mapwalk::MapperWalk::next` can scan the whole family's slot table (up to 65,535 slots, plus up to 65
parent links per mapped node) under one hold, when the subtree below the walked VMO has more than 64 nodes or is deeper than 8 links. That breaks
KW1 (KERNEL-V1-SPEC's amendment of 2026-12-03: bounded work between preemption points, by a kernel constant, not by the size of a structure).
Give `next` a work budget per call (a kernel constant): it returns a visit, "not yet" (the budget is spent; the cursor is kept; the caller lets
go, passes a switch point and calls again), or done. Every caller (the decommit's part B, reclaim aging, swap-out, the SNAPSHOT / supply /
writeback walks of `ksys::walks`, the copy-on-write sync of ASC4) handles "not yet" as a section boundary. Where a caller's section cannot end
there (a fault path, INVARIANTS X7), say how it stays bounded instead, or move the walk off that path.

**Acceptance, written first.**
- `kcore/tests/cow_rmap_model.rs`: every walk run with a tiny budget (1 and 2) still visits every owner whose window meets the range, with ML1
  after every step; a negative control (the budget ignored) is caught by a step-count assertion.
- A host cost test: with a family of 65,535 nodes, no single `next` call does more than the budget's work (counted), and the whole walk stays
  O(mappings + nodes scanned once).
- The existing decommit, reclaim, swap and walk tests stay green (CI).

**Review.** Fable. **PR.** One PR into `epic/as-scale-2`.
