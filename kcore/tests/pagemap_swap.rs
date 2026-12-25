//! T323: the swap slot in the page index. A page's entry is a frame, a hole, nothing, or **out on swap at slot n** (a tag in the 64-bit slot: bit 62
//! set, bit 63 clear, so it can be neither of the two reserved encodings `NONE` and `HOLE` (both have bit 63 set) nor a frame number (below 2^52)).
//! The rules held here: the tag round-trips for every slot number the encoding allows; `NONE` and `HOLE` keep their meaning; a swapped page is not a
//! frame (no frame count, no state, never touched, dirtied, swept or taken as a frame) but is an entry (it keeps its leaf, is found by the walk, and is
//! counted apart); `swap_out` and `swap_in` move a page between the two without allocating; and a random walk agrees with a model.
//! Every bound here is a count: no loop waits on anything.

use abi::status::Status;
use kcore::pagemap::{Entry, PageMap, SWAP_SLOT_MAX};
use std::collections::BTreeMap;

#[derive(Clone, Copy, PartialEq, Debug)]
enum M {
    Frame(u64),
    Hole,
    Swap(u64),
}

#[test]
fn the_tag_round_trips_and_leaves_none_and_hole_alone() {
    let mut m = PageMap::new();
    let slots = [
        0u64,
        1,
        63,
        64,
        4095,
        1 << 32,
        (1 << 52) - 1,
        1 << 52,
        SWAP_SLOT_MAX - 1,
    ];
    for (i, &s) in slots.iter().enumerate() {
        let page = i as u64 * 3;
        assert_eq!(m.insert_swap(page, s), Ok(()));
        assert_eq!(m.entry(page), Entry::Swap(s), "slot {s}");
        assert_eq!(m.swap_slot(page), Some(s));
        assert_eq!(m.get(page), None, "a swapped page has no frame");
        assert!(!m.contains(page));
    }
    assert_eq!(m.swapped(), slots.len());
    assert_eq!(m.len(), 0, "no frames");
    // the two reserved encodings are what they were
    m.insert_hole(100).unwrap();
    m.insert(101, 7).unwrap();
    assert_eq!(m.entry(100), Entry::Hole);
    assert_eq!(m.entry(101), Entry::Frame(7));
    assert_eq!(m.entry(102), Entry::None);
    assert_eq!(m.swap_slot(100), None);
    assert_eq!(m.swap_slot(101), None);
    assert_eq!(m.swap_slot(102), None);
    // a frame number near the top of what a frame can be (2^44: RVA23's 56-bit physical addresses, STR16 uses the bits above for the pager's mark) is a frame, not a slot
    m.insert(103, (1 << 44) - 1).unwrap();
    assert_eq!(m.entry(103), Entry::Frame((1 << 44) - 1));
    assert_eq!(m.swapped(), slots.len());
}

#[test]
fn a_slot_number_the_tag_cannot_hold_is_refused() {
    let mut m = PageMap::new();
    assert_eq!(m.insert_swap(0, SWAP_SLOT_MAX), Err(Status::InvalidArgs));
    assert_eq!(m.insert_swap(0, u64::MAX), Err(Status::InvalidArgs));
    assert_eq!(m.entry(0), Entry::None, "nothing changed");
    assert_eq!(m.leaf_count(), 0, "not even a leaf");
    assert_eq!(m.insert_swap(0, SWAP_SLOT_MAX - 1), Ok(()));
}

#[test]
fn a_swapped_page_is_not_a_frame_to_any_frame_walk() {
    let mut m = PageMap::new();
    m.insert(0, 500).unwrap();
    m.insert_swap(1, 9).unwrap();
    m.insert(2, 502).unwrap();
    m.insert_hole(3).unwrap();
    assert_eq!(m.count_frames_in(0, 4), 2);
    assert_eq!(m.state(1), None);
    assert!(!m.mark_dirty(1));
    assert!(!m.touch(1));
    assert!(!m.is_recent(1));
    assert_eq!(m.remove(1), None, "`remove` takes frames");
    assert_eq!(m.entry(1), Entry::Swap(9), "and leaves the slot");
    assert_eq!(m.next_entry_at_or_after(1), Some((1, Entry::Swap(9))));
    // `take_frames_in` takes frames and leaves holes and slots
    let mut out = [0u64; 8];
    let (n, next) = m.take_frames_in(0, 4, &mut out);
    assert_eq!((n, next, &out[..n]), (2, 4, &[500u64, 502][..]));
    assert_eq!(m.entry(1), Entry::Swap(9));
    assert_eq!(m.entry(3), Entry::Hole);
    // the sweep never names a swapped page
    let mut s = PageMap::new();
    s.insert_swap(5, 1).unwrap();
    assert_eq!(s.reclaim_scan(0), None);
    s.insert(6, 600).unwrap();
    let sc = s.reclaim_scan(0).unwrap();
    assert_eq!(
        sc.aged | sc.run.map_or(0, |(a, _)| 1 << (a - sc.base)),
        1 << 6
    );
    assert_eq!(s.entry(5), Entry::Swap(1));
}

#[test]
fn swap_out_and_swap_in_move_a_page_between_a_frame_and_a_slot() {
    let mut m = PageMap::new();
    m.insert(70, 1234).unwrap();
    m.mark_dirty(70);
    assert_eq!(m.len(), 1);
    // out: the frame is handed back (the caller frees it after the write is acknowledged), the slot is in the index, and what the bits said is gone
    assert_eq!(m.swap_out(70, 42), Some(1234));
    assert_eq!((m.len(), m.swapped()), (0, 1));
    assert_eq!(m.entry(70), Entry::Swap(42));
    assert_eq!(m.unclean_count(), 0);
    // out of something that is not a frame: refused, nothing changed
    assert_eq!(m.swap_out(70, 43), None);
    assert_eq!(m.swap_out(71, 43), None);
    m.insert_hole(72).unwrap();
    assert_eq!(m.swap_out(72, 44), None);
    assert_eq!(m.entry(72), Entry::Hole);
    assert_eq!(m.swap_out(70, SWAP_SLOT_MAX), None);
    assert_eq!(m.entry(70), Entry::Swap(42));
    // in: the slot is handed back, the frame is in the index and the page is used (it was just faulted)
    assert_eq!(m.swap_in(70, 777), Some(42));
    assert_eq!(m.entry(70), Entry::Frame(777));
    assert_eq!((m.len(), m.swapped()), (1, 0));
    assert!(m.is_recent(70));
    assert_eq!(m.swap_in(70, 778), None, "a frame is not a slot");
    assert_eq!(m.swap_in(71, 778), None);
    assert_eq!(m.entry(70), Entry::Frame(777));
}

#[test]
fn clear_and_make_hole_and_overwrite_say_what_they_removed() {
    let mut m = PageMap::new();
    m.insert_swap(1, 11).unwrap();
    m.insert_swap(2, 12).unwrap();
    m.insert_swap(3, 13).unwrap();
    assert_eq!(m.make_hole(1), None, "no frame came out");
    assert_eq!((m.entry(1), m.swapped()), (Entry::Hole, 2));
    assert_eq!(m.clear(2), Entry::Swap(12));
    assert_eq!((m.entry(2), m.swapped()), (Entry::None, 1));
    // an overwrite replaces the entry (the caller has taken the slot first: `swap_slot`) and keeps the counts
    m.insert(3, 99).unwrap();
    assert_eq!((m.entry(3), m.swapped(), m.len()), (Entry::Frame(99), 0, 1));
    m.insert_swap(3, 14).unwrap();
    assert_eq!((m.entry(3), m.swapped(), m.len()), (Entry::Swap(14), 1, 0));
    // the leaf goes with its last entry, a slot included
    assert_eq!(m.clear(3), Entry::Swap(14));
    assert_eq!(m.clear(1), Entry::Hole);
    assert_eq!((m.swapped(), m.leaf_count()), (0, 0));
}

#[test]
fn draining_hands_back_the_slots_too() {
    let mut m = PageMap::new();
    m.insert(0, 5).unwrap();
    m.insert_swap(1, 6).unwrap();
    m.insert_hole(2).unwrap();
    m.insert_swap(200, 7).unwrap();
    let (mut frames, mut slots) = (Vec::new(), Vec::new());
    m.drain_entries(|p| frames.push(p), |s| slots.push(s));
    assert_eq!(frames, [5]);
    assert_eq!(slots, [6, 7]);
    assert!(m.is_empty() && m.swapped() == 0 && m.leaf_count() == 0);
}

#[test]
fn a_leaf_a_removal_kept_takes_a_slot_with_no_new_leaf() {
    // (the failing allocator is `pagemap_sparse`'s harness, which also holds the swap case)
    let mut m = PageMap::new();
    m.insert(0, 5).unwrap();
    assert_eq!(m.remove_keeping(0, 1), Some(5));
    assert!(m.has_leaf(0));
    assert_eq!(m.insert_swap(1, 2), Ok(()));
    assert_eq!(m.leaf_count(), 1);
}

#[test]
fn random_walks_agree_with_a_model() {
    for seed in 1..=40u64 {
        let mut x = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
        let mut next = move || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        let mut m = PageMap::new();
        let mut o: BTreeMap<u64, M> = BTreeMap::new();
        for step in 0..1500 {
            let p = [0u64, 70, 4096, 1 << 20][(next() % 4) as usize] + next() % 130;
            match next() % 9 {
                0 | 1 => {
                    let f = (next() >> 20) % (1 << 40);
                    m.insert(p, f).unwrap();
                    o.insert(p, M::Frame(f));
                }
                2 => {
                    m.insert_hole(p).unwrap();
                    o.insert(p, M::Hole);
                }
                3 | 4 => {
                    let s = next() % SWAP_SLOT_MAX;
                    m.insert_swap(p, s).unwrap();
                    o.insert(p, M::Swap(s));
                }
                5 => {
                    let s = next() % SWAP_SLOT_MAX;
                    let want = match o.get(&p) {
                        Some(M::Frame(f)) => Some(*f),
                        _ => None,
                    };
                    assert_eq!(m.swap_out(p, s), want, "seed {seed} step {step}");
                    if want.is_some() {
                        o.insert(p, M::Swap(s));
                    }
                }
                6 => {
                    let f = (next() >> 20) % (1 << 40);
                    let want = match o.get(&p) {
                        Some(M::Swap(s)) => Some(*s),
                        _ => None,
                    };
                    assert_eq!(m.swap_in(p, f), want, "seed {seed} step {step}");
                    if want.is_some() {
                        o.insert(p, M::Frame(f));
                    }
                }
                7 => {
                    let want = match o.remove(&p) {
                        None => Entry::None,
                        Some(M::Hole) => Entry::Hole,
                        Some(M::Frame(f)) => Entry::Frame(f),
                        Some(M::Swap(s)) => Entry::Swap(s),
                    };
                    assert_eq!(m.clear(p), want, "seed {seed} step {step}");
                }
                _ => {
                    let want = match o.get(&p) {
                        Some(M::Frame(f)) => Some(*f),
                        _ => None,
                    };
                    assert_eq!(m.remove(p), want, "seed {seed} step {step}");
                    if want.is_some() {
                        o.remove(&p);
                    }
                }
            }
            if step % 25 == 0 {
                for &q in o.keys() {
                    let want = match o[&q] {
                        M::Frame(f) => Entry::Frame(f),
                        M::Hole => Entry::Hole,
                        M::Swap(s) => Entry::Swap(s),
                    };
                    assert_eq!(m.entry(q), want, "seed {seed} step {step} page {q}");
                }
                let frames = o.values().filter(|v| matches!(v, M::Frame(_))).count();
                let swapped = o.values().filter(|v| matches!(v, M::Swap(_))).count();
                assert_eq!((m.len(), m.swapped()), (frames, swapped), "seed {seed}");
                let chunks: std::collections::BTreeSet<u64> = o.keys().map(|k| k / 64).collect();
                assert_eq!(m.leaf_count(), chunks.len(), "seed {seed}");
            }
        }
    }
}
