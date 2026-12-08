---
id: LA7
kind: slice
title: "lock-audit 7: the census record: the measured lock matrix, every class with one instance judged, the existing epics checked against it"
area: sched
horizon: long
complexity: M
change_risk: L
blocked_by: [LA2]
refs: [LA0, LA1, LA2, OD326, OD312, LGS0, MLK0, TTB0, IPF0, docs/prompts/lock-audit.md]
---

**What.** OD326 (2). Written after `epic/lock-audit` has landed on `main`, from its epic gate's census artifacts. Documentation only: a
PR straight to `main`.

Record a Markdown file in `docs/records/notes/` named for its date and `lock-census`:
1. **The matrix.** `scripts/lock_census.py merge` over every smoke job's census: for each path, its entries, and for each class its
   takes outside refills and in refills, **per entry** (takes divided by entries). Sorted by path frequency (entries), so the top of
   the table is the steady state. The commit and the run it came from.
2. **Every class with one instance or a fixed handful** (LA2's list): the paths that take it, how often per entry, and a verdict:
   - **stays**, under exception 1 to 4 of SCHED-SMP-SPEC amendment 2026-12-06 (e), with the OD that says so (write a new OD row in
     `docs/records/decisions.md` for any that has none); or
   - **goes**, with the item that removes it.
   A class on a hot path that the rule's exceptions do not cover and that no item removes is a finding: write it here and file a
   `kind: decision` item for the owner (no ticket of your own design: OD326 (5)).
3. **The existing epics checked.** For each of `ledger-scale` (LGS1-3), `mem-locks` (MLK1-4), `thread-tables` (TTB1-2) and
   `ipc-fast` (IPF1-4): the census rows its tickets say they remove, and any row of its classes that no ticket of it names. A gap is
   listed with the ticket it belongs to; the fix plan revises that ticket.
4. **The `OBJ0` rows** grouped by the inventory that owns their path (LA0's table), with the takes per entry, so the fix plan
   orders its work by measured cost. Cross-check with LA3 to LA6: a path an inventory calls rare that the census shows as frequent
   (or the reverse) is noted.

**Acceptance.** Every covered class of LA2's list appears in section 2 with a verdict; every `OBJ0` row of the list appears in
section 4; `make docs-check` green.

**Review.** None; the owner reads it with the fix plan. **PR.** One PR to `main`.
