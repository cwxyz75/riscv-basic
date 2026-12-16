---
id: VID1
kind: slice
title: "Every VMO has a uid that never repeats; a VmoRef (id and uid) replaces the bare id in every holder, every resolution checks it, and shared futex keys are (uid, offset)"
area: kernel
horizon: long
complexity: H
change_risk: H
epic: vmo-ids
blocked_by: []
refs: [VID0, OD415, T360, KERNEL-V1-SPEC, INVARIANTS, CNT1, F3, OD270, OD367, T305, T324, OMM2, ASF1]
---

## Today

- A VMO is named everywhere by a bare `u64`: `tag << 32 | gen << 16 | index + 1` in a family (`kcore/src/aspace.rs`, `SlotTable::id_parts`
  and `Vmos::id_at`; ids are made by `Vmos::place`). CNT1 makes an id never valid again, so a holder that outlives its VMO is safe because
  the id stays dead. VID2 makes places reuse; this ticket makes every holder safe first.
- **How a holder reaches a VMO.** `kcore::vmofam::MemAccess::fam(id)` and `fam_keyed(id, key)` (`kcore/src/vmofam.rs:39-86`). The kernel's
  `Session::fam_keyed` (`kernel/src/vmofam.rs:1102`) reuses the open section when the tag matches. Otherwise it looks the tag up in the
  famtab (pinning the cell) or opens the region's cell by its key, and an id of no family gets a section over an empty store, so every
  operation answers "gone".
- **Holders that keep the VMO alive.** These hold a reference in the VMO's `refs` (`aspace.rs:597`): the object (`KObj::Vmo(u64)`,
  `kcore/src/ipc.rs:957`), each region and its entry in the VMO's `maps`, a process's stacks (`kernel/src/user/lifecycle.rs:752`), the
  loader's `vmo_ids` (`kernel/src/user/loader.rs:225`), an I/O domain's mapping record (`kcore/src/iodomain.rs:248`,
  `ksys/src/iodomain.rs`), a swap area's window (`kcore/src/swap.rs:150`).
- **Holders that can outlive the VMO.** Today they are correct only because of CNT1:
  - shared futex keys (`kcore::futex::Key::Shared { vmo, offset }`, `futex.rs:220`, made by `key_of` at `:268` from `Mapped`); a sleeper
    stays queued after its mapping is gone. The PI owner-died path finds the word "in the VMO" by `(vmo, offset)`
    (`kernel/src/user/waits.rs:649`, `ksys::futex_pi_word_of_owner`);
  - a swap write or read in flight (`swap::Io.vmo`, `swap.rs:101`), resolved by `out_done` (`:542`) and `in_done` (`:653`), and matched by
    `find_read` and `busy` (`:239`, `:282`);
  - a pager wait (`PagerNeed.vmo`, `aspace.rs:116`; `WaitNode::new(thread, need.vmo, need.page)`, `kernel/src/user/pagers.rs:140`);
  - a fence sleeper (`kcore::fence::FenceSleeper.vmo`, `fence.rs:32`) and the walker's list (`kernel/src/user/fence.rs:150-190`);
  - the stranger look a killed thread kept (`look_abandon(need.vmo, need.page)`, `kernel/src/user/calls.rs:1517`, `trap.rs:2219`,
    `waits.rs:1134`);
  - records handed between sections: `DirtyNotice.vmo`, `ReclaimPick.vmo`, `FaultPlan.vmo`, `FutexMap.vmo`, `RegionInfo.vmo`,
    `StrangerKey.id`, `ksys::RangeCall.id` (`aspace.rs:168, 260, 273, 1413, 1632, 1662`, `kernel/src/user/calls.rs:611`).

## Solution

1. **The uid.**
   - `Vmo` (the record, `aspace.rs:576`) gains `uid: u64`. `Vmos::uid(id) -> Option<u64>` reads it.
   - Every creating function (`create`, `create_in`, `create_pager_in`, `create_physical`, the child creations) takes the uid as an
     argument, from the caller's `MemAccess`. It returns a `VmoRef` (below) instead of a `u64`.
   - **A SNAPSHOT child takes two consecutive uids.** The hidden node its attach makes later gets `child.uid + 1`. The attach cannot
     fail, so it takes nothing; no field is added for it.
   - **The source.** Add `MemAccess::uids(&mut self, n: u64) -> Result<u64, Status>`, returning the first of `n` consecutive uids
     (`n` is 1 or 2). Call it where the creating path already calls `reserve_one`/`reserve_n`, before anything changes, so a refusal
     changes nothing.
     - In the kernel: one `static VMO_UIDS: AtomicU64` starting at 1, and a per-hart cursor `(next, end)` in the hart's own record,
       read and written only by its hart with interrupts off. This is the same discipline as `klock::slotpool`'s caches (SL1).
     - When fewer than `n` uids are left in the hart's block, it takes a new block with `VMO_UIDS.fetch_add(1024)` and drops the tail
       of the old one. Uids need not be dense.
     - **CNT1:** the refill refuses `NO_MEMORY` once the counter is past `u64::MAX - 2^20`. That is unreachable (2^64 at 100,000 a
       second is about 5.8 million years), but it is a refusal, not a wrap.
     - `Single` and `Families` (`kcore/src/vmofam.rs`) use a plain counter in the accessor.
     - The kernel's own VMOs (made without an object) take their uids the same way. **Koids are not used**, for the reason in OD415 (6).
   - The record grows by 8 bytes. Re-measure `kcore/tests/record_bytes.rs` and update `job::VMO_RECORD_BYTES` if it moves (its comment
     keeps the measured history). If the slot crosses a heap size class, say so in the PR with the figures. Do not repack other
     fields to hide it.
2. **`VmoRef`.**
   - Add `pub struct VmoRef { pub id: u64, pub uid: u64 }` to `kcore::aspace`: `Copy`, `Eq`, `Ord`, `Hash`, `Debug`, with
     `VmoRef::NONE` (both 0; uids start at 1).
   - **The bare-id methods go:** `MemAccess::fam(id)` and `fam_keyed(id, key)` become `fam(r: VmoRef)` and
     `fam_keyed(r: VmoRef, key)`, and no `u64` form remains. That is what makes the compiler list every holder, so convert until it
     builds. Do not keep a raw-id helper "for convenience".
   - **The check.** After opening (or reusing) the section, compare `vmos.uid(r.id) == Some(r.uid)`. On a mismatch, end that section
     and open the empty one (`open_cell(CellPtr::NONE, false)` in the kernel; the equivalent empty store in `Single` and `Families`).
     Every operation then answers exactly as it does today for a gone VMO.
   - The same-section shortcut at `kernel/src/vmofam.rs:1103` also has to check the uid: today it compares tags only.
   - Inside a section, `Vmos`'s own methods keep taking `r.id: u64`. Within one held family lock nothing else can free and reuse the
     slot, so one check at the section's open holds for the whole section. Parent and child links (`Vmo::parent`, `children`) stay bare
     ids, for the same reason. Write this on `MemAccess::fam` as the rule.
   - **One exception, `MemAccess::family_of(r)`.** It reaches the family the ref's tag names **now**, with no uid check. It is only for
     an operation whose own key never repeats, so reaching another family is a no-op there. Today that is `look_abandon`: the looks are
     removed by the thread id, and thread ids never repeat (CNT1). Name it in that method's comment, and use it nowhere else.
3. **Convert the holders.** Every field and argument listed under *Today* becomes a `VmoRef`, along with whatever else the compiler names
   once the `u64` forms are gone:
   - `KObj::Vmo(VmoRef)`; the region record and `MapRef`; `PagerNeed`; `swap::Io` and `Area::window_vmo`; `FenceSleeper`;
     `StrangerKey`; the section-to-section records; the process's stacks; the loader's list; the I/O domain's mapping record and
     `ksys`'s iodomain helpers; `RangeCall`.
   - Matches that compare VMOs compare the whole `VmoRef` (derived `Eq`), so a later VMO in the same place never matches. That covers
     `swap::Area::find_read` and `busy`, `kcore::fence::collect`, the pager wait list's `(vmo, page)` match and the `r.vmo == vmo`
     matches in `aspace.rs` (`:8055`, `:8068`, `:9108`, `:9152`).
   - A `VmoRef` that came from a strong holder always passes the check, so those paths behave as today.
   - **Do not add a uid-to-VMO index.**
4. **Shared futex keys.**
   - `Key::Shared { vmo: VmoRef, offset }`. Implement `PartialEq`, `Eq`, `Ord` and `Hash` by hand, on `(vmo.uid, offset)` only, so two
     keys are equal exactly when uid and offset are.
   - `bucket_of` hashes `vmo.uid`.
   - `Mapped` carries the `VmoRef` from the region, and `key_of` builds the key from it. The `fault-futex-key-pid` control keeps
     working: it ORs the pid into the offset.
   - The PI owner-died path (`waits.rs:649`) passes the `VmoRef` to `futex_pi_word_of_owner`, which resolves through `fam(r)`. A
     mismatch is "no word found", which that path already handles: the next lock poisons it.
   - `Key` grows by 8 bytes. Check that nothing sized in `kcore::futex` or `pifutex` assumes its old size (a `const` assert or a
     packed record); `grep -n "size_of::<Key>" kcore`.
5. **References in the same PR.**
   - INVARIANTS: **CNT1**: add "a VMO's uid (`Vmo::uid`) is a 64-bit counter taken in per-hart blocks, refused at `u64::MAX - 2^20`;
     the VMO's place is VID2's". **F3 (b)**: "a shared key is the VMO's uid, which is never used again (CNT1), so a key never comes
     to name another VMO".
   - SYSCALLS: the futex SHARED paragraph (`docs/reference/SYSCALLS.md:1165`): "The VMO is named by its uid, a 64-bit number the
     kernel never reuses (CNT1)".
   - The module docs of `kcore::vmofam`, `kernel/src/vmofam.rs` (the paragraph on how a family is found) and `kcore::futex`'s `Key`.
   - `scripts/check_docs.py`'s atomics row for `kernel/src/vmofam.rs` (`:715`) gains `VMO_UIDS` (`Relaxed`: only uniqueness matters,
     no data is published by it).

## Acceptance check (written first)

- Host, `kcore/tests/vmo_ref.rs` (new):
  - in `Families`, a `VmoRef` with a live id and a uid it never had resolves as gone: `pages`, `release`, `read` and `decommit` all
    answer as for a released VMO, and the live VMO is untouched;
  - the same in `Single`;
  - a SNAPSHOT child and its hidden node have consecutive uids, and every uid made is distinct (1,000 creations of mixed kinds).

  Fails today, because the type does not exist; write it against the new API and watch it fail to compile, then fail.
- Host, `kcore::futex` model (`futex_model`): two shared keys with equal `id` and `offset` and different `uid` never meet (a wake on
  one wakes no sleeper of the other); equal `uid` and `offset` with different `id` meet. Mutation check: hash and compare on `id`
  instead of `uid`, and the test must fail.
- Host, `kcore/src/swap.rs` tests: an `Io` whose VMO was released and whose `VmoRef` now mismatches. `out_done` returns `Kept` and
  frees the slot, and touches no VMO. `find_read` with a different uid at the same id finds nothing.
- Kernel, uid source: a `klock` or `kcore` unit test of the block logic (a host double of the per-hart cursor): two harts' uids
  never collide across refills, `n = 2` never straddles a block, and the refusal comes at the limit with nothing changed.
- The suite's shared-futex tests (`shared_futex_wakes_across_processes`, `a_cloned_shared_region_shares_its_futex`,
  `futex_wake_counts_and_fifo`, `shared_futex_takes_no_global_lock`) and `kcore/tests/futex_shared_concurrency` (loom) pass
  unchanged at the epic gate.

## Review and gates

Fable review, own PR: futex keys, the fault path and swap. No new lock take (VID0's principles). If one turns up, the lock census rule
applies and the PR says so. The engineer runs the new host tests once, targeted. The suite runs at the epic gate.
