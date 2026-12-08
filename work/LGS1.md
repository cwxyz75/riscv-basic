---
id: LGS1
kind: slice
title: "ledger-scale 1: the ledger model: hierarchical atomic counters, per-hart stock, drain before refusal, exact report (kcore, models first)"
area: kernel
horizon: long
complexity: H
change_risk: H
epic: ledger-scale
blocked_by: []
refs: [LGS0, OD313, J1, CNT1, docs/prompts/sync-scale.md]
---

**What.** OD313, as a pure `kcore` module beside `kcore::job`; nothing in the kernel calls it yet.

- **Counters.** Each job's usage of each resource is an atomic. A charge walks the ancestors, adding and checking each limit,
  and on a refusal takes back what it added (all or nothing). Limits are read atomically. A limit lowered below usage refuses
  further charges, as today.
- **Stock.** Each hart keeps a stock: a small array of cells (job, resource, amount). A charge the cell covers takes it from the
  cell. A miss charges a batch (the request plus the resource's batch) to the counters and keeps the remainder. Credits go back to
  the cell up to a cap, and the rest to the counters.
  - Stocked resources: IPC bytes, objects, kernel bytes, pages. Charged exactly (rare): processes, threads, jobs.
  - `processes` is never stocked and every charge and credit of it is `SeqCst`: LGS3's lock-free
NO_PROCESSES check reads it against the head's `np_shown` bit (a store-load pair on both sides). The job heads (JBO1, `kcore::jobhead`) are outside the
ledger and are not modelled; a record's slot index stays its `JobId` index, which keys its head.
  - The batch sizes and the cell count are the engineer's, recorded in an OD entry (Linux's `MEMCG_CHARGE_BATCH` is 64 pages).
- **Exact refusal.** When the counters refuse, every hart's cells for that job (and for its ancestors, since their limits are what
  refused) are taken back by an atomic swap. That is possible from any hart, with no IPI. The charge is then tried once more, and
  QUOTA is answered only if it still fails.
- **Exact report.** Usage for the JOB topic is the counter minus the sum of the stock cells held for the job and its descendants
  (a walk of the per-hart cells; the info call is not a hot path).
- **Job death.** Its stocks are drained and its counters credited to its ancestors, as today. A freed record resets its head (JBO1) in the same step.
- **CNT1.** No counter wraps; they are 64-bit with saturating checks as today.

**Acceptance, written first.**
- `kcore/tests/ledger_model.rs`: random charges, credits, limit changes, job creation and death over N simulated harts. Today's
  `Jobs` is the reference. Every refusal of the new ledger is a refusal of the reference given the same operations; every success
  of the reference is a success here; reported usage equals the reference's after every step. Negative controls: refusal without
  draining (a false QUOTA appears); a report that forgets the stock.
- `kcore/tests/ledger_concurrency.rs` (loom and shuttle): two harts charging one job near its limit with a third draining. A
  limit is never exceeded at any moment, and no charge is lost or doubled.
- A host count: 10,000 charges and credits of one job on one hart touch the shared counters at most 10,000 divided by the batch
  times 2.

**Review.** **Fable**, in this PR. **PR.** One PR into `epic/ledger-scale`.
