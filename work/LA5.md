---
id: LA5
kind: slice
title: "lock-audit: Inventory: memory under OBJ0 (the VMO and mapping calls, pagers, swap, room waits, the slow fault path, the copy-on-write sync)"
area: kernel
horizon: near
complexity: M
change_risk: L
refs: [LA0, OD326, Q-OBJ0, docs/prompts/lock-audit.md]
---

**What.** One of the four inventories of the state under `OBJ0` (OD326 (2)). The record's five sections, its rules and its form are
in LA0 ("What every inventory contains"); read it first. Documentation only: a PR straight to `main`, no epic, no boot and no test.
The record describes and proposes; it chooses nothing.

**Scope.**
- **The calls** LA0's table gives LA5.
- **The fault paths**: every way `page_fault_quiet` hands a fault to the full path (`user/trap.rs`), and what the full path does
  under `OBJ0`; the copy-on-write log's sync (`calls::cow_sync`).
- **The state**: the pagers' wait table (waits by pager id, the woken list), the swap areas, the room waits, the walkers of a
  SNAPSHOT's fence (`user/fence.rs`).
- Section 4 must list, for each section, the memory locks it takes inside `OBJ0` (`AS`, `VMO`, `VMOSTORE`, `JOBS`, `FRAME`,
  `PALLOC`): `ledger-scale` and `mem-locks` change those, so the fix plan needs to see both sides.

Record: a Markdown file in `docs/records/notes/` named for its date and `obj0-inventory-memory`.

**Acceptance.** Every `OBJ0` site in scope is in section 1 (check with `grep` of the entry points LA0 lists, over the files in
scope, and say in the record how many there are and that they all appear; after LA1 the same list is `scripts/lock_census.py sites
--list`). Every field a listed section touches is in section 2. `make docs-check` green.

**Review.** None; the owner reads it with the fix plan. **PR.** One PR to `main`.
