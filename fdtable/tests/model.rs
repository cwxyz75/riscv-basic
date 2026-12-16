//! The table against a reference (a map from number to state), and the lifetime of the objects its entries share.

use fdtable::{Error, Table};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

/// An object that counts its drops.
struct Object(Arc<AtomicUsize>);

impl Drop for Object {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

#[test]
fn an_object_lives_while_one_descriptor_holds_it() {
    let drops = Arc::new(AtomicUsize::new(0));
    let mut t: Table<Arc<Object>> = Table::new();
    let a = t
        .insert(0, 8, Arc::new(Object(drops.clone())))
        .ok()
        .unwrap();
    let b = t.insert(0, 8, t.get(a).unwrap().clone()).ok().unwrap();
    let c = t.replace(5, 8, t.get(a).unwrap().clone()).ok().unwrap();
    assert!(c.is_none());
    // a lookup in progress holds it too
    let held = t.get(b).unwrap().clone();
    for fd in [a, b, 5] {
        drop(t.take(fd).unwrap());
        assert_eq!(drops.load(Ordering::SeqCst), 0);
    }
    assert!(t.get(a).is_none() && t.take(a).is_none());
    drop(held);
    assert_eq!(drops.load(Ordering::SeqCst), 1);
}

#[test]
fn dup2_gives_back_what_was_there() {
    let drops = Arc::new(AtomicUsize::new(0));
    let mut t: Table<Arc<Object>> = Table::new();
    for _ in 0..2 {
        t.insert(0, 8, Arc::new(Object(drops.clone())))
            .ok()
            .unwrap();
    }
    let old = t.replace(1, 8, t.get(0).unwrap().clone()).ok().unwrap();
    // nothing is dropped until the caller drops it (outside the table's lock)
    assert_eq!(drops.load(Ordering::SeqCst), 0);
    drop(old);
    assert_eq!(drops.load(Ordering::SeqCst), 1);
    assert!(Arc::ptr_eq(t.get(0).unwrap(), t.get(1).unwrap()));
}

#[test]
fn it_grows_to_the_limit_and_no_further() {
    let mut t: Table<u32> = Table::new();
    assert!(t.is_empty());
    for i in 0..2000 {
        assert_eq!(t.insert(0, 4096, i).ok(), Some(i as usize));
    }
    assert_eq!(t.len(), 2000);
    // a lowered limit keeps what is open and makes nothing above it
    assert_eq!(t.insert(0, 64, 9).unwrap_err(), (Error::Full, 9));
    assert_eq!(t.get(1999), Some(&1999));
    t.take(10);
    assert_eq!(t.insert(0, 64, 9).ok(), Some(10));
    assert_eq!(t.replace(100, 64, 9).unwrap_err(), (Error::OutOfRange, 9));
    assert_eq!(t.insert(3000, 4096, 9).ok(), Some(3000));
    assert_eq!(t.insert(3000, 3001, 9).unwrap_err().0, Error::Full);
    assert_eq!(t.insert(0, 4096, 9).ok(), Some(2000));
}

#[test]
fn a_reserved_number_is_not_open_and_not_taken() {
    let mut t: Table<u32> = Table::new();
    let r = t.reserve(4).unwrap();
    assert_eq!(r, 0);
    assert!(t.get(0).is_none() && t.take(0).is_none());
    assert_eq!(t.insert(0, 4, 1).ok(), Some(1));
    assert_eq!(t.replace(0, 4, 2).unwrap_err(), (Error::Busy, 2));
    // a vfork child's copy has no reservation
    let mut child = t.duplicate().unwrap();
    assert_eq!(child.insert(0, 4, 5).ok(), Some(0));
    assert_eq!(child.get(1), Some(&1));
    t.fill(0, 7);
    assert_eq!(t.get(0), Some(&7));
    let r = t.reserve(4).unwrap();
    t.cancel(r);
    assert_eq!(t.insert(0, 4, 3).ok(), Some(r));
    t.reserve(4).unwrap();
    assert_eq!(t.reserve(4), Err(Error::Full));
}

/// A step's choice from a seeded generator.
fn rnd(s: &mut u64, n: u64) -> u64 {
    *s ^= *s << 13;
    *s ^= *s >> 7;
    *s ^= *s << 17;
    *s % n
}

#[test]
fn agrees_with_a_reference() {
    // the reference: the numbers in use; `None` is a reservation
    for seed in 1..200u64 {
        let mut s = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        let mut t: Table<u64> = Table::new();
        let mut model: BTreeMap<usize, Option<u64>> = BTreeMap::new();
        for step in 0..400u64 {
            let limit = 1 + rnd(&mut s, 24) as usize;
            let fd = rnd(&mut s, 24) as usize;
            let lowest = |m: &BTreeMap<usize, Option<u64>>, from: usize| {
                (from..).find(|i| !m.contains_key(i)).unwrap()
            };
            match rnd(&mut s, 6) {
                0 => {
                    let want = lowest(&model, fd);
                    let got = t.insert(fd, limit, step);
                    if want < limit {
                        assert_eq!(got.ok(), Some(want), "seed {seed} step {step}");
                        model.insert(want, Some(step));
                    } else {
                        assert_eq!(got.unwrap_err().0, Error::Full, "seed {seed} step {step}");
                    }
                }
                1 => {
                    let want = lowest(&model, 0);
                    let got = t.reserve(limit);
                    if want < limit {
                        assert_eq!(got, Ok(want), "seed {seed} step {step}");
                        model.insert(want, None);
                    } else {
                        assert_eq!(got, Err(Error::Full), "seed {seed} step {step}");
                    }
                }
                2 => {
                    if model.get(&fd) == Some(&None) {
                        if step % 2 == 0 {
                            t.fill(fd, step);
                            model.insert(fd, Some(step));
                        } else {
                            t.cancel(fd);
                            model.remove(&fd);
                        }
                    }
                }
                3 => {
                    let got = t.replace(fd, limit, step);
                    match (fd < limit, model.get(&fd)) {
                        (false, _) => assert_eq!(got.unwrap_err().0, Error::OutOfRange),
                        (true, Some(None)) => assert_eq!(got.unwrap_err().0, Error::Busy),
                        (true, old) => {
                            assert_eq!(got.ok(), Some(old.copied().flatten()));
                            model.insert(fd, Some(step));
                        }
                    }
                }
                _ => {
                    let want = model.get(&fd).copied().flatten();
                    assert_eq!(t.take(fd), want, "seed {seed} step {step}");
                    if want.is_some() {
                        model.remove(&fd);
                    }
                }
            }
            for i in 0..26 {
                assert_eq!(t.get(i).copied(), model.get(&i).copied().flatten());
            }
        }
    }
}

/// 100,000 random steps against a plain `Vec<bool>` reference (in use or not) and a vector of what is reserved; after every step the
/// bitmaps are recomputed from the slots and compared.
#[test]
fn the_bitmaps_follow_a_long_random_run() {
    for (base, spread, limit) in [(0usize, 300u64, 700usize), (4096 - 70, 140, 9000)] {
        random_run(base, spread, limit);
    }
}

fn random_run(base: usize, spread: u64, limit: usize) {
    let mut s = 0x2545_F491_4F6C_DD1Du64;
    let mut t: Table<u64> = Table::new();
    let mut used: Vec<bool> = Vec::new();
    let mut reserved: Vec<bool> = Vec::new();
    let at = |v: &mut Vec<bool>, i: usize| {
        if v.len() <= i {
            v.resize(i + 1, false);
        }
    };
    // (the second run starts with everything below its base open, so that it works across the 4,096 boundary of one `full` word)
    for i in 0..base {
        assert_eq!(t.insert(0, limit, 0).ok(), Some(i));
        at(&mut used, i);
        used[i] = true;
    }
    for step in 0..100_000u64 {
        // numbers cluster near the bottom, with a long tail over 300 (several words)
        let fd = base
            + if rnd(&mut s, 8) == 0 {
                rnd(&mut s, spread) as usize
            } else {
                rnd(&mut s, 70) as usize
            };
        match rnd(&mut s, 8) {
            0 | 1 => {
                let want = (fd..)
                    .find(|&i| !used.get(i).copied().unwrap_or(false))
                    .unwrap();
                if want >= limit {
                    assert_eq!(t.insert(fd, limit, step).unwrap_err().0, Error::Full);
                } else {
                    assert_eq!(t.insert(fd, limit, step).ok(), Some(want), "step {step}");
                    at(&mut used, want);
                    used[want] = true;
                }
            }
            2 => {
                let want = (0..)
                    .find(|&i| !used.get(i).copied().unwrap_or(false))
                    .unwrap();
                if want >= limit {
                    assert_eq!(t.reserve(limit), Err(Error::Full));
                } else {
                    assert_eq!(t.reserve(limit), Ok(want), "step {step}");
                    at(&mut used, want);
                    at(&mut reserved, want);
                    used[want] = true;
                    reserved[want] = true;
                }
            }
            3 => {
                if reserved.get(fd).copied().unwrap_or(false) {
                    if step % 2 == 0 {
                        t.fill(fd, step);
                    } else {
                        t.cancel(fd);
                        used[fd] = false;
                    }
                    reserved[fd] = false;
                }
            }
            4 => {
                let busy = reserved.get(fd).copied().unwrap_or(false);
                let got = t.replace(fd, limit, step);
                if busy {
                    assert_eq!(got.unwrap_err().0, Error::Busy);
                } else {
                    let was = used.get(fd).copied().unwrap_or(false);
                    assert_eq!(got.unwrap().is_some(), was);
                    at(&mut used, fd);
                    used[fd] = true;
                }
            }
            5 => {
                if step % 997 == 0 {
                    let d = t.duplicate().unwrap();
                    assert!(d.bits_agree());
                    // the copy has no reservation
                    for (i, r) in reserved.iter().enumerate() {
                        if *r {
                            assert!(d.get(i).is_none());
                        }
                    }
                }
            }
            _ => {
                let open = used.get(fd).copied().unwrap_or(false)
                    && !reserved.get(fd).copied().unwrap_or(false);
                assert_eq!(t.take(fd).is_some(), open, "step {step}");
                if open {
                    used[fd] = false;
                }
            }
        }
        assert!(t.bits_agree(), "step {step}");
    }
}
