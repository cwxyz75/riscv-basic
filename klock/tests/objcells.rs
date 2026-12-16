//! `klock::objcells::SpinCells` (OSP4, OSP5): the kernel's store of object slots, on the host with no hooks (a take is a `try_lock`; one hart, 0; no
//! epoch domain, so a retired slot is free at once).

use kcore::object::{ObjId, Object, SlotCells};
use klock::aslock::HookMachine;
use klock::objcells::{top_words_for, SpinCells, BLOCK, HART_SLACK, MID, TOP};

struct Plain;

impl Object for Plain {
    type Q = u64;
    fn held(&self, _out: &mut dyn FnMut(ObjId)) {}
}

fn cells() -> SpinCells<Plain, HookMachine> {
    SpinCells::new()
}

/// Take `n` vacant slots (the store grows a block at a time as it needs).
fn push_n(c: &SpinCells<Plain, HookMachine>, n: usize) -> Vec<u32> {
    (0..n).map(|_| c.take_free().expect("a slot")).collect()
}

#[test]
fn takes_grow_the_table_a_block_at_a_time_and_hand_out_slots_in_order() {
    let c = cells();
    assert_eq!((c.len(), c.chunks()), (0, 0));
    let got = push_n(&c, 3 * BLOCK + 1);
    assert_eq!(
        got,
        (0..(3 * BLOCK + 1) as u32).collect::<Vec<_>>(),
        "lowest first"
    );
    assert_eq!(c.chunks(), 4, "one block per 64 slots, made as needed");
    assert_eq!(c.len(), 4 * BLOCK, "every slot of a made block counts");
    // a fresh slot holds nothing
    assert_eq!(c.published(got[5]), None);
}

#[test]
fn a_slot_given_back_is_the_next_one_handed_out_and_none_is_lost() {
    let c = cells();
    let got = push_n(&c, 100);
    // (the cache holds 32: a hundred gives drain batches to the shared list, and the takes come back last given first, through it)
    for &i in &got {
        c.give_free(i);
    }
    let again = push_n(&c, 100);
    let mut want = got.clone();
    want.reverse();
    assert_eq!(again, want, "last given, first taken, across the list");
    assert_eq!(c.chunks(), 2, "no block made for slots that came back");
    // (no epoch domain on the host: a retired slot is free at once)
    c.retire_free(again[0]);
    assert_eq!(c.take_free(), Some(again[0]));
}

#[test]
fn publish_and_marks_are_per_slot_and_lock_free() {
    let c = cells();
    push_n(&c, BLOCK + 2);
    let last = (BLOCK + 1) as u32;
    assert_eq!(c.published(last), None);
    c.publish(last, 7, true);
    assert_eq!(c.published(last), Some(7));
    assert_eq!(c.published(0), None, "another slot is untouched");
    c.publish(last, 8, false);
    assert_eq!(
        c.published(last),
        None,
        "a slot whose object went is not live"
    );
    assert_eq!(c.swap_mark(3, 5), 0);
    assert_eq!(c.mark(3), 5);
    assert_eq!(c.mark(4), 0);
    assert_eq!(
        c.published(10_000),
        None,
        "an index past the slots names nothing"
    );
}

#[test]
fn with_reaches_one_slot_and_with2_two_in_order() {
    let c = cells();
    push_n(&c, 2 * BLOCK);
    let (a, b) = (1u32, (BLOCK + 3) as u32);
    let mut ran = 0;
    c.with(a, &mut |_| ran += 1);
    assert_eq!(ran, 1);
    let mut ran = 0;
    c.with2(a, b, &mut |_, _| ran += 1);
    assert_eq!(ran, 1);
    let mut ran = 0;
    c.with(5_000, &mut |_| ran += 1);
    assert_eq!(ran, 0, "an index past the slots runs nothing");
    c.with_qcell(b, &mut |q| q.open(7, 9));
    let mut seen = None;
    c.with_qcell(b, &mut |q| seen = q.owner());
    assert_eq!(seen, Some(7), "the second lock keeps its stamp");
    // the second lock is a lock of its own: it can be taken under the slot's
    let mut out = 0;
    c.with(b, &mut |_| c.with_qcell(b, &mut |q| out = q.close()));
    assert_eq!(out, 9, "the second lock kept its value");
    c.with_qcell(b, &mut |q| seen = q.owner());
    assert_eq!(seen, None, "a closed cell names no object");
}

#[test]
#[should_panic(expected = "ascending order")]
fn a_pair_out_of_order_panics_in_every_build() {
    let c = cells();
    push_n(&c, 2);
    c.with2(1, 0, &mut |_, _| {});
}

#[test]
fn the_published_word_holds_the_generation_and_the_live_bit_together() {
    let c = cells();
    push_n(&c, 1);
    let last = kcore::object::GEN_LAST;
    c.publish(0, last, true);
    assert_eq!(
        c.published(0),
        Some(last),
        "the last generation is published whole"
    );
    c.publish(0, last.saturating_add(1), false);
    assert_eq!(c.published(0), None, "a retired slot is not live");
    c.publish(0, 0, true);
    assert_eq!(c.published(0), Some(0));
}

#[test]
#[should_panic(expected = "taken twice")]
fn a_second_take_of_a_slot_panics_on_the_host() {
    let c = cells();
    push_n(&c, 1);
    c.with(0, &mut |_| c.with(0, &mut |_| {}));
}

/// Who pays for a chunk (KERNEL-V1-SPEC 4.7 and its amendment of 2026-11-30 (3)): a cell that holds an object is that object's body, charged to its job
/// at its size class with the object (`kcore::ipc::OBJECT_BYTES`, credited when it is destroyed), so the charge must cover the whole cell; a free cell
/// is the kernel heap's room, the kernel's own charge against the commit (`Own::Heap`). The kernel checks the same at build time (`user::ObjCells`).
#[test]
fn an_objects_charge_covers_its_whole_cell() {
    let cell = SpinCells::<kcore::ipc::KObj, HookMachine>::cell_bytes() as u64;
    assert!(
        cell <= kcore::ipc::OBJECT_BYTES,
        "a cell of {cell} bytes, an object charged {}",
        kcore::ipc::OBJECT_BYTES
    );
}

/// KLIM3: the top array is sized from the objects backstop, so a store made for more than 2^26 objects accepts an index above 2^26 (the fixed 1024-word
/// array was the bound), and one made for few holds only what the backstop and the caches' slack need.
#[test]
fn a_store_is_sized_for_the_objects_it_was_made_for() {
    assert_eq!(
        SpinCells::<Plain, HookMachine>::new().capacity(),
        BLOCK * MID * TOP,
        "the host's default is 2^26"
    );
    let big = SpinCells::<Plain, HookMachine>::with_capacity(1, 1 << 27);
    assert!(
        big.capacity() > 1 << 26,
        "2^27 objects fit: {}",
        big.capacity()
    );
    assert!(big.capacity() >= 1 << 27);
    assert_eq!(
        big.capacity(),
        top_words_for((1 << 27) + HART_SLACK) * MID * BLOCK
    );
    // a huge machine: the top array stops one block short of what a 32-bit slot index names (`u32::MAX` is the pool's NIL)
    let huge = SpinCells::<Plain, HookMachine>::with_capacity(1, usize::MAX);
    assert_eq!(huge.capacity(), (1usize << 32) - BLOCK * MID);
    // a small machine: the objects, the harts' slack and one more word
    let small = SpinCells::<Plain, HookMachine>::with_capacity(1, 65_536);
    assert_eq!(
        small.capacity(),
        top_words_for(65_536 + HART_SLACK) * MID * BLOCK
    );
    let more_harts = SpinCells::<Plain, HookMachine>::with_capacity(16, 65_536);
    assert!(
        more_harts.capacity() > small.capacity(),
        "every hart's slack is room"
    );
}

/// KLIM3: the refusal of a block reads the stored size, not a constant.
#[test]
fn a_store_made_for_few_objects_refuses_a_block_past_its_top_array() {
    let c = SpinCells::<Plain, HookMachine>::with_capacity(1, 1);
    let room = c.capacity();
    assert_eq!(room, top_words_for(1 + HART_SLACK) * MID * BLOCK);
    let mut last = 0;
    for _ in 0..room {
        last = c.take_free().expect("a slot within the capacity");
    }
    assert_eq!(last as usize, room - 1);
    assert_eq!(c.take_free(), None, "no block past the top array");
    assert_eq!(c.published(room as u32), None);
}
