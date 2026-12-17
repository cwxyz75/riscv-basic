---
id: NR4
kind: slice
title: "vmo_create_child SNAPSHOT: the prepare pays for both shapes the attach may need and the attach takes the one that applies; the attach waits for a holder that came in the gap; no RETRY"
area: kernel
horizon: long
complexity: M
change_risk: M
epic: no-retry
blocked_by: [NR2]
refs: [NR0, NR2, OD419, COW3, VID5, T207, SYSCALLS, CONCURRENCY]
---

## Today

- `vmo_create_child` with SNAPSHOT runs in three steps.
  1. `child_prepare` (`ksys/src/proc.rs:2988`) decides, through `snapshot_reuse` (`kcore/src/aspace.rs:4567`), whether the child can
     hang under the source's existing hidden parent ("reuse") or needs a new hidden node ("new"). Reuse requires that the source has
     no entry of its own (holes count), that the window fits inside `inherit`, and that the parent is hidden. It then reserves and pays
     for that one choice only (`child_reserve`, :4740):
     - reuse: a slot in the hidden parent's `children`;
     - new: a two-entry stash, the hidden node's floor (`pages.div_ceil(CHUNK)`) and its frames.
  2. The family's section **ends** so the child's kernel object can be made (`child_object`, proc.rs:3135), because `OBJ` comes before
     `VMO`.
  3. `child_attach_paid` (aspace.rs:4819) checks the choice again, at :4836-4842, with `prepared_new != new_now`. If it changed, it
     releases the object and answers RETRY (`child_attach_in`, proc.rs:3100-3116).
- **What makes the choice change in the gap.** A fault, a `vmo_write` or a `vmo_commit` on another hart can give the source its first
  own entry. A change can also take its last one away.
- **The attach checks neither holder.** `child_attach_paid` checks neither `busy` nor `walking`, so a decommit that begins in the gap
  goes unseen, and the SNAPSHOT fence is then raised on a range-held VMO. `clone_attach` (proc.rs:3600-3613) calls `child_attach`
  with no re-choice check at all.

## The change

1. **Prepare for both shapes.** In `child_prepare`, reserve and charge for the larger shape ("new": the stash, the hidden floor and the
   frames), **and** reserve one slot in the hidden parent's `children` if a hidden parent exists. Reservations are cheap, and the
   unused one is given back at the attach.
   - The extra charge is the hidden node's floor and frames. They are refunded at once when the attach reuses, in the same hold, so
     the job sees them for the length of one object creation.
   - If the extra charge does not fit (QUOTA or NO_MEMORY), fall back to preparing only the shape chosen now. If the attach then
     needs the other shape, it does step 3's bounded redo.
2. **The attach takes the shape that applies now**, under the family lock in the attach hold:
   - If it needs reuse, take the `children` slot, then refund the floor and frames and release the stash.
   - If it needs new, take the stash and the charge, then release the `children` slot.
   - All of this is bookkeeping on things already reserved. It allocates nothing and cannot fail.
3. **Fallback redo, when only one shape was prepared and the other is needed.** Do the missing reservation in the attach hold if it
   is allocation-free (a `children` slot that `reserve_n` already covers). Otherwise release everything and redo prepare, object and
   attach **inside the call**. This is a loop in the kernel, not a RETRY: each round follows a change to the source made by another
   call. Put an `irq::window()` between rounds. A kill or the source's destruction ends it. The loop ends because a round fails only
   if the source's own-entry state flipped in a gap of one object creation while the job was too tight for both shapes.
4. **The attach checks the holder.** If the source (or a reused hidden parent) has a holder in `child_attach_paid` (NR2's `Holder`),
   release the object and post the holder's need. Remake the call after the holder ends, through NR2's remake loop. Nothing has
   changed by then, so a remake is correct.
5. **`clone_attach`** gets the same check and the same two-shape attach.
   - It is reached from `process_clone_region` with SNAPSHOT (`clone_source`, proc.rs:3826-3858; `clone_grown`, :3476).
   - First confirm whether a section ends between `clone_source` and `clone_attach`. If none does, write that down in a comment and
     a `debug_assert!` that the choice did not change.
6. **Coordination with VID5** (shallow snapshots copy at most 16 own pages in the unfence section). VID5 changes what "reuse" means
   for a source with a few own pages. Whichever lands second adapts the two-shape attach to the other's shapes. If VID5 has merged to
   `main` when this starts, read `SnapshotPlan` and treat `Copy` as a third shape with its own reservation, the copy frames.

## Acceptance

- **Host:** `ksys/tests/proc_calls.rs`.
  - The five RETRY assertions for the SNAPSHOT re-choice become: a source that gains its first own entry between prepare and attach
    still yields a child, built the "new" way. The reverse case yields one built the "reuse" way.
  - Charges after the call equal a call made with no change in the gap.
  - Mutation check: skip the refund, and the charge check fails.
- **Host:** a job with room for only one shape, and the change in the gap. The redo loop runs once and succeeds.
- **Suite:** `a_snapshot_whose_source_changes_while_it_is_made_succeeds`.
  - One thread makes SNAPSHOT children in a loop while another writes the source's first page and decommits it, back and forth.
  - Every call succeeds or fails with QUOTA. No RETRY.
  - The `snapshot_child` helper (`suite.rs` ~:3361) stops expecting RETRY.
- **Docs:** SYSCALLS.md `vmo_create_child` and `process_clone_region` lose the SNAPSHOT RETRY sentence. Their work class says "made
  again inside the kernel when the source changes during the call".
