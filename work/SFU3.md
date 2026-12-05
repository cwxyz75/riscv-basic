---
id: SFU3
kind: slice
title: "scans-followup 3: kernel-scans review leftovers (KSC2, KSC3, KSC5): attention and harts (cur_pid at idle, the kick scan, loom orderings, begin_offline, reached count) and futexes (PI cost-row controls, the requeue search bounded, Bits reused, the SHOULD_WAIT rows)"
area: sched
horizon: long
complexity: H
change_risk: H
epic: scans-followup
blocked_by: [SFU2]
refs: [SFU0, KSC2, KSC3, KSC5, OD279, OD298, OD300, kcore/src/futex.rs, docs/reference/syscall-tests.tsv, kcore/src/attention.rs, kernel/src/smp.rs, kernel/src/user/trap.rs, docs/reference/INVARIANTS.md]
---

One PR (the owner approved bundling, 2026-12-05; this ticket absorbed the former SFU4). Review findings of KSC2, KSC3 and KSC5 that their engineers did not fix (each verified on `main` 2026-12-05). Part A: attention and harts; part B: futexes.

## Part A: attention and harts (KSC2, KSC5)

**1. `cur_pid` is not cleared when a hart goes idle (KSC2).** `trap::publish_running` publishes the running process at each return to user
mode and clears it only for a thread with no address-space cell; a hart that then idles keeps the stale pid, and `smp::raise_attention`
(about line 550) kicks it when that process is killed or stopped: a spurious IPI. Clear (or mark idle) the published pid where the hart leaves
the process (the switch to idle, or any switch to a kernel thread), with the ordering the attention protocol (`kcore::attention::enter`/`raise`)
needs: a kick may be over-sent but never lost. Then **remove the 3-attempt retry** in the suite's
`killing_one_process_leaves_other_harts_quiet` (`init/src/bin/suite.rs` about line 399): an over-kick of an idle hart now fails it.

**2. The kick scan loads every hart's `cur_pid` (KSC2/KSC5).** It sends no needless IPI but is O(harts) loads per kill or stop, which at 4096
harts is 4096 cache lines. Decide, with a measurement (instructions per kill at 4 harts and a host model at 4096) and an OD entry: either a
per-process set of the harts running it (the `ran_on` pattern of `kcore::harts::AtomicHartSet`, set at publish, cleared at leave), with
kill scanning only its words, or "O(harts) loads are acceptable for kill/stop, which are rare" with the reason. Build the one chosen.

**3. The attention loom model uses `SeqCst` everywhere (KSC2).** `kcore/tests/attention_concurrency.rs` does not exercise the orderings
the kernel uses. Make the model use the production operations (one shared function or the same constants), and add a fault feature that
weakens one fence (a `Release` that should be `SeqCst`, say) and is caught under loom; add it to the negative controls (with SFU2's build step).

**4. KSC5 nits.** (a) `SchedSmp::begin_offline` (`kcore/src/sched_smp.rs` about line 421): two simultaneous callers can make a third see the
count at 1 and get a spurious `BadState`; it is unreachable because the kernel's CHANGING state excludes concurrent offlines. Either make it
exact (no spurious refusal under any interleaving; a shuttle test) or state the precondition in the function's contract and assert it, with
the reason in the PR. (b) The "reached" count of the shootdown (`kernel/src/smp.rs` about line 486) is recomputed by a second pass over the
harts; store it as the IPIs are issued.

## Part B (formerly SFU4): futexes (KSC3, OD298)

**B1. The PI cost row has no controls (review F5/F6).** `scale_pi_keys_elsewhere` (`init/src/bin/suite.rs` about line 39612, row
`pi_keys_elsewhere`) varies the PI futexes other threads hold, but every other thread holds a PI lock with a waiter. Add the two controls the
review asked for, so the row cannot pass for the wrong reason: other threads **parked on a non-futex** wait (a channel read, say) and other
threads **holding PI locks nobody waits on** (unheld/uncontended keys). Each must stay flat too; a mutation (a teardown that walks every
thread's PI keys) must fail at least one of the three.

**B2. The requeue search can be lengthened by unrelated requeues (Opus note).** The process-teardown search (`kcore/src/futex.rs` about line
1136 and 1164) goes round again whenever the global requeue epoch moved, so requeue traffic of other processes can make one teardown repeat
its pass indefinitely on a busy machine. Bound it: e.g. an epoch per bucket or per process key range, or a retry that revisits only the
buckets a concurrent requeue touched, so a teardown's work is bounded by its own sleepers plus the requeues that involved its keys. Keep the
correctness argument (the comments about line 691-699) and extend the loom/shuttle model (`futex_requeue_concurrency`) to show the bound
holds and nothing is lost; a fault feature (unbounded retry, or a skipped bucket) is caught.

**B3. `Bits::new` allocates again on every retry above 256 buckets (Opus note).** Above `Bits::INLINE_WORDS` the two bitmaps go to the heap
and each round of B2's loop makes them again. Allocate once before the loop and clear between rounds (and keep the allocation fallible).

**B4. Two SHOULD_WAIT rows are UNTESTED at QEMU level.** `docs/reference/syscall-tests.tsv` has `futex_lock_pi SHOULD_WAIT UNTESTED` and
`futex_unlock_pi SHOULD_WAIT UNTESTED`. Write the suite tests (a non-blocking lock attempt on a held PI futex; whatever `SHOULD_WAIT` means
for unlock per SYSCALLS.md) and mark the rows tested. (`channel_call SHOULD_WAIT` is older and not KSC3's; leave it unless it is trivial.)

**Acceptance, written first (parts A and B).**
- Suite: `killing_one_process_leaves_other_harts_quiet` without the retry fails on today's code at 2 or 4 harts (one local boot to see it,
  one to see it pass: engineer.md's two boots).
- Loom: the production-ordering model passes; the weakened-fence fault is caught.
- Part A item 2: the measurement and the OD entry; if the index is built, a host test that kill visits only the process's harts' words.
- Part A item 4: a shuttle test or the asserted precondition; a unit test of the stored count.

- Suite: the two controls in the PI row (fail under the mutation, by hand, once); the two SHOULD_WAIT tests (fail before if the path is wrong;
  otherwise state that they pass on today's code and are coverage, not a fix).
- Host: the bound of B2 in `futex_model` (a teardown under N unrelated requeues does at most a fixed number of passes) and the loom/shuttle
  model with its fault feature; a test that the bitmaps are allocated once per search.

**Review.** **Fable**, one review for the PR (attention protocol, IPIs, lock-free orderings, futex locking and requeue). **PR.** One PR into `epic/scans-followup`.
