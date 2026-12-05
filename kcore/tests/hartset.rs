//! `HartSet` and `AtomicHartSet` (KSC5, OD279) against a `BTreeSet<usize>` at the hart counts that matter: 1, 64 (one full word), 65 (the first hart of a
//! second word), 128 (two full words) and 4096 (the backstop). The negative control `fault-hartset-low-word` (a set that keeps only the harts below 64) fails
//! the 65, 128 and 4096 rows.
#![cfg(not(any(loom, shuttle)))]

use kcore::harts::{checked_count, words_for, AtomicHartSet, HartSet, TooManyHarts, MAX_HARTS};
use kcore::sync::Ordering::SeqCst;
use std::collections::BTreeSet;

const COUNTS: [usize; 5] = [1, 64, 65, 128, 4096];

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

/// Hart indices worth trying at a count: the edges of every word, and random ones.
fn probe(rng: &mut Rng, harts: usize) -> usize {
    match rng.below(4) {
        0 => {
            let w = rng.below(words_for(harts));
            let edge = [0, 1, 62, 63][rng.below(4)];
            (w * 64 + edge).min(harts - 1)
        }
        1 => harts - 1,
        _ => rng.below(harts),
    }
}

fn same(set: &HartSet, model: &BTreeSet<usize>, what: &str) {
    assert_eq!(set.count(), model.len(), "{what}: count");
    assert_eq!(set.is_empty(), model.is_empty(), "{what}: is_empty");
    assert_eq!(
        set.iter().collect::<Vec<_>>(),
        model.iter().copied().collect::<Vec<_>>(),
        "{what}: members, in order"
    );
    assert_eq!(set.first(), model.iter().next().copied(), "{what}: first");
}

#[test]
fn a_hart_set_is_a_btreeset() {
    for harts in COUNTS {
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15 ^ harts as u64);
        let mut set = HartSet::new(harts);
        let mut model = BTreeSet::new();
        for step in 0..3000 {
            let h = probe(&mut rng, harts);
            match rng.below(6) {
                0..=2 => assert_eq!(
                    set.insert(h),
                    model.insert(h),
                    "{harts} harts, step {step}: insert {h}"
                ),
                3 | 4 => assert_eq!(
                    set.remove(h),
                    model.remove(&h),
                    "{harts} harts, step {step}: remove {h}"
                ),
                _ => assert_eq!(
                    set.contains(h),
                    model.contains(&h),
                    "{harts} harts, step {step}: contains {h}"
                ),
            }
            if step % 50 == 0 {
                same(&set, &model, &format!("{harts} harts, step {step}"));
                for h in 0..harts.min(200) {
                    assert_eq!(
                        set.contains(h),
                        model.contains(&h),
                        "{harts} harts: contains {h}"
                    );
                }
            }
        }
        same(&set, &model, &format!("{harts} harts, end"));
        set.clear();
        assert!(set.is_empty());
        assert!(
            !set.contains(harts + 1000),
            "a hart past the size is not in the set"
        );
    }
}

#[test]
fn the_algebra_of_hart_sets_is_a_btreeset_s() {
    for harts in COUNTS {
        let mut rng = Rng(0xdead_beef ^ harts as u64);
        for _ in 0..40 {
            let (mut a, mut b) = (HartSet::new(harts), HartSet::new(harts));
            let (mut ma, mut mb) = (BTreeSet::new(), BTreeSet::new());
            for _ in 0..rng.below(2 * harts.min(100) + 1) {
                let (x, y) = (probe(&mut rng, harts), probe(&mut rng, harts));
                a.insert(x);
                ma.insert(x);
                b.insert(y);
                mb.insert(y);
            }
            let mut and = a.clone();
            and.intersect(&b);
            same(&and, &ma.intersection(&mb).copied().collect(), "intersect");
            let mut or = a.clone();
            or.union_with(&b);
            same(&or, &ma.union(&mb).copied().collect(), "union");
            let mut odd = a.clone();
            odd.retain(|h| h % 3 != 0);
            same(
                &odd,
                &ma.iter().copied().filter(|h| h % 3 != 0).collect(),
                "retain",
            );
        }
        same(&HartSet::full(harts), &(0..harts).collect(), "full");
        assert_eq!(
            HartSet::of(harts, [0, harts - 1]).count(),
            if harts == 1 { 1 } else { 2 }
        );
    }
}

#[test]
fn an_atomic_hart_set_is_a_btreeset() {
    for harts in COUNTS {
        let mut rng = Rng(0x1234_5678_9abc_def1 ^ harts as u64);
        let set = AtomicHartSet::new(harts);
        let other = AtomicHartSet::new(harts);
        let (mut model, mut model_other) = (BTreeSet::new(), BTreeSet::new());
        for step in 0..3000 {
            let h = probe(&mut rng, harts);
            match rng.below(7) {
                0..=2 => assert_eq!(
                    set.insert(h, SeqCst),
                    model.insert(h),
                    "{harts} harts, step {step}: insert {h}"
                ),
                3 | 4 => assert_eq!(
                    set.remove(h, SeqCst),
                    model.remove(&h),
                    "{harts} harts, step {step}: remove {h}"
                ),
                5 => {
                    other.insert(h, SeqCst);
                    model_other.insert(h);
                }
                _ => assert_eq!(
                    set.contains(h, SeqCst),
                    model.contains(&h),
                    "{harts} harts, step {step}: contains {h}"
                ),
            }
        }
        assert_eq!(set.count(SeqCst), model.len(), "{harts} harts: count");
        assert_eq!(set.is_empty(SeqCst), model.is_empty());
        assert_eq!(
            set.iter(SeqCst).collect::<Vec<_>>(),
            model.iter().copied().collect::<Vec<_>>(),
            "{harts} harts: members"
        );
        assert_eq!(
            set.iter_and(&other, SeqCst).collect::<Vec<_>>(),
            model
                .intersection(&model_other)
                .copied()
                .collect::<Vec<_>>(),
            "{harts} harts: members of both"
        );
        let snap = set.snapshot(SeqCst);
        same(&snap, &model, "snapshot");
        let copy = AtomicHartSet::new(harts);
        copy.store_from(&snap, SeqCst);
        assert_eq!(copy.snapshot(SeqCst), snap, "store_from");
        // a drain hands out every member once, lowest first, and leaves the set empty
        let mut taken = Vec::new();
        let n = set.drain(SeqCst, |h| taken.push(h));
        assert_eq!(n, model.len());
        assert_eq!(
            taken,
            model.iter().copied().collect::<Vec<_>>(),
            "{harts} harts: drained"
        );
        assert!(set.is_empty(SeqCst));
        assert_eq!(
            set.drain(SeqCst, |_| panic!("an empty set drains nothing")),
            0
        );
    }
}

#[test]
fn a_full_atomic_set_names_every_hart_and_only_those() {
    for harts in COUNTS {
        let s = AtomicHartSet::full(harts);
        assert_eq!(s.count(SeqCst), harts);
        assert!(s.contains(harts - 1, SeqCst));
        assert!(!s.contains(harts, SeqCst));
        assert_eq!(s.iter(SeqCst).last(), Some(harts - 1));
    }
}

#[test]
fn a_device_tree_with_more_than_4096_harts_is_refused() {
    assert_eq!(checked_count(1), Ok(1));
    assert_eq!(
        checked_count(0),
        Ok(1),
        "a tree that lists none still has the boot hart"
    );
    assert_eq!(checked_count(64), Ok(64));
    assert_eq!(checked_count(65), Ok(65));
    assert_eq!(checked_count(MAX_HARTS), Ok(4096));
    assert_eq!(checked_count(4097), Err(TooManyHarts { found: 4097 }));
    assert_eq!(checked_count(100_000), Err(TooManyHarts { found: 100_000 }));
    let said = TooManyHarts { found: 4097 }.to_string();
    assert!(
        said.contains("4097") && said.contains("4096"),
        "{said}: the message names both numbers"
    );
}

#[test]
fn a_set_made_for_a_count_holds_that_many_harts_and_no_more() {
    for harts in COUNTS {
        assert_eq!(HartSet::new(harts).words().len(), words_for(harts));
        assert_eq!(words_for(harts), harts.div_ceil(64));
    }
    assert_eq!(words_for(0), 0, "a set of no harts allocates nothing");
    let r = std::panic::catch_unwind(|| HartSet::new(64).insert(64));
    assert!(
        r.is_err(),
        "hart 64 is not in a set of 64 harts: a caller's bug is loud, never a dropped bit"
    );
}
