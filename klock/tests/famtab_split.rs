//! KLIM3 (OD407 (3)): the split of a VMO family's tag between its slot and its generation is chosen when the table is made, from the objects backstop
//! (`kcore::vmofam::index_bits_for`), between 20 bits of slot and 12 of generation (below 4 GiB of RAM) and 26 and 6 (256 GiB). Plain threads of control, one at
//! a time (the model checks of the table's races are `famtab_concurrency.rs`).
#![cfg(not(any(loom, shuttle)))]
use kcore::vmofam::{index_bits_for, max_families, tag_gen_max, MAX_INDEX_BITS, MIN_INDEX_BITS};
use klock::famtab::{Epoch, Fam, Famtab, Hdr};
use klock::{Class, Machine};

struct M;
impl Machine for M {
    fn irq_save() -> bool {
        true
    }
    fn irq_restore(_: bool) {}
    fn hart() -> usize {
        0
    }
    fn relax() {}
    fn acquired(_: Class, _: u32) {}
    fn released(_: Class, _: u32) {}
}

struct Cell {
    hdr: Hdr,
}
impl Fam for Cell {
    fn hdr(&self) -> &Hdr {
        &self.hdr
    }
}

/// An epoch with no other reader: a retired cell is freed at once.
struct Ep;
impl Epoch for Ep {
    fn read<R>(&self, f: impl FnOnce() -> R) -> R {
        f()
    }
    fn retire(&self, addr: usize) {
        self.free_now(addr);
    }
    fn free_now(&self, addr: usize) {
        // SAFETY: a cell made by `family` (a leaked box), freed once, by the last unpin of its dead family.
        drop(unsafe { Box::from_raw(addr as *mut Cell) });
    }
}

const CHUNK: usize = 256;

fn table(bits: u32) -> Famtab<M> {
    let families = max_families(bits);
    Famtab::new(1, CHUNK, families.div_ceil(CHUNK), families, bits)
}

/// A published family with its creator's pin: its slot, tag and cell address.
fn family(t: &Famtab<M>) -> (u32, u32, usize) {
    let (i, tag) = t.reserve().expect("room");
    let a = Box::into_raw(Box::new(Cell {
        hdr: Hdr::new(tag, 1),
    })) as usize;
    t.publish(i, a);
    (i, tag, a)
}

#[test]
fn the_split_follows_the_objects_backstop() {
    // 4 GiB of RAM (2^20 objects) and below: today's 20 / 12; 256 GiB (2^26): 26 / 6; in between, as many bits as count the objects
    assert_eq!(index_bits_for(0), MIN_INDEX_BITS);
    assert_eq!(index_bits_for(16384), MIN_INDEX_BITS);
    assert_eq!(index_bits_for((1 << 20) - 1), 20);
    assert_eq!(
        index_bits_for(1 << 20),
        21,
        "2^20 objects need 2^20 + 1 tags"
    );
    assert_eq!(index_bits_for(1 << 24), 25);
    assert_eq!(index_bits_for(1 << 26), MAX_INDEX_BITS);
    assert_eq!(index_bits_for(usize::MAX), MAX_INDEX_BITS);
    assert_eq!((max_families(20), tag_gen_max(20)), ((1 << 20) - 1, 4095));
    assert_eq!((max_families(26), tag_gen_max(26)), ((1 << 26) - 1, 63));
}

#[test]
fn index_bits_follow_the_backstop() {
    // a table made for 2^24 objects hands out more than 2^20 live families (it was clamped to 2^20 - 1 by a constant)
    let bits = index_bits_for(1 << 24);
    let t = table(bits);
    assert_eq!(t.index_bits(), 25);
    assert_eq!(t.max_families(), (1 << 25) - 1);
    let want = (1usize << 20) + 100;
    for n in 0..want {
        assert!(t.reserve().is_some(), "family {n} has a slot");
    }
    // a table of 20 bits stops below 2^20 (a chunk is made whole or not at all, and the last slot a tag can name is 2^20 - 2)
    let t = table(20);
    let mut n = 0usize;
    while t.reserve().is_some() {
        n += 1;
    }
    assert!(
        ((1 << 20) - CHUNK..1 << 20).contains(&n),
        "a table of 20 bits has {n} slots"
    );
}

#[test]
fn tags_round_trip_at_both_ends_of_the_split() {
    for bits in [MIN_INDEX_BITS, 23, MAX_INDEX_BITS] {
        let t = table(bits);
        let (top, gen) = (max_families(bits) as u32 - 1, tag_gen_max(bits));
        for (i, g) in [(0, 0), (1, 1), (top, 0), (0, gen), (top, gen)] {
            let tag = t.tag_of(i, g);
            assert_eq!(t.index_of(tag), Some(i), "bits {bits} slot {i}");
            assert_eq!(tag >> bits, g, "bits {bits} generation {g}");
        }
        assert_eq!(
            t.index_of(1 << bits),
            None,
            "a tag with no index (the void's)"
        );
        assert_eq!(
            t.tag_of(top, gen),
            u32::MAX,
            "the last slot at the last generation fills the 32 bits"
        );
    }
}

/// A table of exactly one slot (a chunk of one) at `bits` bits of slot.
fn one_slot_table(bits: u32) -> Famtab<M> {
    Famtab::new(1, 1, 1, 1, bits)
}

/// Make a family in the table's only slot, then end it (the creator's pin and the one `remove_family` took are given back): its tag.
fn make_and_remove(t: &Famtab<M>) -> u32 {
    let (i, tag, a) = family(t);
    assert_eq!(i, 0, "the one slot");
    assert_eq!(
        t.lookup::<Cell, _>(&Ep, tag),
        Some(a),
        "a lookup of the current tag pins the current family"
    );
    t.release::<Cell, _>(&Ep, a); // (the lookup's pin)
                                  // SAFETY: `a` is the cell `family` made, alive until its last pin goes.
    t.remove_family(unsafe { &*(a as *const Cell) });
    t.release::<Cell, _>(&Ep, a);
    t.release::<Cell, _>(&Ep, a);
    tag
}

/// VID2 (CNT1, OD415): a family slot's generation wraps and the slot is always reused. A table of one slot makes and removes 3 x (the generations + 1)
/// families, each succeeding; the tags repeat with the period of the generations, the slot never changes and no second slot is made. Both ends of the
/// split a boot can choose (20/12 and 26/6). Started at the last generation too (`ff=vmotag`): the first reuse is the wrap.
#[test]
fn a_slot_wraps_and_is_reused_at_both_splits() {
    for bits in [MIN_INDEX_BITS, MAX_INDEX_BITS] {
        let period = tag_gen_max(bits) as usize + 1;
        for first in [0, u32::MAX] {
            let t = one_slot_table(bits);
            t.set_first_generation(first); // (u32::MAX is clamped to the last generation)
            let tags: Vec<u32> = (0..3 * period).map(|_| make_and_remove(&t)).collect();
            assert_eq!(t.slots_made(), 1, "bits {bits}: no second slot was made");
            assert_eq!(t.live(), 0);
            for (n, tag) in tags.iter().enumerate() {
                assert_eq!(
                    *tag,
                    tags[n % period],
                    "bits {bits}: the tags repeat with the period of the generations"
                );
                assert_eq!(t.index_of(*tag), Some(0));
            }
            let distinct: std::collections::BTreeSet<_> = tags.iter().collect();
            assert_eq!(distinct.len(), period, "bits {bits}");
            if first != 0 {
                assert_eq!(tags[0] >> bits, tag_gen_max(bits), "starts at the last");
                assert_eq!(tags[1] >> bits, 0, "and the next is generation 0");
            }
        }
    }
}

/// VID2: after the wrap the old tag opens the later family of the slot, and a family that has gone is found by no tag.
#[test]
fn an_old_tag_opens_the_later_family_after_the_wrap() {
    let bits = MAX_INDEX_BITS;
    let t = one_slot_table(bits);
    let (_, tag_a, a) = family(&t);
    // SAFETY: as above.
    t.remove_family(unsafe { &*(a as *const Cell) });
    t.release::<Cell, _>(&Ep, a);
    t.release::<Cell, _>(&Ep, a);
    assert!(
        t.lookup::<Cell, _>(&Ep, tag_a).is_none(),
        "a tag of a family that has gone and whose slot is free opens nothing"
    );
    for _ in 0..tag_gen_max(bits) {
        make_and_remove(&t);
    }
    // the slot is now at A's generation again
    let (_, tag_b, b) = family(&t);
    assert_eq!(tag_b, tag_a, "the tag came round");
    assert_eq!(
        t.lookup::<Cell, _>(&Ep, tag_a),
        Some(b),
        "the old tag finds the later family (the caller's uid check turns that into gone)"
    );
    t.release::<Cell, _>(&Ep, b);
    // SAFETY: as above.
    t.remove_family(unsafe { &*(b as *const Cell) });
    t.release::<Cell, _>(&Ep, b);
    t.release::<Cell, _>(&Ep, b);
}
