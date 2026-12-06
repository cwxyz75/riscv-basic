---
id: LGS2
kind: slice
title: "ledger-scale 2: the machine-wide state out of JOBS: the commit as a per-hart batched counter, the heap's accounts and headroom, swap slot maps, the pressure cell"
area: kernel
horizon: long
complexity: H
change_risk: H
epic: ledger-scale
blocked_by: [LGS1]
refs: [LGS0, OD313, OD216, OD223, OD225, OD227, OD236, OD308, T255, KERNEL-V1-SPEC, docs/prompts/sync-scale.md]
---

**What.** `Jobs` also holds what belongs to the machine, not to a job: the commit limit and charge, `kernel_frames`, the `own`
accounts (heap and I/O), the heap grant and float, the swap slot maps and the pressure cell. Move each out, keeping its rules:
- **The commit.** A per-hart batched counter (Linux's `percpu_counter` for `vm_committed_as`). A charge against the limit is exact
  near the limit: sum the per-hart parts when the cheap estimate is within the batch slack, as `__percpu_counter_compare` does.
  The class-N reserve and the headroom rules stay (OD223, OD227).
- **The heap's accounts and headroom.** `kcore::heapacct` and `kernel/src/heap.rs`'s `at_jobs` and `service` move onto the commit
  counter and atomics of their own. No heap path takes a ledger lock.
- **The swap slot maps.** Under the swap path's own lock; swap is background work and rule (2) of OD312.
- **The pressure cell.** Atomics; OD308's input rule is unchanged.

**Acceptance, written first.**
- A host model of the batched commit against an exact reference: no charge is admitted that the exact count would refuse, and
  every refusal of the exact count near the limit is a refusal here. Negative control: compare without summing near the limit.
- The heap-headroom and pressure host tests (`heapacct`, OD308's) pass on the new counter.
- The suite's pressure, swap, `memd` and heap tests stay green (CI and the checkpoint smoke after LGS3).

**Review.** **Fable**, in this PR. **PR.** One PR into `epic/ledger-scale`.
