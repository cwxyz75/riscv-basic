---
id: OSP3
kind: slice
title: "obj-split 3: handle tables under HT; handle lookups under an epoch with no lock; slots and table chunks retired by epoch"
area: security
horizon: long
complexity: H
change_risk: H
epic: obj-split
blocked_by: [OSP2]
refs: [OSP0, OD276, T70, SW1, T239, T309, SCHED-SMP-SPEC, docs/prompts/sync-scale.md]
---

**What.** T70's PR 3, with OD276's lookups.
- **Inserts and removals under `HT`.** A process's handle table is changed only under its `HT`: insert, close, replace,
  duplicate's insert, transfer in and out, drain at teardown, `process_clone_handles`.
- **Lookups take no lock.** A lookup runs inside an epoch read section: read the entry (slot, generation, rights), read the object
  slot's generation, and use the object while pinned. The object cannot be reclaimed while the hart is pinned.
- **What is retired.** A removed object is retired through the epoch (OSP2) and its slot reused only after reclamation. The same
  goes for a table chunk freed when a table shrinks or dies.
- **Generations.** A stale or reused handle value still fails BAD_HANDLE (the generation is checked as today; CNT1's retirement at
  the last generation stays).
- **SW1.** Every new handle still shades its object. `HandleTable::insert` takes the registry's mark under `HT` plus an atomic
  mark bit; a handle moved out of a message keeps its object reachable in flight (T70 hazard 3).
- **The debug guard.** The T239 guard (one live `&mut UserState`) is replaced by one guard per domain.
  - T309 (intermittent: two live `&mut UserState` in `smp_churn_stress`) is about the old guard. The engineer re-reads T309 and,
    if the new structure makes its shape impossible, says so in the PR.
  - T309 stays open: it closes only on a named cause (TESTING rule 11).
- **Order.** `HT` before `OBJ`, never under it (SCHED-SMP-SPEC (b)). Calls that read a message's handles drop the channel's lock
  before taking the reader's `HT`. T70 section 5 hazards 2 to 5 are the checklist.

**Acceptance, written first.**
- `kcore/tests/handle_model.rs`'s reference model driven from two threads under shuttle: close racing lookup of the same handle
  never yields a reclaimed object or a handle with more rights.
- `sweep_slices.rs` extended with a concurrent insert under `HT`. Negative control: no shade.
- Suite `a_handle_closed_by_a_sibling_mid_call_is_bad_handle` at 2 and 4 harts.
- Suite `handle_lookups_take_no_lock`: `handle_duplicate` of a handle takes `HT` once (the insert) and no `OBJ0`. Uses KSC1's
  counters.
- INVARIANTS: the handle rows (unforgeability, rights monotonicity), SW1, K1, and the lock order.

**Review.** **Fable** (kernel/security slice: handle unforgeability), in this PR. **Smoke checkpoint** after it merges
(`gh workflow run ci.yml --ref epic/obj-split`). **PR.** One PR into `epic/obj-split`.
