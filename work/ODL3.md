---
id: ODL3
kind: slice
title: "obj0-delete 3: the allow-list audited and pruned; the whole-system check on the census (IPF4 folded in); the cost-growth rows; scaling recorded"
area: testing
horizon: long
complexity: M
change_risk: L
epic: obj0-delete
blocked_by: [ODL2]
refs: [ODL0, IPF4, OSP7, OD312, OD326, OD328, OD329, OD330, LA7, T192, docs/records/notes/2026-12-08-lock-census.md]
---

**What.** The closing check of the program, as IPF4 meant it, on the census that LA1 and LA2 built rather than a separate matrix.
- **The allow-list audit.** Every row of `docs/reference/LOCK-ALLOW.md` names in `Allowed by` exception 1, 2, 3 or 4 of SCHED-SMP-SPEC's amendment of
  2026-12-06 (e), or an OD. No row says `to go:`. A row that an epic was meant to remove and did not fails this ticket: stop and file a
  `kind: decision` item naming the epic, do not relabel it.
- **Pruning.** The rows the gate's census never shows (LA7 2.4: the 19 written from the checkpoint list or from reading and never seen, and any
  others the last three gate runs never show) are removed **unless** the code can reach them (a creating call's `SLOTGROW`, `SLOTLIST` and
  `COLLECTOR` rows are kept by design, OD328). For each removed row the PR says which run showed it absent.
- **`lock_census.py check` gains `--strict`**, used by the epic gate: a covered class with a row whose label is `to go:` fails, so a new
  `to go:` row cannot be added after the program ends.
- **The cost-growth rows (OSP7).** The T192 harness gains `call_with_objects_elsewhere`: a `channel_call` round trip costs the same with 16 and
  4,096 live objects and 64 other processes.
- **Scaling recorded, not gated.** The epic gate's `pair_scaling_*` numbers go in `bench/scaling.tsv` in the closing commit.

**The design.** No lock changes.

**Acceptance, written first.** `lock_census.py --self-test` cases for `--strict` (a `to go:` row fails, an exception row passes). Mutation
check, run once by hand and named in the PR: putting `PALLOC` back on a user page fault, or a take of a one-instance class in `channel_call`,
fails the epic gate's census.

**Review.** **Fable**, in this PR. **PR.** One PR into `epic/obj0-delete`.
