---
id: LA6
kind: slice
title: "lock-audit: Inventory: lifecycle, threads, futexes and the trap paths under OBJ0"
area: sched
horizon: near
complexity: M
change_risk: L
refs: [LA0, OD326, Q-OBJ0, docs/prompts/lock-audit.md]
---

**What.** One of the four inventories of the state under `OBJ0` (OD326 (2)). The record's five sections, its rules and its form are
in LA0 ("What every inventory contains"); read it first. Documentation only: a PR straight to `main`, no epic, no boot and no test.
The record describes and proposes; it chooses nothing.

**Scope.**
- **The calls** LA0's table gives LA6, including `futex_wait`'s full path (shared futexes, a non-quiet return) and the quiet
  path's rare `OBJ0` take (a requeued sleeper's interrupt report, `quiet_sleep`).
- **The state**: the user thread records (`UserState::threads`: suspend counts, pending register writes, interrupt flags,
  `parked`, the exception state), the process records' bodies, the starts, the deferred teardowns and their threads, the
  CPU-clock timer list (`TimerSet::cpu`, `user/timers.rs`), the exception channels.
- **The trap paths' rare ways**: the slow return (`activate_current_slow`: a mark, a pending register write), a thread's first FP
  save with no claim (`fp.rs`), a CPU-clock timer's expiry and the timers' migration (`user/timers.rs`), the kill and stop checks
  (`waits.rs`'s `killed_now`, `lifecycle::take_interrupt`), `thread.rs`'s `bkl::reacquire` and `bkl::ensure` and `smp.rs`'s takes.
- The user thread records go to the `thread-tables` epic (OD326 (7)): section 5 proposes their home in the per-thread record
  TTB1 builds, and says what TTB1 must add to take them.

Record: a Markdown file in `docs/records/notes/` named for its date and `obj0-inventory-lifecycle`.

**Acceptance.** Every `OBJ0` site in scope is in section 1 (check with `grep` of the entry points LA0 lists, over the files in
scope, and say in the record how many there are and that they all appear; after LA1 the same list is `scripts/lock_census.py sites
--list`). Every field a listed section touches is in section 2. `make docs-check` green.

**Review.** None; the owner reads it with the fix plan. **PR.** One PR to `main`.
