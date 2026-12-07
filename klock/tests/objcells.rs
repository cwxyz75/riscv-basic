//! `klock::objcells::SpinCells` (OSP4): the kernel's store of object slots, on the host with no hooks (a take is a `try_lock`).

use kcore::object::{ObjId, Object, Slot, SlotCells};
use klock::aslock::HookMachine;
use klock::objcells::{SpinCells, BLOCK};

struct Plain;

impl Object for Plain {
    type Q = u64;
    fn held(&self, _out: &mut dyn FnMut(ObjId)) {}
}

fn cells() -> SpinCells<Plain, HookMachine> {
    SpinCells::new()
}

/// `n` vacant slots.
fn push_n(c: &SpinCells<Plain, HookMachine>, n: usize) {
    for _ in 0..n {
        c.push(Slot::vacant());
    }
}

#[test]
fn reserve_makes_room_and_push_counts_slots_across_blocks() {
    let c = cells();
    assert_eq!(c.len(), 0);
    c.reserve(3 * BLOCK + 1).unwrap();
    assert_eq!(c.len(), 0, "reserving makes cells, not slots");
    push_n(&c, 3 * BLOCK + 1);
    assert_eq!(c.len(), 3 * BLOCK + 1);
    // a push past the reserved room still works (the store makes the block)
    c.push(Slot::vacant());
    assert_eq!(c.len(), 3 * BLOCK + 2);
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
