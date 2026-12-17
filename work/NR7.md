---
id: NR7
kind: slice
title: "futex_lock_pi and futex_unlock_pi: a shared word's owner is checked through the VMO's mapping index, so the recheck and its RETRY go; a word that will not settle is tried again inside the kernel, so the settle limit's SHOULD_WAIT goes"
area: kernel
horizon: long
complexity: H
change_risk: H
epic: no-retry
blocked_by: []
refs: [NR0, OD419, OD283, OD151, OF4, F5, T335, CONCURRENCY, INVARIANTS, SYSCALLS, SCHED-SMP-SPEC]
---

## Today

- **The shared-owner recheck** (INVARIANTS F5; OD283 (5)).
  - A shared PI lock reads the word's owner through the caller's space (`pi_owner_now`, `kernel/src/user/waits.rs:528`).
  - It then holds the caller's space and the owner process's space as a pair (`pi_lock_pair`, :510).
  - In that held owner space it asks `ksys::futex_pi_maps_shared`, which calls `AddressSpace::maps_writable`
    (`kcore/src/aspace.rs:8080`). **That is a linear scan of every region of the owner's space** (`regions.values()`).
  - If, under the bucket lock, the word names an owner in a third process whose space is not held, the answer is `Owner::Recheck`
    (`kcore/src/pifutex.rs:259`; `pi_owner_live`, waits.rs:383). Nothing changes and the call starts again with that owner.
  - The 8th recheck answers RETRY (`PI_RECHECKS`, `pi_lock_rechecking`, `ksys/src/wait.rs:661-685`).
  - Only processes that map the word writable can cause a recheck. Three processes passing one PI lock is ordinary use, and it hits
    this path.
- **A tid already resolves to its process with no lock:** `Shared::pid_of(tid)` (`ksys/src/state.rs:476`), under an epoch pin
  (`klock::kdomain::pin()`, as `pi_owner_pid` does at waits.rs:368).
- **The owner's space is needed only for the writability check.** The VMO's mapping index (`MapRef`, aspace.rs:1069) records the
  owner and the pages of each mapping, but not its permission.
- **The settle limit.** `lock` and `unlock` in `kcore/src/pifutex.rs` compare-and-swap the word under the bucket lock. After
  `SETTLE_TRIES` = 16 lost swaps in a row (:37, :233, :369) they give up with nothing changed, and the call answers **SHOULD_WAIT,
  "call again"**. That is a RETRY in all but name, which the owner's SHOULD_WAIT review (2026-12-17) ruled out.
  - libc yields and calls again on it (`libc/src/thread.rs:794`; `pi_release` :826-835).
  - The owner-end path's own settle loop (:547) is internal and returns nothing to a caller.

## The change

1. **Writability in the mapping index.**
   - Add the permission to each `MapRef` (a `writable` bit). Whoever makes or changes a mapping keeps it current: map, protect,
     REPLACE, clone and the copy-on-write write-protect walk.
   - Protect already visits each region it changes under `AS`. Add the family's `VMO` lock (in order after `AS`) once per step, not
     once per page, to update the `MapRef`s of the regions the step changed.
   - Then answer "does process P map (VMO, offset) writable" as a **lookup**, not a scan.
     - If the VMO's `maps` is not already indexed by owner, index it by `(owner pid, VMO offset of the mapping's start)` in an ordered
       map. The question is then one `range` lookup for P's mappings that cover `offset`.
     - Several mappings by one owner of overlapping parts of a VMO are possible, so check each mapping that covers the offset. That is
       bounded by P's mappings of this one VMO, not by P's regions.
   - Delete `maps_writable`'s scan (`AddressSpace::maps_writable`) once nothing calls it.
2. **The lock path with no owner space.**
   - Resolve the owner tid to its process with `pid_of` under an epoch pin.
   - Check writability through the index under the family's `VMO` lock, which the shared key's resolution already holds.
   - Take the bucket lock and make the step.
   - The owner's `AS` is never taken, so there is no pair and no third process to recheck against. Delete `Owner::Recheck`,
     `PI_RECHECKS` and `pi_lock_rechecking`.
   - Check F5's other uses of the pair before deleting it: the owner's death and the poison (`PiFutexes::poison`, OLF2). Those take
     the dying owner's own space alone, and stay as they are.
3. **The settle limit becomes a retry in the kernel.** When `lock` or `unlock` loses `SETTLE_TRIES` swaps in a row:
   - Let the bucket lock and every `AS` go. Nothing has changed, so nothing needs undoing.
   - Then go through the remake loop with a new internal outcome `Need::Settle`. It is handled like the look's: `irq::window()`, then
     remake. It does not sleep.
   - Each round follows 16 swaps lost to stores by other threads, so it is lock-free progress by others, not a spin on time.
   - The round ends the call on a kill, or on `thread_interrupt` (INTERRUPTED). It also ends at the call's deadline (TIMED_OUT),
     checked before the remake.
   - SHOULD_WAIT is no longer an answer of either call. Update the `kcore` doc comments at pifutex.rs:17 and :60.
4. **libc.** Delete the SHOULD_WAIT and RETRY arms around `futex_lock_pi` and `futex_unlock_pi` (`libc/src/thread.rs:794`, :826-835).
   Their only purpose was to call again. Keep any handling of the statuses the calls still answer.

## Acceptance

- **Host:** `kcore/tests/pifutex_model.rs`. `an_owner_the_caller_did_not_prepare_for_is_answered_recheck_with_nothing_changed`
  becomes "an owner in a third process that maps the word writable is accepted with no recheck", and "one that does not map it
  writable is BAD_STATE".
- **Host:** `ksys/tests/wait_calls.rs`. The eight-recheck RETRY test (:1580,
  `a_shared_pi_lock_starts_again_with_the_owner_it_finds_and_answers_retry_after_eight_rechecks`) is deleted. A test that three
  processes passing one PI lock never see RETRY or SHOULD_WAIT replaces it.
- **Host:** the `MapRef` index's model. Map, protect, REPLACE and clone, then check that the index's answer equals the old scan's for
  every (process, VMO, offset). Keep the scan in the test as the oracle.
- **Suite:**
  - `a_shared_pi_lock_whose_word_keeps_changing_answers_retry` (`suite.rs` ~:49428) becomes
    `a_shared_pi_lock_passed_among_three_processes_never_refuses`.
  - `a_word_that_will_not_settle_ends_lock_unlock_and_poison_with_nothing_changed` becomes "a lock against a word another hart keeps
    storing to finishes once the stores stop, and a deadline ends it with TIMED_OUT".
  - The machine test `pi_lock_and_unlock_answer_should_wait_for_a_word_that_keeps_changing` is rewritten the same way.
- **Docs:**
  - SYSCALLS.md `futex_lock_pi` and `futex_unlock_pi`: no RETRY and no SHOULD_WAIT. The work class says "a word that other threads
    keep storing to is tried again inside the kernel, with a preemption point every 16 tries".
  - INVARIANTS F5: no owner `AS`; writability from the index.
- **Lock census and Fable review** (NR0). This changes which locks the PI paths take.
