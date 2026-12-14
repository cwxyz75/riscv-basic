//! The table against a reference (a map from number to state), and the lifetime of the objects its entries share.

use fdtable::{claim, Error, Table};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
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

#[test]
fn claim_takes_the_lowest_free_slot_and_makes_chunks_on_demand() {
    static POOL: [[AtomicU32; 4]; 3] = [const { [const { AtomicU32::new(0) }; 4] }; 3];
    let mut made = 0;
    let take = |made: &mut usize| {
        claim(
            3,
            4,
            |c| {
                *made = (*made).max(c + 1);
                Some(&POOL[c][..])
            },
            |s: &AtomicU32| {
                s.compare_exchange(0, 1, Ordering::SeqCst, Ordering::SeqCst)
                    .is_ok()
            },
        )
    };
    for i in 0..12 {
        assert_eq!(take(&mut made), Some(i));
        assert_eq!(made, i / 4 + 1);
    }
    assert_eq!(take(&mut made), None);
    POOL[1][2].store(0, Ordering::SeqCst);
    assert_eq!(take(&mut made), Some(6));
    // a chunk that cannot be made ends the search
    assert_eq!(
        claim(3, 4, |_| None::<&'static [AtomicU32]>, |_| true),
        None
    );
}
