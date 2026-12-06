---
id: OSP2
kind: slice
title: "obj-split 2: klock: epoch-based reclamation, and the classes HT, OBJ instances, PORTQ, TIMERQ, the slot table's growth lock and the collector's lock, with models"
area: sched
horizon: long
complexity: H
change_risk: H
epic: obj-split
blocked_by: [OSP1]
refs: [OSP0, OD276, OD312, OD316, SCHED-SMP-SPEC, C1, C5, X3, X7, docs/prompts/sync-scale.md]
---

**What.** SCHED-SMP-SPEC amendment of 2026-12-04 (b), its table and "Lookups take no lock". Nothing in the kernel uses this yet.

**The epoch module.** `klock::epoch` (`klock` is the audited atomics layer of C5: record the new atomics in `check_docs.py`'s
allow-list with their reason).
- **Participants.** One participant per hart (the count from KSC5's sizing).
- **`pin()`** returns a guard, nests, requires preemption to be disabled (assert), stores the global epoch in the hart's record and
  makes a full fence. **Unpin** on drop.
- **`retire(item, epoch)`** puts a retired slot index, table chunk or object record on a per-hart bag tagged with the epoch.
- **`advance()`** moves the global epoch when every pinned participant has seen the current one. A bag is reclaimed two epochs later.
- **Reclaiming** gives slots back to the registry's free list and chunks back to the allocator. It runs from the hart's own safe
  points (the idle loop, `heap::service`) with no lock held, and never allocates.
- **Bounded memory.** A hart that holds a bag past a bound triggers an advance attempt. Pinned sections are short by KW1, so the
  bound holds; say why in INVARIANTS.

**The held-lock checker** treats a pin like a held lock for one rule: no `irq::window()`, `schedule()` or `bkl::release_all`
inside a pin. It panics in every build, as the order checker does.

**The new classes** with their instances and two-at-once rules, as the amendment's table. The order checker admits two `HT`
ascending by process id, two `OBJ` ascending by `ObjId`, and refuses `HT` under `OBJ`.

**Acceptance, written first.**
- `klock/tests/epoch_concurrency.rs` (loom and shuttle): a reader that pinned before a retire never sees the item reclaimed while
  pinned; a reader pinned after can never reach a retired item (the model removes it from the "table" first). Negative controls,
  each must fail:
  - reclaim one epoch after retire, not two;
  - pin without the fence;
  - a participant ignored by `advance`.
- `klock/tests/order.rs`: the new pairs, the two-at-once rules and their refusals, and a switch point inside a pin panics.
- A host test that `advance` makes progress with all harts unpinned, and with one hart pinned for ever the bags stop at the bound
  (and the test sees the bound reported).

**Review.** **Fable** (lock order, memory reclamation), in this PR. **PR.** One PR into `epic/obj-split`.

**2026-12-06 (OD316).** No `OBJ0` class is built. The classes are `HT`, `OBJ` per instance, `PORTQ`, `TIMERQ`, a growth lock for the object slot table (one take per chunk), and the collector's own lock (taken by the collector thread, and by a creating call only when it is short of room). Until OSP5 and OSP7, the old global `OBJ` stays as instance 0, which the order checker treats as first in the order.
