---
id: AC6
kind: slice
title: A stated bound on kernel work per call (INVARIANTS KW1), the audit as a work class for every call, the checks, and the status RETRY (SHOULD_WAIT means only "would block")
area: kernel
horizon: near
complexity: H
change_risk: M
epic: abi-coherence
blocked_by: [AC5]
refs: [AC0, AC7, T310, T207, T206, T297, OD201, SCHED-SMP-SPEC, X7, SW1, docs/prompts/abi-coherence.md]
---

**What.** Bounded work exists only piecemeal:
- maps over 128 MiB build their tables in slices and give up with SHOULD_WAIT after eight restarts (T297, OD201);
- decommits go in batches of 64 with `irq::window()` between them (T207);
- sweeps and teardowns are sliced (T206, SW1).

No rule says every call must do one of these. SHOULD_WAIT is overloaded. It means "would block" (an empty channel, a full queue,
a futex word that differs). It also means "busy, try again" (a decommit or a REPLACE under way, a supply's source in motion, a
reclaim drop), and "the pager's page is there now, call again". SYSCALLS.md's "Execution model of a syscall (S3b)" still says a
call runs with interrupts off for its whole length, which contradicts the L20 text later in the same file.

**Why.** One invariant every call is checked against, one status for "call again", and a check that fails when a call loses
its bound.

**Proper fix (Q8 (a), Q9 (a), owner 2026-12-03).**
1. **KW1** (INVARIANTS, a new row): every syscall does a bounded amount of work between two preemption points (an
   `irq::window()` or the return to user mode), bounded by a kernel constant, not by an argument. Work proportional to an
   argument (a length, a count, a subtree, a table) is either capped by a documented limit that keeps it under the constant, or done
   in slices with a preemption point between slices. A slice that a concurrent call can invalidate either restarts inside the
   kernel a bounded number of times or returns **RETRY** with nothing changed. A blocking call blocks only at its documented points.
2. **RETRY** (a new status, -16): "nothing changed; call again now". Every "try again" use of SHOULD_WAIT moves to it:
   - `process_map` (the eight restarts, a REPLACE under way, a busy VMO);
   - `process_unmap` and `process_protect` (a REPLACE under way);
   - `vmo_decommit`, `vmo_set_size`, `vmo_create_child`, `process_clone_region`, `pager_supply` and `vmo_commit` (busy, a source in motion);
   - the pager's page that arrived (in every call that copies through a user pointer and in `vmo_read`/`vmo_write`/`vmo_commit`);
   - `futex_lock_pi` and `futex_unlock_pi` on a pager's page;
   - anything else the audit finds.

   SHOULD_WAIT keeps only "would block". `rt` and libc retry on RETRY where they retried on SHOULD_WAIT for these calls, and
   libc maps RETRY to `EAGAIN` where a POSIX caller sees it. `kcore::usercopy::fault_status` and `usercopy_status.rs` follow.
3. **The audit.** The SYSCALLS function table gets a **work** column for every call:
   - `const`: constant;
   - `capped(<limit>)`: bounded by a capped argument;
   - `sliced(<unit>, <N>)`: a preemption point every N units;
   - `blocking(<points>)`.

   For each call, read the code path, not only its doc. Pay attention to the suspects named in AC7. Small violators are fixed
   here; AC7 gets the exact list of the rest, written into `work/AC7.md` in this PR. Rewrite the stale "Execution model" section to
   state KW1 and how it is met.
4. **The checks.**
   - `scripts/check_docs.py` `check_work_classes`: every call in `abi::syscall::TABLE` has a work class, and only these forms;
     its self-test plants a missing one.
   - A new `debug_stat` selector: the number of `irq::window()` passes in the caller's last syscall. One suite test per sliced class
     drives a call with a large argument (a decommit of 64 Ki pages, a map of 1 GiB, a teardown of a large table, ...) and asserts at
     least `units / N` windows.
   - Each test is mutation-checked once by hand by removing that path's window.
   - The latency-trace soak (owner-run, `make os-latency`) stays the wall-clock check against B1; nothing is added to smoke beyond
     these suite tests (TESTING rule 2).
5. **Docs, in place.** SYSCALLS (the status table, every changed error list, the work column, the execution model); INVARIANTS
   KW1 and any row that names SHOULD_WAIT as a restart; `syscall-tests.tsv` regenerated (RETRY rows); `abi_conformance.rs`; ABI version
   bumped.
6. **Decision log.** An OD entry: KW1's wording, RETRY, the work classes and the checks.
7. **T310** (T192's sweep of quadratic paths in the servers) is a different question. Cross-reference it in the PR; do not fold it in.

**Acceptance, written first.**
- Host: `check_docs.py --self-test` (a call with no class fails); `kcore/tests/usercopy_status.rs` (`NeedPager` becomes
  RETRY); the `ksys` tests that expected SHOULD_WAIT for a restart expect RETRY, and the would-block ones are unchanged.
- Suite: one `<call>_takes_windows_in_slices` test per sliced class, as above, each mutation-checked; the existing tests that
  provoked a busy VMO or a REPLACE under way expect RETRY.
- The audit table has no row left unclassified, and every violator is either fixed here or listed in AC7.
- **Approved spec amendments to append in this PR (owner-approved 2026-12-03), dated, at the end:** in S4-, S7-, S9-, IOMMU- and
  NET-SPEC, wherever SHOULD_WAIT is described as "try again", RETRY means "nothing changed, call again now" and SHOULD_WAIT means
  only "would block".
  - Planning found every SHOULD_WAIT in those specs used as "would block": S4-SPEC ~196, S7-SPEC ~109, S9-SPEC ~142, ~221-222,
    ~785, ~1001, IOMMU-SPEC ~527, NET-SPEC ~473-475.
  - Read each again. Append the amendment only to a spec that does describe a restart, and say in the PR which, if any, needed it.

- **Also approved (owner, 2026-12-03), appended as a dated amendment in this PR:** KERNEL-V1-SPEC records the status RETRY (-16,
  "nothing changed; call again now"; SHOULD_WAIT only "would block"), as its 2026-11-29 amendment recorded QUOTA, and the rule
  KW1 (bounded work between preemption points, or restartable at defined points).
- SYSCALLS.md "Design principles": P8's status line becomes "holds" once AC7 is done; this PR marks it "holds except the calls
  listed in AC7", if any.

**Risk.** A status change on paths `rt` and libc loop on: a missed loop turns a transient conflict into an error. The audit is
reading, not running. Invariants: X7, SW1, C3b, H7 (RETRY on a read keeps OD161's "nothing taken").
