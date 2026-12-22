//! The step counts of the descriptor table's searches (LLIM4, OD408), at two sizes: the lowest free number is a bitmap search (the
//! words read are at most 2 plus one word of `full` for every 4,096 numbers, where the walk it replaces read about half the table).

use fdtable::Table;
use std::collections::BTreeSet;

fn rnd(s: &mut u64, n: u64) -> u64 {
    *s ^= *s << 13;
    *s ^= *s >> 7;
    *s ^= *s << 17;
    *s % n
}

fn lowest_is_a_bitmap_search(n: usize) {
    let mut t: Table<u32> = Table::new();
    for i in 0..n {
        assert_eq!(t.insert(0, 1 << 22, 0).ok(), Some(i));
    }
    // the reference: the free numbers below `n`, and the end
    let mut free: BTreeSet<usize> = BTreeSet::new();
    let mut s = 0x9E37_79B9_7F4A_7C15u64;
    let bound = |t: &Table<u32>| 2 + t.len().div_ceil(4096) as u64;
    for round in 0..10_000 {
        let k = rnd(&mut s, n as u64) as usize;
        if !free.contains(&k) {
            assert!(t.take(k).is_some());
            free.insert(k);
        }
        for _ in 0..2 {
            let want = free.iter().next().copied().unwrap_or(t.len());
            let before = t.steps();
            assert_eq!(t.insert(0, 1 << 22, 1).ok(), Some(want), "round {round}");
            assert!(
                t.steps() - before <= bound(&t),
                "{} words",
                t.steps() - before
            );
            free.remove(&want);
        }
        // the last number out and back: the table's end moves by one
        let last = t.len() - 1;
        if t.take(last).is_some() {
            free.insert(last);
            let want = *free.iter().next().unwrap();
            let before = t.steps();
            assert_eq!(t.insert(0, 1 << 22, 1).ok(), Some(want));
            assert!(t.steps() - before <= bound(&t));
            free.remove(&want);
        }
    }
    // F_DUPFD from the middle with everything below the end open: the free number is the end
    let mut t: Table<u32> = Table::new();
    for _ in 0..n {
        t.insert(0, 1 << 22, 0).ok().unwrap();
    }
    let before = t.steps();
    assert_eq!(t.insert(n / 2, 1 << 22, 1).ok(), Some(n));
    assert!(
        t.steps() - before <= bound(&t),
        "F_DUPFD read {} words",
        t.steps() - before
    );
    assert!(t.bits_agree());
}

#[test]
fn lowest_is_a_bitmap_search_at_10_000() {
    lowest_is_a_bitmap_search(10_000);
}

#[test]
fn lowest_is_a_bitmap_search_at_100_000() {
    lowest_is_a_bitmap_search(100_000);
}
