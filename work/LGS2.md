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
  counter and atomics of their own. No heap path takes a ledger lock. **And no account path takes `HEAP` (census G1):**
  `heap::at_section_end` and `at_section_end_unledgered` (`kernel/src/heap.rs:1091`, `:1108`), run at the end of every memory section
  whose promises moved (`kernel/src/vmofam.rs:764`, `:770`: about once per `vmo_create`, 1.06 per call in the census, through the heap
  grant OD228 charges), and `at_jobs` (`:1066`) and `rebalance` under every take of the ledger, take `HEAP` today for the account
  alone (`Heaps::acct`: the grant, the promised part, the ordinary headroom, the draws on the class-N reserve). The account leaves
  `HEAPS`: `HeapAccount` becomes atomics (`ordinary`, `promised`, `drawn`, `granted`), a slab's inline frame payment is a
  compare-and-swap that takes from `ordinary` and draws on the reserve when it is short, and `settle`'s hints are stored from the
  atomics. `HEAP` stays for the slabs and the runs (MLK4's caches refill and drain under it).
- **The swap slot maps.** One bitmap per swap area, a slot claimed and freed by compare-and-swap on its word (no lock). Not "the
  swap path's own lock": `swap_done` answers every page written or read (425,752 calls in the census's suite), so a single lock would
  be one instance on a steady-state path. The bitmap needs no lock of its own; obj0-memory's OMM1 later claims slots while it
  holds the area's pager object's `OBJ`, which comes before `JOBS`'s place, so nothing in this design conflicts with it.
- Suite `section_ends_take_no_heap` (G1): 1,000 `vmo_create` and `handle_close` pairs on two harts take no `HEAP` outside refills
  once MLK4 has also landed (until then the test asserts only that `at_section_end` and `at_jobs` took none: a kernel counter of
  their `HEAP` takes, zero).
- The `heapacct` host model runs the atomic account against the locked one: the same charges, credits and draws give the same
  totals; negative control: a plain load and store in place of the compare-and-swap loses a payment under loom.
- **The pressure cell.** Atomics; OD308's input rule is unchanged.

**Acceptance, written first.**
- A host model of the batched commit against an exact reference: no charge is admitted that the exact count would refuse, and
  every refusal of the exact count near the limit is a refusal here. Negative control: compare without summing near the limit.
- The heap-headroom and pressure host tests (`heapacct`, OD308's) pass on the new counter.
- The suite's pressure, swap, `memd` and heap tests stay green (CI and the checkpoint smoke after LGS3).
- Suite `section_ends_take_no_heap` (G1): 1,000 `vmo_create` and `handle_close` pairs on two harts take no `HEAP` outside refills
  once MLK4 has also landed (until then the test asserts only that `at_section_end` and `at_jobs` took none: a kernel counter of
  their `HEAP` takes, zero).
- The `heapacct` host model runs the atomic account against the locked one: the same charges, credits and draws give the same
  totals; negative control: a plain load and store in place of the compare-and-swap loses a payment under loom.

**Review.** **Fable**, in this PR. **PR.** One PR into `epic/ledger-scale`.
