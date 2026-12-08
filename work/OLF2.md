---
id: OLF2
kind: slice
title: "obj0-lifecycle 2: the trap paths without OBJ0: the slow return, the full trap, the FP and vector bookkeeping in the thread record, the kill and stop probes, and the private futex calls"
area: kernel
horizon: long
complexity: H
change_risk: H
epic: obj0-lifecycle
blocked_by: [OLF1]
refs: [OLF0, OLF1, TTB1, TTB3, ORG4, ORG5, OD316, OD326, OD270, OD337, LA6, LA7, K6, FP3, F1, F2, F3, KT9, KT13, OSP7, SCHED-SMP-SPEC, docs/records/notes/2026-12-08-obj0-inventory-lifecycle.md, docs/prompts/lock-audit.md]
---

**What.** LA6 section 5.7 (what `entry_save`, `return_to_user_with` and `activate_current_slow` still need), 5.6 (the FP bookkeeping), rows F1, F3
to F9, C6 to C9, B1 to B4 and B7a, and LA6 Q10. After OLF1 and TTB3 every mark, flag and binding these paths read is an atomic or the thread's own
record; this slice takes the `OBJ0` holds out.

**1. The slow return (F1, C7; `user/trap.rs:217` `activate_current_slow`, 225 `_held`; on ORG5's `return_tail` path wherever it runs).** Today one hold of `OBJ0`, taken by hand, so that "a
switch between the publication and the install" cannot return the thread with another thread's published fields (OSP7 finding 2). New: the
same steps in **one interrupts-off region with no switch point**, no lock (the hart's published fields are written by this hart only, and with
interrupts off and no preemption point nothing can switch):
1. `park_while_stopped` (`lifecycle.rs:950`): publish (`cur_pid`, `attention_seen` from the word: K6, the word read **before** the marks), then read
   `killed`, `stopped` (the `AsCell` atomics, OLF1) and the own `stop_owed` (TTB3). Killed: `exit_process` (does not return). Stopped or suspended:
   the park (its `THREAD` holds and its wait as TTB3 and the wait protocol make them); after the park **the region starts again from the top**
   (publication included), so no published value survives a switch.
2. `apply_pending_regs` (F2): only when the own `regs_owed` is set, under the own `THREAD` (TTB3).
3. The token: the process from the own record's `pid`, its header under an epoch section (the section is inside the region and ends before
   `aspace_install`), `libsys` from the body (immutable once `Running`), `install_token_of` (`trap.rs:12`) on the `AsCell`: the tag's refresh by
   compare-and-swap and the atomic ASID word (OLF1 6), `asids().note`, `ran_on().note`, the flush rule; `bind_user` writes the own record (TTB1); the
   `satp` write. `bkl::in_trap` and `with_state` leave the function. LA6 P19 is closed by (b): a tag refreshed by another thread after this one read
   it is caught by the generation re-check of the next quick return.

**2. The full trap (F4; arch `trap.rs:678-697`).** For a trap from user mode the `bkl::lock` ... `bkl::unlock` pair goes: `fp::entry_save(frame)`
(3), `trap_body(frame)`, then `user::return_tail(frame)` (the switch, the return and `heap::service`, as the syscall path already ends). What
`trap_body` handles needs no `OBJ0` after this epic and the ones before it: a page fault's full way (the memory epic), the first FP or vector use
(3), `raise_fault` (F3, below), a breakpoint, a misaligned or access fault.

**`raise_fault` (F3, `user/trap.rs`, its `any_state`) goes too.** In order, never two held but as said: the process's `exc_channel` read under
its `PROC` (OLF1) and let go; each ancestor job found by the job heads (JBO1: `head.parent`, `head.obj`, no lock) and, where `exc_state` bit 0 is set, its channel end read under that job object's `OBJ` (JBO2), one at a time, no ledger lock; the stop, the
serial and the room's slot under the own `THREAD` (TTB3, P26's reorder), let go; then the message sent under the channel's `OBJ` (a handle in the
kernel's table is looked up with no lock, OD276). `U.next_exc` becomes an `AtomicU64` (`fetch_add`, `Relaxed`). The wakes its sections made are delivered at each section's end (`bkl::flush_wakes` is not called). **A kernel-mode trap keeps the pair**
until ODL1, which gives it its design (a kernel page fault on the interrupted code's path, MLK4 item 4; any other kernel-mode exception a panic).

**3. The FP and vector bookkeeping (5.6; `kernel/src/arch/riscv64/fp.rs`).**
- `FP.threads`, `FP.vthreads` (`BTreeMap<u64, FpThread / VecThread>`) and `FP.fp_charge`, `FP.vec_charge` move into the thread's user part (TTB3)
  as `fp: Option<FBox<FpThread>>`, `vec: Option<FBox<VecThread>>` and the two charges, **under that thread's `THREAD`**. The maps are deleted.
- `FP.harts`, `FP.vharts` (which thread's state a hart's unit holds) become per-hart fields of `PerHart`, written by that hart only, interrupts off;
  the claim cells stay the atomics they are (`kcore::fp::claim_quiet`).
- `FP.tokens`, `FP.vtokens` become one `AtomicU64` each (`fetch_add`, `Relaxed`, per first use or replace): no lock.
- The slow ways run on ORG5's `fp_slow` census path. `entry_save`'s slow way runs at the entry of timer and device interrupts from user mode too
  (arch `trap.rs:642`, `:758`, `:816`): its `THREAD` take there is the one IRQ-context take of `THREAD` that SCHED-SMP-SPEC amendment 2026-12-08 (l)
  (OD337 (3)) allows (the interrupted code is user code and holds no lock). **LA6 P22** (the FP first use: the claim, the record's creation, the
  charge) is closed here by (a): `fp_first_use` and `vec_first_use` make the record, charge it and set the claim in one hold of the own `THREAD`.
- The slow ways take **at most one `THREAD` at a time**: `entry_save` (F5) saving into the buffer of the thread whose state the unit holds takes that
  thread's `THREAD` (found by its id under an epoch section; a claim that its owner dropped meanwhile fails its compare-and-swap and nothing is
  saved, P23 as today), lets it go, then takes the own one to set the claim; `return_to_user_with` (F6), `fp_first_use`, `vec_first_use`
  (F4's `Illegal` way), `mark_present` (the first run, OLF3), `thread_gone` (`leave`) take the own `THREAD`; `read_fp`, `write_fp`, `read_vec`,
  `write_vec` (A8) run inside `thread_state_call`'s hold of the target's `THREAD` (TTB3). `charge_state`, `credit_state` charge the job's ledger
  (atomics, LGS3) inside the hold. `bkl::held` assertions in F7 become `THREAD`-held assertions (`klock`'s checker: the hart holds class
  `THREAD`, instance = the thread). `job_of_thread` (C8) reads the own record's `pid` and the header's `job` under a pin.
- `SLOW_SAVES` and `LOCKED_RETURNS` keep counting the slow ways. F8 (`tokens_exhausted`, `entry_count`, test builds) read the atomics.

**4. The probes (C6, C9, F9).** `killed_now` (lock-free since ORG4: the own binding's `AsCell`, or the header under a pin before the first return),
`interrupted_now` and `take_interrupt` (the own record's flag, TTB3), `stopped_now` (OLF1's `stopped`), `suspended_now` read atomics and the own record
with no lock; `suspend_blocks` takes the own `THREAD` only when `stop_owed` is set. The wrappers ORG4 (`room_restart`, the object waits), OMM1
(`pager_wait`) and OMM2 (`fence_restart`, `fence::wait`) left are already gone; this ticket removes the rest, the `bkl::section` and `bkl::ensure`
wrappers on LA6's own paths (`park_while_stopped`, the futex waits' `ready`, `exception`'s waits; `suspend_blocks`'s went in TTB3).

**5. The private futex calls (B1 to B4, B7a; LA6 Q10).**
- `futex_wait` (`waits.rs:264`): the caller by `own_pid()` (no lock), its `AsCell` by the own binding (or `own_space(pid)`, as
  `resolve_user_fault_once` does), `AsLocks::one` on it, `futex_wait_resolve` under the caller's `AS` and the memory session, the enqueue under the
  bucket. **A key with the SHARED flag keeps one `bkl::section` around its resolution alone** (the mapping's VMO through the registry: IPF3 removes
  it, IPF3). The wait (`thread.rs:2286` `wait_deadline_futex`): its per-attempt `bkl::section` becomes
  `irq::off` with the same body (`suspend_blocks`, `cow_sync`, prepare, `ready`, sleep): `ready`'s `killed_now`, `interrupted_now` and
  `still_queued` need no lock. The report (`futex_wait_report`) runs under the bucket alone (`take_interrupt` is the own record's swap).
- `futex_lock_pi` (B2): `caller_pid` -> `own_pid`; **Q10 answered: yes**, the owner's liveness (`pi_owner_live`) is the thread table's: the
  owner's record (TTB1) found under a pin, alive while its user part is not `ended` (TTB3), and its process's `state` not `Dead` (OLF1); the
  owner's mapping through its process's `AsCell` (header under the pin, a share taken), the two `AS` locks ascending as today. The `Recheck`
  protocol (P29) stays.
- `futex_unlock_pi` (B3) and `futex_requeue` (B4): `own_pid`; buckets, and TTB2's node locks. A SHARED key in either goes through the one shared
  section above.
- **P30** is unchanged (its `OBJ0` part was only `caller_pid` and `procs.contains_key`, both gone).

**What still needs `OBJ0` on these paths when this slice merges:** the SHARED futex key's resolution (IPF3); a kernel-mode trap's pair (the last
epic). Nothing else in rows B, C6 to C9 and F.

**6. `thread_read_state`, `thread_write_state` (A8).** With TTB3's `THREAD` hold and 3's FP records, `thread_state_call`'s `OBJ0` section has
nothing left to guard: it goes. `thread::user_frame_ptr` reads the target's record under a pin (TTB1); the frame of a stopped thread is read under
its `THREAD` (T241 part 2's mixed read is no longer possible: the thread cannot leave its stop while the hold lasts).

**Allow-list.** `OBJ0` rows removed: `return_tail` (F1, wherever the slow return runs: ORG5), `fp_trap` (F4, F5, F7), `fp_slow` (ORG5's path of the
FP and vector slow ways), `other_exception` (F4), `page_fault_full` (F3, `raise_fault`: OMM3's relabel), `THREAD_READ_STATE`, `THREAD_WRITE_STATE`
(A8) (7). Rows `FUTEX_WAIT`,
`FUTEX_LOCK_PI`, `FUTEX_UNLOCK_PI`, `FUTEX_REQUEUE` change from `to go: OD326` to `to go: IPF3` (their remaining take is the SHARED key's).
The `OBJ0` Sites count falls by the lines removed.

**Requirements from other epics (fix plan, 2026-12-08).** Collected from the planners' cross-epic notes; each is part of this ticket.
- **The memory epic's leftover row**: `page_fault_full` (`raise_fault`'s exception delivery, M32) is relabelled `to go: OLF2` by OMM3 and goes here.
- Its suite tests run ORG5's `census_noise()` in their window.

**Acceptance, written first.**
- Host: `kcore/tests/fp_model.rs` (new, or the existing FP claim tests extended): the per-thread records and the per-hart claim under random first
  uses, saves on other harts, writes to a parked thread and thread ends; no state is lost or loaded stale. Loom: a save into a claimed thread's buffer
  against that thread's `thread_gone` on another hart. Negative control: free the box before dropping the claim.
- Suite `private_futex_calls_take_no_global_lock`: 1,000 private `futex_wait` (blocking, woken by a private `futex_wake` from another hart),
  `futex_lock_pi`/`futex_unlock_pi` with contention, and `futex_requeue` take zero `OBJ0` (census cells). Fails today (1.20, 2.96, 1.00, 1.00 per
  entry).
- Suite `slow_returns_and_traps_take_no_global_lock`: returns forced slow (a `process_suspend`/`process_resume` cycle of another thread's
  process moves the attention word), first FP and vector uses on two harts and after a migration, a breakpoint handled by an exception channel, a
  fault with no handler and a page fault an exception channel answers: zero `OBJ0` on `return_tail`, `fp_trap`, `fp_slow`, `other_exception`,
  `page_fault_full`. Fails today.
- Suite `thread_state_calls_take_no_global_lock`: 100 rounds of `thread_read_state` and `thread_write_state` (GENERAL, FP, VECTOR) on a
  suspended thread: zero `OBJ0`. Fails today.
- The FP, vector, `thread_state`, kill, stop, suspend, exception and PI futex suites stay green; `kernel_stack_budget` passes (the new frames, KT13).

**Review.** **Fable**, in this PR. **Smoke checkpoint** after it merges (`gh workflow run ci.yml --ref epic/obj0-lifecycle`): the epic's one smoke.
**PR.** One PR into `epic/obj0-lifecycle`.

(blocks: OLF3)
