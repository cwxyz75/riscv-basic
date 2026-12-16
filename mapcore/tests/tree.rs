//! The arena tree against `BTreeMap`: 100,000 seeded random operations, the structure checked after every one.

use mapcore::tree::Tree;
use std::collections::BTreeMap;

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

/// `steps` random operations over keys `0..range`; `every` steps between full structure checks (1: after every step).
fn run(seed: u64, steps: usize, range: u64, every: usize) {
    let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
    let mut t: Tree<u64, u64> = Tree::new();
    let mut m: BTreeMap<u64, u64> = BTreeMap::new();
    for step in 0..steps {
        let k = rng.below(range);
        match rng.below(10) {
            0..=3 => {
                assert!(t.reserve(1));
                let v = rng.next();
                assert_eq!(t.insert(k, v), m.insert(k, v));
            }
            4..=6 => assert_eq!(t.remove(&k), m.remove(&k)),
            7 => {
                let want = m.range(..=k).next_back().map(|(a, b)| (*a, *b));
                assert_eq!(t.floor(&k).map(|(a, b)| (a, *b)), want);
                let want = m.range(k..).next().map(|(a, _)| *a);
                assert_eq!(t.ceil_idx(&k).map(|i| t.key_at(i)), want);
            }
            8 => {
                let want = m.range(k + 1..).next().map(|(a, b)| (*a, *b));
                let got = t
                    .find(&k)
                    .and_then(|i| t.next(i))
                    .map(|i| (t.key_at(i), *t.val_at(i)));
                if m.contains_key(&k) {
                    assert_eq!(got, want);
                } else {
                    assert!(t.find(&k).is_none());
                }
            }
            _ => {
                let want = m.range(..k).next_back().map(|(a, b)| (*a, *b));
                let got = t
                    .find(&k)
                    .and_then(|i| t.prev(i))
                    .map(|i| (t.key_at(i), *t.val_at(i)));
                if m.contains_key(&k) {
                    assert_eq!(got, want);
                }
            }
        }
        assert_eq!(t.len(), m.len());
        if step % every == 0 {
            t.check();
        }
    }
    t.check();
    let all: Vec<(u64, u64)> = t.iter().map(|(a, b)| (a, *b)).collect();
    let want: Vec<(u64, u64)> = m.iter().map(|(a, b)| (*a, *b)).collect();
    assert_eq!(all, want);
    assert_eq!(t.first().map(|i| t.key_at(i)), m.keys().next().copied());
    assert_eq!(t.last().map(|i| t.key_at(i)), m.keys().next_back().copied());
    let mut n = 0;
    for v in t.iter_mut() {
        *v = 1;
        n += 1;
    }
    assert_eq!(n, m.len());
}

#[test]
fn a_hundred_thousand_random_operations_agree_with_btreemap() {
    // a small key range: the tree grows and shrinks around a few hundred nodes, checked after every step
    run(1, 100_000, 300, 1);
}

#[test]
fn a_larger_tree_agrees_too() {
    run(2, 100_000, 20_000, 1000);
    run(3, 100_000, 2_000, 97);
}

#[test]
fn ascending_and_descending_inserts_stay_balanced() {
    let mut t: Tree<u32, u32> = Tree::new();
    assert!(t.reserve(5000));
    for k in 0..5000 {
        t.insert(k, k);
    }
    t.check();
    let mut t: Tree<u32, u32> = Tree::new();
    assert!(t.reserve(5000));
    for k in (0..5000).rev() {
        t.insert(k, k);
    }
    t.check();
}

#[test]
fn reserve_then_inserts_do_not_allocate() {
    let mut t: Tree<u64, u64> = Tree::new();
    assert!(t.reserve(100));
    let cap = t.capacity();
    for k in 0..100 {
        t.insert(k * 7919 % 1009, k);
    }
    assert_eq!(t.capacity(), cap);
    // removed nodes are reused: remove 60, then 60 inserts need no new room
    let keys: Vec<u64> = t.iter().map(|(k, _)| k).take(60).collect();
    for k in &keys {
        t.remove(k);
    }
    assert!(t.reserve(60));
    assert_eq!(t.capacity(), cap, "free nodes count towards the room");
    for k in 0..60 {
        t.insert(10_000 + k, k);
    }
    assert_eq!(t.capacity(), cap);
    t.check();
}
