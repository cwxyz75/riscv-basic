---
id: KSC3
kind: slice
title: "kernel-scans 3: futexes scale: buckets sized at boot, no 64-bucket mask, a process's sleepers and a thread's PI keys by index, and T258's PR A"
area: sched
horizon: long
complexity: H
change_risk: H
epic: kernel-scans
blocked_by: [KSC2]
refs: [KSC0, OD275, OD156, T258, F1, F2, F3, F4, F5, PF1, DN1, SCHED-SMP-SPEC, docs/prompts/sync-scale.md]
---

**What.** One PR, every change in `kcore::futex`, `kcore::pifutex`, `kcore::donate`, `ksys/src/wait.rs` and `kernel/src/user/waits.rs`.

1. **Buckets sized at boot.** `BUCKETS` stops being the constant 64. The count is a power of two from the hart count:
   `max(64, next_pow2(16 * harts))` (record the formula in an OD entry). `klock`'s `FUTEX` instance bound follows.
2. **No 64-bit `moved_to`.** The bitmask of buckets a requeue sent sleepers to (asserted `BUCKETS <= 64`) becomes a structure
   that does not cap the bucket count. F4's single-look property must hold: a sleeper that leaves after a requeue finds itself in
   one look.
3. **A process's sleepers by index.** `forget_process_quiet` today takes every bucket and re-scans `sleeping_on` after each removal:
   O(all sleepers x own sleepers), retried whenever a requeue epoch moves. Keep a per-process index of the keys it has sleepers on
   (prepaid at the wait, as the sleeper's room is, so the wake and the move allocate nothing, F4). Teardown then visits only those
   buckets, one at a time.
4. **T258's plan PR A, as written in `work/T258.md`** (sections 2 to 5) with OD156's changes:
   - T218 (1): a one-step `hand_over`;
   - T218 (2): `has_donors` before any scan, so `PI_USED` and the every-bucket exit pass go;
   - T218 (3): bounded settle tries that answer SHOULD_WAIT;
   - T216 (1): `WAITERS` cleared on the last give-up;
   - the compact per-process thread index in the lock word, ending the 2^30 limit (T216 (2) and T190 (4));
   - the `poison` write under `AS`.

   T258's hazard table is the checklist. The PI owner's death finds its keys through `has_donors` and the donation graph, never
   by walking buckets. Since ASC3 the shared-PI death path takes one space.

**Acceptance, written first.**
- T258 section 4's rows for PR A (host: `donate_model`, `pifutex_model` with the work bound and the WAITERS rule both ways,
  `pifutex_concurrency` loom and shuttle; suite: the user-mode unlock after a give-up).
- `futex_model` extended: buckets 64, 256 and 4096; requeue and leave after requeue against the reference. Negative control: a
  `moved_to` that drops an entry.
- `futex_requeue_concurrency` at 256 buckets.
- Rows `futex_sleepers_elsewhere` and `pi_keys_elsewhere` in the T192 cost-growth harness: a process's exit, and a PI owner
  thread's exit, cost the same with 16 or 1024 sleepers and PI keys held by other processes. This fails today.
- INVARIANTS F1, F4, PF1-PF2 and DN rows in place; SYSCALLS.md `futex_lock_pi` and `futex_unlock_pi` (SHOULD_WAIT, the word's
  index).

**Review.** **Fable** (futex table, PI words written from a new path), in this PR. **Smoke checkpoint** after it merges into the
epic (`gh workflow run ci.yml --ref epic/kernel-scans`). **PR.** One PR into `epic/kernel-scans`. When it closes, the manager
also closes T258 (`work.py done T258 "built in KSC3" <PR>`).
