use shell_core::chains::Chains;
use std::collections::BTreeMap;

/// `n` descendants spread over 5 roots (a root `r` is pid `r`, descendants are numbered from 1000).
fn world(n: u32) -> Chains<u32, u64> {
    let mut c = Chains::new();
    for r in 1..=5 {
        c.insert_broker(r, r).ok().unwrap();
    }
    for i in 0..n {
        let id = 1000 + i;
        c.insert_desc(id, 1 + i % 5, u64::from(id)).ok().unwrap();
        c.insert_broker(id, id).ok().unwrap();
    }
    c
}

/// A lookup, a forget and the end of a chain of 3 cost the same entries with 10 descendants as with 5,000: a scan would grow with them.
#[test]
fn chains_find_and_forget_in_constant_steps() {
    let cost = |n: u32| {
        let mut c = world(n);
        // a chain of exactly 3 under a sixth root
        for i in 0..3 {
            c.insert_desc(900_000 + i, 6, 0).ok().unwrap();
        }
        let s0 = c.steps();
        assert!(c.broker(1000 + n / 2).is_some());
        let s1 = c.steps();
        assert_eq!(c.forget_desc(1000), Some(1000));
        let s2 = c.steps();
        assert_eq!(std::iter::from_fn(|| c.pop_chain(6)).count(), 3);
        let s3 = c.steps();
        (s1 - s0, s2 - s1, s3 - s2)
    };
    let (small, large) = (cost(10), cost(5000));
    assert_eq!(small, large, "the steps do not grow with the descendants");
    assert_eq!(small.2, 3, "ending a chain of 3 visits 3 entries");
}

#[test]
fn end_chain_takes_exactly_the_roots_descendants() {
    let mut seed = 0x9e3779b97f4a7c15u64;
    let mut rnd = move |m: u64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed % m
    };
    for _round in 0..20 {
        let mut c: Chains<u32, u64> = Chains::new();
        let mut reference: BTreeMap<u32, u32> = BTreeMap::new(); // id -> root
        for k in 0..400u32 {
            match rnd(3) {
                0 | 1 => {
                    let (id, root) = (rnd(200) as u32, 1 + rnd(7) as u32);
                    c.insert_desc(id, root, u64::from(k)).ok().unwrap();
                    reference.insert(id, root);
                }
                _ => {
                    let id = rnd(200) as u32;
                    assert_eq!(c.forget_desc(id).is_some(), reference.remove(&id).is_some());
                }
            }
        }
        for r in 1..=7u32 {
            let want: Vec<u32> = reference
                .iter()
                .filter(|(_, &root)| root == r)
                .map(|(&id, _)| id)
                .collect();
            assert_eq!(c.has_chain(r), !want.is_empty());
            let mut got: Vec<u32> = std::iter::from_fn(|| c.pop_chain(r))
                .map(|(id, _)| id)
                .collect();
            got.sort();
            assert_eq!(got, want, "root {r}");
            reference.retain(|_, root| *root != r);
            assert!(!c.has_chain(r) && c.pop_chain(r).is_none(), "none remain");
        }
        assert!(c.desc_ids().next().is_none());
    }
}

#[test]
fn brokers_are_found_by_pid_and_a_reinserted_one_is_the_same() {
    let mut c: Chains<&str, ()> = Chains::new();
    c.insert_broker(7, "a").ok().unwrap();
    assert_eq!(c.broker(7), Some(&"a"));
    let b = c.remove_broker(7).unwrap();
    assert!(c.broker(7).is_none() && !c.has_brokers());
    c.insert_broker(7, b).ok().unwrap();
    assert_eq!(c.broker_mut(7), Some(&mut "a"));
    // a descendant moved to another root leaves its old chain
    c.insert_desc(9, 1, ()).ok().unwrap();
    c.insert_desc(9, 2, ()).ok().unwrap();
    assert!(!c.has_chain(1) && c.has_chain(2));
    assert_eq!(c.root_of(9), Some(2));
    assert_eq!(c.chain(2).collect::<Vec<_>>(), [9]);
}
