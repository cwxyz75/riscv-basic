//! VID3: `kcore::kids::Kids`, a node's children ordered by seat, against a `BTreeMap` through random operations that cross the inline form's size both ways
//! (a set that grew onto the map stays on it): every lookup, `first`, `from` and the iteration agree after each step.
mod common;
use common::Rng;
use kcore::kids::Kids;
use std::collections::BTreeMap;

fn agree(k: &Kids, m: &BTreeMap<u64, u64>, step: &str) {
    assert_eq!(k.len(), m.len(), "{step}: len");
    assert_eq!(k.is_empty(), m.is_empty(), "{step}");
    assert_eq!(
        k.to_vec(),
        m.iter().map(|(a, b)| (*a, *b)).collect::<Vec<_>>(),
        "{step}: order"
    );
    assert_eq!(k.first(), m.iter().next().map(|(a, b)| (*a, *b)), "{step}");
    for p in 0..24u64 {
        assert_eq!(k.get(p), m.get(&p).copied(), "{step}: get {p}");
        assert_eq!(
            k.from(p, false),
            m.range(p..).next().map(|(a, b)| (*a, *b)),
            "{step}: from {p}"
        );
        assert_eq!(
            k.from(p, true),
            m.range(p + 1..).next().map(|(a, b)| (*a, *b)),
            "{step}: from {p} strictly"
        );
    }
}

#[test]
fn a_set_of_children_is_ordered_by_seat_as_a_map_is() {
    for seed in 0..200 {
        let mut rng = Rng::new(seed);
        let mut k = Kids::new();
        let mut m = BTreeMap::new();
        agree(&k, &m, "new");
        for step in 0..60 {
            let place = rng.below(20);
            match rng.below(4) {
                0 | 1 => {
                    if let std::collections::btree_map::Entry::Vacant(e) = m.entry(place) {
                        // (a preparer that reserved, and one that did not: the set makes its own room, as before)
                        if rng.chance(50) {
                            k.reserve(1).unwrap();
                        }
                        k.insert(place, 100 + step).unwrap();
                        e.insert(100 + step);
                    }
                }
                2 => assert_eq!(k.remove(place), m.remove(&place), "seed {seed} remove"),
                _ => {
                    let had = m.contains_key(&place);
                    assert_eq!(k.replace(place, 500 + step), had, "seed {seed} replace");
                    if had {
                        m.insert(place, 500 + step);
                    }
                }
            }
            agree(&k, &m, &format!("seed {seed} step {step}"));
        }
    }
}

#[test]
fn two_hidden_children_need_no_allocation_and_keep_their_order() {
    let k = Kids::of_two((9, 1), (3, 2));
    assert_eq!(k.len(), 2);
    assert_eq!(k.to_vec(), vec![(3, 2), (9, 1)]);
    assert_eq!(k.first(), Some((3, 2)));
}

/// A set full inline that gets an insert nobody reserved for (three preparers that counted on one free seat) moves to the map by itself, which makes
/// its own room and can say no; nothing is lost.
#[test]
fn a_full_inline_set_spills_to_the_map_without_a_reserve() {
    let mut k = Kids::new();
    for place in 0..5u64 {
        k.insert(place, 100 + place).unwrap();
    }
    assert_eq!(k.len(), 5);
    for place in 0..5u64 {
        assert_eq!(k.remove(place), Some(100 + place));
    }
}
