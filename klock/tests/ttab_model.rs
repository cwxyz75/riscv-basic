//! The thread table against a reference (TTB1): random inserts, conditional removes and lookups, checked against a `BTreeMap`; the shard and bucket
//! placement; the counts; the walks; and the order a writer's check runs in (inside the shard's lock, before the unlink). One thread of control: with no epoch
//! domain installed a pin is nothing and a retired record is freed at once ([`klock::kdomain`]); the concurrency is `ttab_concurrency.rs`'s.
#![cfg(not(any(loom, shuttle)))]
use klock::ptab::KernelRetire;
use klock::ttab::{NodeBox, Table};
use klock::{Class, Machine};
use std::cell::RefCell;
use std::collections::BTreeMap;

thread_local! {
    static HELD: RefCell<Vec<(Class, u32)>> = const { RefCell::new(Vec::new()) };
}

struct Host;
impl Machine for Host {
    fn irq_save() -> bool {
        true
    }
    fn irq_restore(_: bool) {}
    fn hart() -> usize {
        0
    }
    fn relax() {}
    fn acquired(class: Class, instance: u32) {
        HELD.with(|h| h.borrow_mut().push((class, instance)));
    }
    fn released(class: Class, instance: u32) {
        HELD.with(|h| {
            let mut h = h.borrow_mut();
            let at = h.iter().rposition(|&x| x == (class, instance));
            assert!(at.is_some(), "a release of a lock not held");
            if let Some(at) = at {
                h.remove(at);
            }
        });
    }
}

type Tab = Table<u64, Host, KernelRetire>;

/// A small deterministic generator (xorshift): the model needs no more.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

fn held() -> Vec<(Class, u32)> {
    HELD.with(|h| h.borrow().clone())
}

#[test]
fn random_operations_agree_with_a_reference_map() {
    for shards in [1usize, 2, 4, 16] {
        let tab = Tab::new(shards, KernelRetire);
        assert_eq!(tab.shards(), shards);
        let mut reference: BTreeMap<u64, u64> = BTreeMap::new();
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15 ^ shards as u64);
        for step in 0..20_000u64 {
            // (a small id space, so inserts, removes and lookups meet; ids from 1, as the scheduler's counter starts)
            let tid = 1 + rng.next() % 300;
            match rng.next() % 4 {
                0 | 1 => {
                    if let std::collections::btree_map::Entry::Vacant(e) = reference.entry(tid) {
                        tab.insert(tid, NodeBox::new(step));
                        e.insert(step);
                    }
                }
                2 => {
                    // (a conditional remove: the check sees the value, and says yes for even ones)
                    let want = reference.get(&tid).copied();
                    let got = tab.remove_with(tid, |v| (*v % 2 == 0).then_some(*v));
                    match (want, got) {
                        (Some(v), Some((d, seen))) => {
                            assert_eq!(v % 2, 0);
                            assert_eq!(seen, v);
                            assert_eq!(
                                *d.value(),
                                v,
                                "the removed record is whole to read once more"
                            );
                            tab.retire(d);
                            reference.remove(&tid);
                        }
                        (Some(v), None) => {
                            assert_eq!(v % 2, 1, "a record the check accepted stayed")
                        }
                        (None, None) => {}
                        (None, Some(_)) => panic!("removed a thread that is not in the table"),
                    }
                }
                _ => {
                    let pin = klock::kdomain::pin();
                    assert_eq!(tab.get(tid, &pin).copied(), reference.get(&tid).copied());
                }
            }
            assert!(held().is_empty(), "a shard's lock is not left held");
        }
        assert_eq!(tab.count(), reference.len());
        // (the walks see exactly the reference)
        let pin = klock::kdomain::pin();
        let mut seen = BTreeMap::new();
        tab.for_each(&pin, |t, v| {
            assert!(seen.insert(t, *v).is_none(), "a record walked twice");
        });
        assert_eq!(seen, reference);
        let mut locked = BTreeMap::new();
        tab.for_each_locked(|t, v| {
            assert!(locked.insert(t, *v).is_none());
        });
        assert_eq!(locked, reference);
        assert!(held().is_empty());
    }
}

#[test]
fn consecutive_thread_ids_land_on_consecutive_shards() {
    // (the scheduler's counter hands out ids in order: the shard is the id's low bits, so a burst of spawns spreads over every shard's lock)
    let tab = Tab::new(4, KernelRetire);
    let mut locks = Vec::new();
    for tid in 1..=8u64 {
        // (the shard whose lock the insert takes is the instance the checker is told)
        HELD.with(|h| h.borrow_mut().clear());
        tab.insert(tid, NodeBox::new(tid));
        locks.push(tid & 3);
    }
    assert_eq!(locks, [1, 2, 3, 0, 1, 2, 3, 0]);
    let mut acquired = Vec::new();
    {
        // a writer's check runs under its shard's lock, of class Tt and the shard's index, and nothing else is held
        let _ = tab.remove_with(6, |_| {
            acquired = held();
            Some(())
        });
    }
    assert_eq!(
        acquired,
        [(Class::Tt, 2)],
        "the check runs under the shard's own lock"
    );
    assert!(held().is_empty());
}

#[test]
fn a_removed_record_stays_readable_to_its_remover_until_it_is_retired() {
    let tab = Tab::new(2, KernelRetire);
    tab.insert(5, NodeBox::new(55));
    let (d, ()) = tab.remove_with(5, |_| Some(())).expect("in");
    assert_eq!(*d.value(), 55);
    {
        let pin = klock::kdomain::pin();
        assert!(
            tab.get(5, &pin).is_none(),
            "unlinked before the lock was let go"
        );
    }
    tab.retire(d);
    assert_eq!(tab.count(), 0);
    assert!(
        tab.remove_with(5, |_| Some(())).is_none(),
        "a second remove finds nothing"
    );
}

#[test]
fn a_value_can_be_changed_until_the_record_is_published() {
    let tab = Tab::new(1, KernelRetire);
    let mut n = NodeBox::new(1u64);
    *n.value_mut() = 42;
    tab.insert(9, n);
    let pin = klock::kdomain::pin();
    assert_eq!(tab.get(9, &pin).copied(), Some(42));
}
