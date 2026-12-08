---
id: LA3
kind: slice
title: "lock-audit: Inventory: the registry and handles under OBJ0 (the registry's lists, the kernel's handle table, the hot calls' fall-backs)"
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
- **The calls** LA0's table gives LA3, and the **fall-backs** of the hot calls to the full path (a last close handed over, a failed
  copy, a fall-back when the return is not quiet: `user/hot.rs`, `kcore::ipc::hot`).
- **The registry's lists** (`Kobjs` and `ksys`'s registry): the graveyard and its twin, the credits owed, the handle-gone log, the
  destroyed-peer logs (`closed`), the tracked lists of jobs and pressure objects, the observers' notify answer, and every call and
  background step that changes them (`user/kobjects.rs`, `user/collector.rs`, `user/wake.rs`'s `notify_held` and
  `cleanup_dead_held`).
- **The kernel's own handle table** and who uses it.
- **The collector's** takes of `OBJ0` (its own state is `COLLECTOR`'s; what it reaches under `OBJ0` is in scope).

Record: a Markdown file in `docs/records/notes/` named for its date and `obj0-inventory-registry`.

**Acceptance.** Every `OBJ0` site in scope is in section 1 (check with `grep` of the entry points LA0 lists, over the files in
scope, and say in the record how many there are and that they all appear; after LA1 the same list is `scripts/lock_census.py sites
--list`). Every field a listed section touches is in section 2. `make docs-check` green.

**Review.** None; the owner reads it with the fix plan. **PR.** One PR to `main`.
