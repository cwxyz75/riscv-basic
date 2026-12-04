---
id: ASC4
kind: slice
title: "as-scale 4: the copy-on-write sync by the thread that logged it; no global COPY_PENDING (T335 slice E)"
area: kernel
horizon: near
complexity: H
change_risk: H
epic: as-scale
blocked_by: [ASC3]
refs: [T335, OD275, COW1, TLB2, AS2, KT9, SCHED-SMP-SPEC, docs/prompts/sync-scale.md]
---

**What.** T335 section 3 (5) and section 5 row E.
- Copy-log entries carry the `Tid` that logged them. A thread keeps a set of up to four families it logged into, and a pending
  flag.
- At the tail of its call or fault, the thread syncs its own entries only, by node-major walks (ASC1). A killed thread syncs on its
  way out.
- Delete `COPY_PENDING`, the store's copy list, `invalidate_copies_by`'s every-space loop, `cow_sync_held`'s take-all, and the
  `cow_sync` calls inside `proc_call` and `map_info_call`.
- The quiet fault and quiet futex paths read the thread's own flag.
- **The engineer verifies before coding** (T335 section 7) that a merge never renames a node a pending entry names, or makes the
  merge rewrite the family's pending entries in the same locked section. The model covers it.

**Acceptance, written first.**
- T335 section 4 check 2 complete (`kcore/tests/cow_rmap_model.rs`), with the negative controls a logger taking another's entries
  and a merge that leaves a pending entry naming a gone node.
- Check 3 (`kcore/tests/cow_sync_concurrency.rs`, loom and shuttle), with its negative control.
- The AS2 control (the T335 section "The AS2 control").
- All of these are written before the kernel change and watched failing against a stub.

**Review.** **Fable**, in this PR. **Smoke checkpoint** after it merges into the epic
(`gh workflow run ci.yml --ref epic/as-scale`): the epic's only hand-started smoke. **PR.** One PR into `epic/as-scale`.
