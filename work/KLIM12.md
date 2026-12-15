---
id: KLIM12
kind: slice
title: "Every remaining whole-job-table walk in a call, the fault path or a worker is inventoried and replaced or justified"
area: kernel
horizon: long
complexity: M
change_risk: M
epic: kernel-limits
blocked_by: [KLIM10, KLIM11]
refs: [KLIM0, KLIM1, OD406, OD407, KW1]
---

**What.** The owner's ruling (2026-12-15). KLIM10 and KLIM11 replace the scans we have found. This item closes the rest of the
class in the job table's code, and leaves the whole-codebase review for the owner's own ticket.

**The work.**
1. Inventory every caller of a walk over the job slots: `for_each_live`, `live_step`, `with_channels`, `held_objects`,
   `pressure_next`, `pager_next`, `next_with_channel`, and any loop to `dir.published()` in `kcore/src/job.rs`, `jobhead.rs`,
   `jobdir.rs`, `ksys/src/info.rs` (the JOB topic's ancestor read), `ksys/src/jobcalls.rs` (`sync_budgets`), `ksys/src/collect.rs`
   and `kernel/`. List each in the PR: what it looks for, where it runs (a syscall, the fault path, a worker, an audit or a test), and
   its cost as a function of the number of jobs.
2. For each one that runs in a call or the fault path: replace the scan by a lookup or an index (the design of KLIM10 and KLIM11), or
   show that its cost follows something else (a depth of 16, a subtree the caller owns, a work item's own size).
3. For each one that runs in a worker: the same, or show a preemption point between steps (the worker yields; it does not hold a
   lock across steps) and say why a scan is the only way. **Keep the collector's sweep as it is** (a full graph walk; the
   owner has accepted it): it is sliced and runs in the background.
4. For the audits and tests, the whole-table form stays and says so in its name.
5. **The JOB topic's `cpu_ns` pass** (`ksys/src/info.rs`) is known to be one pass over every published slot in a single call, with no
   preemption point (KLIM1's follow-up, PR #1123, left it and said so in SYSCALLS.md). It is in scope: the fix is a per-job subtree
   CPU total kept as the jobs charge (read in O(1)), or an answer the caller asks for in slices. Decide by CONCURRENCY.md.
6. The concurrency model KLIM1 left open: a loom or shuttle case for concurrent pushes against the budgeted `unlink_pending`.

**Acceptance check (written first).** A host test that fails when a call-path walk grows with the job count: the kernel's walk
counters (a debug counter of slots visited per call) over 10,000 jobs against 10 jobs, for each call in the inventory, with a bound
that does not depend on the count. The inventory is the PR's description and `docs/reference/SYSCALLS.md` KW1 is updated to say what
each walk costs.

**Review and gates.** Opus (the design is KLIM10's and KLIM11's; this item applies it); Fable only if a lock moves.
