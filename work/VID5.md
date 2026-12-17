---
id: VID5
kind: slice
title: "A SNAPSHOT of a source with at most 16 pages of its own copies them into the child and hangs it under the existing hidden node, so a forking parent's chain stays about two links deep"
area: kernel
horizon: long
complexity: M
change_risk: H
epic: vmo-ids
blocked_by: [VID4]
refs: [VID0, VID4, OD418, T361, KERNEL-V1-SPEC, COW1, COW2, COW3, MM8, T335, OD213]
---

## Today

- A SNAPSHOT (`child_prepare`, `kcore/src/aspace.rs:4592`; `child_attach`, `:4871`; every `fork` through `process_clone_region`) moves
  the source's own pages into a **new hidden node** above it, unless the source has **no** page of its own and the window is inside what
  it inherits. In that case it reuses the source's hidden parent (`snapshot_reuse`, `:4567`).
- A parent that forks while its earlier children live always writes something between forks (its stack, a little heap), so every fork
  adds a link. The parent's chain is one link deeper for every live child.
- After VID4 this is no longer a limit, but every first touch the parent makes of a page it has not copied climbs that chain, sliced.
  Linux pays nothing here (fork copies page-table entries).
- The fence: `snapshot_fence` (`:4117`) marks source and child `WALK_SNAPSHOT` for the protect walk, and `snapshot_unfence` ends it
  in the walk's last section. While it is up, a write to a page neither owns is `FaultError::Fenced`. The child's handle and process are
  not reachable by user code until the call returns (a target being cloned cannot be started, KERNEL-V1-SPEC amendment of 2026-12-15).

## Solution

1. **When the shallow path applies.** `snapshot_reuse` gains a second case, `SnapshotPlan::Copy`. It applies when all of these hold:
   - the source's parent link is to a hidden node;
   - the window is inside what the source inherits;
   - the child is writable (a read-only child, OD213 (9), is charged nothing for its size and keeps today's path);
   - the source's own entries **inside the window** number at most `SHALLOW_COPY_PAGES = 16` (a bound on one call's work: a 64 KiB
     copy; listed with the other kept figures in VID0's text);
   - none of those entries is `Entry::Swap` (a swapped page would need a read; take the hidden path);
   - the source is not a pager's VMO (SNAPSHOT of those is refused today anyway).

   Count the own entries with the index's ordered iteration over the window (`committed.next_entry_at_or_after`), stopping at 17. That
   is bounded, with no scan of the whole index.
2. **`child_prepare` takes the frames.** For a Copy plan it allocates that many frames from the section's frame operations, as a
   copy-on-write fault takes one, and keeps them in the child's record until the attach.
   - They are covered by the child's charge: a writable child is charged its whole size at creation (OD192), so the copies are
     pages it has already paid for. No new charge.
   - If the frames cannot be had, the plan falls back to the hidden path, which needs none. A refusal changes nothing (the prepare
     contract).
   - Prepare still pays the hidden path's floor (`hidden_floor_paid`, `hidden_frames_paid`) **as today**, because the attach may have
     to take that path.
3. **`child_attach` decides again.** If the source's own entries in the window are still at most the frames prepared, and none is
   `Swap`:
   - the child is linked under the source's hidden parent, with the link offset `snapshot_reuse` computes;
   - **no hidden node is made**, and the hidden floor prepare paid is credited back;
   - for each of the source's own pages in the window, the child's index gets a **pending** entry (a new `Entry` kind, or a flag beside
     the frame, whichever keeps the record's size) that holds one of the prepared frames, not yet filled.

   Otherwise it takes the hidden path as today and frees the unused frames. Both paths bump the family's shape counter (VID4).
4. **The copy is made after the protect walk, in the unfence section.** `snapshot_unfence` (`:4129`), in the walk's last section,
   copies each pending page from the source's frame into its prepared frame and turns the pending entries into ordinary frames. That
   is at most 16 page copies in one section, a bounded hold. After the protect walk every mapping of the source is write-protected,
   so no store can race the copy. The snapshot's instant is the end of the protect walk, as it is on the hidden path today.
   - **While the fence is up**, a write fault on one of the source's own pages that is pending in the child answers
     `FaultError::Fenced`, as a write to a page neither owns does today. The source must not change the page before the copy.
     The fence's sleeper and priority lending (OMM2) are unchanged.
   - **After the fence**, a write fault on such a page, which the source owns and the protect walk made read-only, **upgrades the
     mapping in place**: no copy, since nobody else sees the frame. Check that the fault path already does this for an own page
     mapped read-only (the pager's write-protect dirty tracking, OD249, does the same). If it does not, add it, and name it in the PR.
   - A child that is never reached before the unfence never sees a pending entry. Assert that in debug builds: a lookup that finds a
     pending entry outside the fence is a bug.
5. **Reads through the source are unchanged.** It keeps its pages. The child sees its copies and, for every other page, the hidden
   node both hang under. COW1 holds: neither sees the other's later writes. COW2 holds: the copies are the child's pages, paid for by
   its charge, and the source's pages stay the source's.
6. **References.** INVARIANTS COW3 gains "a SNAPSHOT of a source with at most `SHALLOW_COPY_PAGES` own pages makes no hidden node: the
   child hangs beside the source with copies of those pages". SYSCALLS `process_clone_region` (`:914`): the sentence about live
   SNAPSHOT children adding a hidden node each time says what is true now (no limit; a fork after writing at most 16 pages adds no
   layer). KERNEL-V1-SPEC 4.3 as amended 2026-12-16 (fourth) already says this.

## Acceptance check (written first)

- Host, `kcore/tests/vmofamily_model.rs`: add the Copy plan as a step of the model (a source with 0 to 20 own pages snapshotted), checked
  by `audit_families` and the model's COW1 reference after every step. Mutation checks, each of which must fail the model: copy from
  the hidden node instead of the source; leave a pending entry after the unfence; skip the in-place upgrade.
- Host, `ksys/tests/family_walk_cost.rs`: a source that writes 3 pages, is snapshotted, and repeats 200 times with every child kept.
  The source's chain to its root stays at most 2 links (today it grows to 200), and a lookup of a page only the root holds costs at
  most 2 links. Fails today.
- Host: with 17 own pages the hidden path is taken. With the frames refused, the hidden path is taken and nothing leaks (the frame
  database's counts).
- Suite (QEMU, at the epic gate), `fork_while_writing_sees_one_instant` (new). One thread writes an aligned 8-byte counter, both halves
  equal, into a page as fast as it can while another thread forks 50 children. Each child reads the counter once, and must find both
  halves equal and the value between what the parent read just before and just after the fork. The parent's chain depth after 50
  forks (the VMO topic of `object_get_info`, or a `debug_stat` if no topic reports it: add the smallest such reading and name it in the
  PR) is at most 2.

## Review and gates

Fable review, own PR: the fork path, the fence and copy-on-write correctness. No new lock and no new take: the copy is made in the
unfence section, which already holds the family's lock. The engineer runs the new host tests once, targeted. The suite runs at the epic
gate.
