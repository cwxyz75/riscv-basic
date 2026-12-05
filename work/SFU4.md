---
id: SFU4
kind: slice
title: "scans-followup 4: futex leftovers (KSC3): PI cost-row controls, the requeue search bounded against unrelated epoch moves, Bits reused across retries, the SHOULD_WAIT rows tested"
area: sched
horizon: long
complexity: H
change_risk: H
epic: scans-followup
blocked_by: [SFU3]
refs: [SFU0, KSC3, OD298, kcore/src/futex.rs, docs/reference/syscall-tests.tsv, docs/reference/SYSCALLS.md]
---

Review findings of KSC3 (OD298) that its engineer did not fix (verified on `main` 2026-12-05).

**1. The PI cost row has no controls (review F5/F6).** `scale_pi_keys_elsewhere` (`init/src/bin/suite.rs` about line 39612, row
`pi_keys_elsewhere`) varies the PI futexes other threads hold, but every other thread holds a PI lock with a waiter. Add the two controls the
review asked for, so the row cannot pass for the wrong reason: other threads **parked on a non-futex** wait (a channel read, say) and other
threads **holding PI locks nobody waits on** (unheld/uncontended keys). Each must stay flat too; a mutation (a teardown that walks every
thread's PI keys) must fail at least one of the three.

**2. The requeue search can be lengthened by unrelated requeues (Opus note).** The process-teardown search (`kcore/src/futex.rs` about line
1136 and 1164) goes round again whenever the global requeue epoch moved, so requeue traffic of other processes can make one teardown repeat
its pass indefinitely on a busy machine. Bound it: e.g. an epoch per bucket or per process key range, or a retry that revisits only the
buckets a concurrent requeue touched, so a teardown's work is bounded by its own sleepers plus the requeues that involved its keys. Keep the
correctness argument (the comments about line 691-699) and extend the loom/shuttle model (`futex_requeue_concurrency`) to show the bound
holds and nothing is lost; a fault feature (unbounded retry, or a skipped bucket) is caught.

**3. `Bits::new` allocates again on every retry above 256 buckets (Opus note).** Above `Bits::INLINE_WORDS` the two bitmaps go to the heap
and each round of item 2's loop makes them again. Allocate once before the loop and clear between rounds (and keep the allocation fallible).

**4. Two SHOULD_WAIT rows are UNTESTED at QEMU level.** `docs/reference/syscall-tests.tsv` has `futex_lock_pi SHOULD_WAIT UNTESTED` and
`futex_unlock_pi SHOULD_WAIT UNTESTED`. Write the suite tests (a non-blocking lock attempt on a held PI futex; whatever `SHOULD_WAIT` means
for unlock per SYSCALLS.md) and mark the rows tested. (`channel_call SHOULD_WAIT` is older and not KSC3's; leave it unless it is trivial.)

**Acceptance, written first.**
- Suite: the two controls in the PI row (fail under the mutation, by hand, once); the two SHOULD_WAIT tests (fail before if the path is wrong;
  otherwise state that they pass on today's code and are coverage, not a fix).
- Host: the bound of item 2 in `futex_model` (a teardown under N unrelated requeues does at most a fixed number of passes) and the loom/shuttle
  model with its fault feature; a test that the bitmaps are allocated once per search.

**Review.** **Fable** (futex locking and requeue). **PR.** One PR into `epic/scans-followup`.
