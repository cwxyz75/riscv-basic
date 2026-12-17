---
id: VID2
kind: slice
title: "A VMO's place is reused: family tag slots and a family's VMO slots wrap their generations instead of retiring, a family holds up to 2^24 - 1 VMOs, and the smoke boots with every place wrapping"
area: kernel
horizon: long
complexity: M
change_risk: H
epic: vmo-ids
blocked_by: [VID1]
refs: [VID0, OD415, T360, KERNEL-V1-SPEC, INVARIANTS, CNT1, KLIM3, MLK3, T261, AB3]
---

## Today

Three places retire a slot at the end of its generations, all under CNT1:
- **The family tags.** `klock::famtab::Famtab::remove_family` (`klock/src/famtab.rs:342-360`) keeps a slot whose generation reached
  `gen_max()` out of the pool, counted in `retired`. The tag's generation has 6 to 12 bits, depending on KLIM3's split.
- **The host model of the tags.** `kcore::vmofam::FamSlots::free` (`kcore/src/vmofam.rs:402-418`) does the same, with its own
  `retired`.
- **A family's VMO slots.** `Vmos::end_slot` and `free_slot` (`kcore/src/aspace.rs:2028-2055`). The generation has 16 bits in a
  family (`FAMILY_GEN_MAX`) and 32 in a store of every VMO.
- A family's ids are `tag << 32 | gen << 16 | index + 1`, so `FAMILY_MAX_VMOS` is 65,535 (`aspace.rs:1554`), refused in `reserve_n`
  (`:1894`).
- **The tests.** `ff=vmogen:` and `ff=vmotag:` (`kernel/src/dtb.rs:260-288`, `kernel/src/vmofam.rs:325-345`) start the generations
  near their end. Only the soak target `os-ktest-counters-end` passes them (`Makefile:796`). The host tests
  `a_family_vmo_slot_starts_at_most_at_its_last_generation_and_retires` and `a_family_tag_slot_retires_at_the_end_of_its_generations`
  (`kcore/tests/counters_cnt1.rs:212-290`) pin the retirement.

After VID1, every holder of a VMO keeps a `VmoRef` and every resolution checks the uid, so a reused place is safe. This ticket reuses it.

## Solution

1. **Family tags wrap.**
   - In `Famtab::remove_family`, the next generation is `0` when `gen >= gen_max()` and `gen + 1` otherwise, and the slot always goes
     back to the pool with `self.pool.give(self, i)`.
   - Delete the `retired` field and `Famtab::retired()`. Fix whatever reads it (`grep -rn "retired()" kernel klock kcore`). If a
     `debug_stat` reports it, keep the number reading 0 and say in the PR which stat it was.
   - A tag stays nonzero at generation 0, because `make_tag` ORs in `index + 1`.
   - **What a stale tag can do now.** `lookup(tag)` may find a later family in the same slot with the same tag, and pin it. That is
     correct: the caller's `fam(r)` then finds no VMO with `r.uid` and opens the empty section (VID1). Rewrite the module doc's
     "never valid again" paragraph and the comment on `remove_family` to say so. The epoch argument (a cell is freed only two epochs
     after its last pin) is unchanged: wrapping changes which tag a slot shows, not when a cell is freed.
   - **The `VMO` lock instance.** The lock's instance is the tag (`kernel/src/vmofam.rs:101`), so a dying cell and a new cell can share
     one. `Class::Vmo` is never held twice (`kernel/src/lockcheck.rs:265`), so the checker does not care. Confirm that no counter or
     census row is keyed by the instance in a way that would merge the two, and write the finding as a comment at `FamCell::new`.
2. **`FamSlots` wraps** in the same way, and its `retired` goes. It is the host model the routing tests use, and it must agree with
   the table.
3. **A family's VMO slots wrap, and the split changes.**
   - `end_slot`: `slot.gen = if slot.gen == gen_max { 0 } else { slot.gen + 1 }`. `free_slot` always puts the slot on the free list,
     and the `retire` flag and its plumbing go.
   - The store of every VMO wraps its 32-bit generation the same way. No other code path retires.
   - The low half of a family's id becomes **8 bits of generation and 24 bits of index**:
     `id = tag << 32 | gen << 24 | (index + 1)`. Change `Vmos::id_at` (`aspace.rs:1857`), `SlotTable::id_parts` (`:1166`),
     `FAMILY_MAX_VMOS = 0xff_ffff` and `FAMILY_GEN_MAX = 0xff`, and the comment above them (`:1552`), which now says the figure is an
     encoding bound that quotas reach first (OD406, OD415 (5)).
   - Find any other decoding of the old layout with `grep -n ">> 16\|0xffff\|FAMILY_MAX_VMOS\|FAMILY_GEN_MAX" kcore/src kernel/src
     ksys/src`. Each hit is either a VMO id (change it) or something else (leave it). Say in the PR which hits were which.
   - Why the generation stays at all, at only 8 bits: it rejects most stale ids cheaply before the uid compare. The uid is what makes
     reuse correct; the generation is a fast path.
4. **The test hooks.**
   - `ff=vmogen:` now clamps to 8 bits, and its doc at `kernel/src/dtb.rs:260` says so. `ff=vmotag:` is unchanged (clamped to the
     split's last generation).
   - Their meaning changes from "reach retirement" to "reach the wrap".
   - Add `vmogen:0xff,vmotag:0xffffffff` to **`os-ktest-2`'s** `OS_BOOT_ARGS` (`Makefile:708`). Every family slot and every VMO slot
     then starts at its last generation and wraps at its first reuse, so the smoke's two-hart kernel-only boot runs the whole kernel
     suite with places being reused all the time. That boot is this ticket's QEMU acceptance.
   - Change `os-ktest-counters-end`'s `vmogen:0xfff0` to `vmogen:0xf0` (`Makefile:796`). That target is soak: edit it, do not run it.
5. **References in the same PR.**
   - INVARIANTS **CNT1**: "Object and handle slots ... are retired at their last generation. **A VMO's place wraps** (the family tags'
     slots, 6 to 12 bits of generation, and a family's VMO slots, 8 bits): a place is not an identifier; every holder holds the VMO's
     uid and every resolution checks it (VID1, OD415)". Its test column names the new host tests and `os-ktest-2`'s wrap.
   - `docs/reference/TEST-TOOLS.md`'s row for `os-ktest-2` gains the two `ff=` arguments.
   - The doc of `kcore::vmofam` (the `FamSlots` bullet) and of `klock::famtab` (the table bullet).

## Acceptance check (written first)

- Host, `kcore/tests/counters_cnt1.rs`: replace the two retirement tests with these.
  - `a_family_tag_slot_wraps_and_is_reused`, at `MIN_INDEX_BITS` and `MAX_INDEX_BITS`: a `FamSlots` whose only slot is used
    `3 * (tag_gen_max(bits) + 1)` times in turn. Every `alloc` succeeds, the tags repeat with period `tag_gen_max(bits) + 1`, and the
    slot index never changes. Fails today at the first exhaustion (the slot is retired, and a second slot is taken).
  - `a_family_vmo_slot_wraps_and_is_reused`: `Vmos::new_family` with `set_first_generation(0xfe)`, one VMO made and released 600 times
    with every creation succeeding. A `VmoRef` kept from the first creation, whose `id` equals a later VMO's (after 256 cycles),
    resolves as gone through `Families::fam` while the later VMO answers. Fails today (retired at the first wrap, so no id repeats).
  - `a_family_holds_more_than_65535_vmos`: one family's store with 70,000 VMOs placed (store only, `create` of one page, no frames
    committed), each reachable by its ref. Fails today at 65,536 with NO_MEMORY.
- Host, `klock/tests/famtab_split.rs` (beside its split tests): a `Famtab` with one slot at `MAX_INDEX_BITS` (6 bits of generation) makes and
  removes 200 families in turn. All succeed, `slots_made()` stays 1, and `lookup` of each current tag pins the current family. Fails
  today after 64.
- **Model check**, `klock/tests/famtab_concurrency.rs` (loom and shuttle): one slot with its generation set (by a test-only hook, as
  `set_first_generation`) so that the family made after A's removal gets **A's tag**. A lookup of A's tag races A's removal and B's
  publish. The outcomes are exactly {None, A pinned before it was dead, B pinned}. A's cell is never read after the epoch freed it, and
  `fault-famtab-free-early` must still fail.
- QEMU: `os-ktest-2` with the new arguments, at the epic gate (VID0's done line). Before VID2 it would fail as soon as a family slot
  retired at its first reuse and VMO creation started refusing. Run it once by hand (the target, two harts) before opening the PR,
  to see it pass with the wrap in place.

## Review and gates

Fable review, own PR: the famtab's lock-free table and the epoch argument. No lock is added or moved. If one is, the census rule
applies. The model checks above run once, targeted, before the PR. The suite runs at the epic gate.
