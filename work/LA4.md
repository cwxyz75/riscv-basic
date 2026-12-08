---
id: LA4
kind: slice
title: "lock-audit: Inventory: devices under OBJ0 and AIA (interrupt objects, the route table, vector notices, IOMMU domains)"
area: drivers
horizon: near
complexity: M
change_risk: L
refs: [LA0, OD326, Q-OBJ0, docs/prompts/lock-audit.md]
---

**What.** One of the four inventories of the state under `OBJ0` (OD326 (2)). The record's five sections, its rules and its form are
in LA0 ("What every inventory contains"); read it first. Documentation only: a PR straight to `main`, no epic, no boot and no test.
The record describes and proposes; it chooses nothing.

**Scope.**
- **The calls** LA0's table gives LA4.
- **The interrupt paths**: a device interrupt (`aia.rs`'s dispatch, a kernel-owned source's handler under `in_trap_uncharged`),
  an MSI vector's notice (`iommu::vector_notice`), `interrupt_ack`.
- **`AIA`** (the route table): every take, the paths that make it, how often (per interrupt, per route change), and what a route
  change must not race with. Section 5's candidates must include a lock-free read of the routes (an epoch, or a per-hart copy) with
  the writer's lock taken only by route changes: Linux's IMSIC, x86 and FreeBSD read routes with no lock.
- **`IOMMU`** (one instance): every take and its path. Say which happen per DMA buffer (`iodomain_map` and `unmap`, if drivers map
  per request: read the drivers in `init/src/bin` and `drivers/` to see) and which per domain or per fault.

Record: a Markdown file in `docs/records/notes/` named for its date and `obj0-inventory-devices`.

**Acceptance.** Every `OBJ0` site in scope is in section 1 (check with `grep` of the entry points LA0 lists, over the files in
scope, and say in the record how many there are and that they all appear; after LA1 the same list is `scripts/lock_census.py sites
--list`). Every field a listed section touches is in section 2. `make docs-check` green.

**Review.** None; the owner reads it with the fix plan. **PR.** One PR to `main`.
