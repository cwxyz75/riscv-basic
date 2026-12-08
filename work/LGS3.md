---
id: LGS3
kind: slice
title: "ledger-scale 3: every charge and credit on the new ledger; deferred credits gone; the job tree under per-job locks; JOBS deleted"
area: kernel
horizon: long
complexity: H
change_risk: H
epic: ledger-scale
blocked_by: [LGS2, JBO2]
refs: [LGS0, OD313, J1, KSC1, SCHED-SMP-SPEC, KERNEL-V1-SPEC, docs/prompts/sync-scale.md, JBO1, JBO2, OD336]
---

**What.**
- **Callers.** Every caller of `Jobs::charge`, `credit` and their variants (IPC bytes in `kcore/src/ipc.rs` about lines 984-1005,
  object and kernel-byte charges at creation, thread and process charges, the address space's page reservation of KERNEL-V1-SPEC
  4.7, kernel stacks, page tables) uses LGS1's ledger.
- **Credits are immediate.** `settle` and the deferred-credit list go.
- **The job tree's structure** (create, add and remove member, set limits, set sched, kill's begin, the JOB topic's reads, the head writes of JBO1:
  the object's id and the parent) is under per-job locks, one instance per job (the record's index), in the place `JOBS` held in the order (after
  `OBJ`, `VMO`, `VMOSTORE`; before `PI`). **Never two held**: no path needs two (each walk takes one level at a time); if one ever must, parent before
  child. IRQ: no. The record holds no exception channel (JBO2) and no job object list (JBO1): a job has one object, found in its head.
- **The member index takes only the job's own lock** (the root job's lock must not be on every process create and teardown). Each record's set holds
  the ids of **its own** processes only, and each record keeps a set of its child jobs' indices (room reserved by `job_create` under the parent's
  lock, removed when the child record is freed). `reserve_member`, `add_member` and `remove_member` take the process's job's lock only. `job_kill`'s
  victims and the job channel's `cover` walk the subtree by a cursor `(job index, process id)`: the jobs in pre-order from the target (each child list
  read under its job's lock, one at a time, at most `MAX_JOBS` jobs), each job's own members by process id; a job made below the target after
  `job_kill_begin` has no process (the process limit is 0 above it). SYSCALLS.md `job_kill` is changed in place: "by a cursor on the job and the
  process id; a step costs the same however many other processes exist". Acceptance: suite `process_churn_takes_no_ancestor_job_lock` (1,000
  `process_create` and exits in a child of root on two harts: zero takes of the root job's per-job lock, KSC1's per-instance count for the class),
  and the existing `job_kill` tests.
- **NO_PROCESSES with no lock in the common case.** `sync_job_signals` reads no ledger lock: per level (`head.parent`), `want = processes.load(SeqCst)
  == 0`; if `head.np_shown.load(SeqCst) == want`, skip the level. Else take the job object's `OBJ` (`head.obj`), recompute `want` from the counter
  inside, set `no_processes` and `np_shown` (`SeqCst`), let go, and read the counter again: if `(counter == 0) != want`, do the level again. A creation
  that skipped because `np_shown` still showed the old value is caught by the setter's re-read (both sides store then load, `SeqCst`). The head gains
  `np_shown: AtomicBool` (true at creation). A process create or end therefore takes a job object's `OBJ` only for a level whose flag changes, and
  never the root job's after boot. Acceptance: `kcore/tests/no_processes_concurrency.rs` (loom: a creator and an ender on one job and its parent; at
  quiescence every flag equals `processes == 0`; negative control: no re-read after the set); host count: 1,000 create and exit pairs in a job that
  keeps one process take no `OBJ` of its job object (a counting `Kobjs`). Pair LA6 P36 is then held by this order (credit, release the use, signal,
  `direct` down) with no hold across.
- **Delete `JOBS`.** The memory session's `take_tail` stops taking it, so a user copy no longer holds the ledger. `FRAME` is
  still held there until `mem-locks`.
- **Docs in place:** INVARIANTS J1 and the job rows, and the lock order; SYSCALLS.md where a charge's error timing changes
  (none should).

**The registry's deferred credits (OD331, LA3 K5, pair P5).** Delete `Registry::credits`, `push_credit`, `drain_credits`, `owed_credits`,
`pending_credits`, `settle` and `settle_then` and `Shared::credits_owed`: a destruction credits its job at once through the new ledger, in
`release_step` and `object::destroy_taken`, and a charge no longer looks at owed credits. The job records are reachable by job index, each under
its own lock, so that a walk can take them one at a time (ORG2's pressure walk).

**Acceptance, written first.**
- Suite `ledger_charges_take_no_global_lock`: KSC1's counters around 1,000 `channel_write` and `channel_read` pairs and 1,000
  creates and closes on two harts show zero takes of a ledger class.
- Suite `a_refusal_is_exact_with_stock_on_other_harts`: a job with an IPC-byte limit L has stock left on three other harts.
  Writes on this hart are refused exactly when the job's true usage would pass L, never earlier.
- Suite `job_usage_is_exact`: the JOB topic's usage equals the sum the test computes, while other harts hold stock.
- The existing job, quota, `bomb`, `hog` and `ipchog` tests stay green.
- **The census (LA7 3.1 (a), OD330).** Every one of the allow-list's 92 `JOBS` rows (`docs/reference/LOCK-ALLOW.md`, `to go: LGS3`)
  is removed in this PR, and the class is deleted from `klock::Class`, so the epic gate's census fails on any take. The costly
  rows the suite measures by name, with `debug_stat` 351 to 353, zero takes each: `process_exit` (22.6 per entry today),
  `thread_spawn` (10.4), `job_kill` (18.8), `iodomain_grant_vector` (24.2), a full page fault (0.2), and `fp_trap` (1.02: the FP
  buffers' kernel-byte charge, `arch/riscv64/fp.rs` about lines 792 to 811, which goes on the new ledger like every other
  kernel-byte charge). The reclaim and swap passes' charges on `idle` (2.9 million takes in twelve boots) are credits, immediate
  under the new ledger.

**Review.** **Fable**, in this PR. **Smoke checkpoint** after it merges (`gh workflow run ci.yml --ref epic/ledger-scale`).
**PR.** One PR into `epic/ledger-scale`.
