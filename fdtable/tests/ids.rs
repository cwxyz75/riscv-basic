//! `Ids` as `pthread_key_create` and `pthread_key_delete` drive it (LLIM2): the lowest freed id is reused, a second delete is
//! refused, and the work per create is logarithmic, at two sizes (the old `position` scan inspected about K / 2).

use fdtable::Ids;
use std::collections::BTreeSet;

fn drive(k: u32) {
    let mut ids = Ids::new();
    for want in 0..k {
        assert_eq!(ids.take(), Some(want));
    }
    // delete every third
    let mut freed = BTreeSet::new();
    for id in (0..k).step_by(3) {
        assert!(ids.give(id));
        assert!(!ids.give(id), "a second delete is EINVAL");
        freed.insert(id);
    }
    assert!(!ids.give(k + 7), "a key never made");
    let log = (k as f64).log2().ceil() as u64;
    let before = ids.steps();
    let again = k / 3;
    for _ in 0..again {
        let lowest = *freed.iter().next().unwrap();
        freed.remove(&lowest);
        let s = ids.steps();
        assert_eq!(ids.take(), Some(lowest), "the lowest freed key first");
        assert!(
            ids.steps() - s <= 2 + log,
            "a create inspected {} entries",
            ids.steps() - s
        );
    }
    assert!(ids.steps() - before <= again as u64 * (2 + log));
    // the freed ones are used up (K / 3 rounded up were freed): the next create is a new key, no search
    let s = ids.steps();
    let rest = freed.len() as u32;
    for _ in 0..rest {
        ids.take().unwrap();
    }
    assert_eq!(ids.take(), Some(k));
    assert!(ids.steps() - s <= (rest as u64 + 1) * (2 + log));
}

#[test]
fn ten_thousand_keys() {
    drive(10_000);
}

#[test]
fn a_hundred_thousand_keys() {
    drive(100_000);
}

#[test]
fn delete_then_create_reuses_lowest() {
    let mut ids = Ids::new();
    for _ in 0..5 {
        ids.take().unwrap();
    }
    assert!(ids.give(3) && ids.give(1) && ids.give(4));
    assert!(!ids.is_live(1));
    assert_eq!(ids.take(), Some(1));
    assert_eq!(ids.take(), Some(3));
    assert_eq!(ids.take(), Some(4));
    assert_eq!(ids.take(), Some(5));
}
