//! The table of hold nodes (STR14) against a reference: random makes, removes and lookups on two harts' slots (a node made on one hart and retired from the other goes back to
//! its owner's slots through the remote stack), checked against a `BTreeMap`; a stale id never finds a later node; and **the work of a lookup is one place, however many nodes
//! are alive** (the count of places `get_probed` looks at at 1 and at 10,000 nodes). One thread of control: with no epoch domain installed a retired node is freed at once.
#![cfg(not(any(loom, shuttle)))]
use klock::holdtab::{HoldTab, CHUNK};
use klock::kdomain;
use klock::ptab::KernelRetire;
use klock::{Class, Machine};
use std::cell::Cell;
use std::collections::BTreeMap;

thread_local! {
    static HART: Cell<usize> = const { Cell::new(0) };
}

struct Host;
impl Machine for Host {
    fn irq_save() -> bool {
        true
    }
    fn irq_restore(_: bool) {}
    fn hart() -> usize {
        HART.with(|h| h.get())
    }
    fn relax() {}
    fn acquired(_: Class, _: u32) {}
    fn released(_: Class, _: u32) {}
}

type Tab = HoldTab<u64, Host, KernelRetire>;

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

fn on(h: usize) {
    HART.with(|x| x.set(h));
}

#[test]
fn random_operations_agree_with_a_reference_map() {
    let tab = Tab::new(2, 4 * CHUNK, KernelRetire);
    let mut reference: BTreeMap<u64, u64> = BTreeMap::new();
    let mut gone: Vec<u64> = Vec::new();
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    for step in 0..40_000u64 {
        match rng.next() % 5 {
            0..=2 => {
                on((rng.next() % 2) as usize);
                if reference.len() < 3 * CHUNK {
                    let id = tab.make(step).expect("room");
                    assert!(
                        reference.insert(id, step).is_none(),
                        "an id was given twice"
                    );
                }
            }
            3 => {
                // (retired from either hart: the owner's own, or a remote free)
                on((rng.next() % 2) as usize);
                if let Some((&id, _)) = reference
                    .iter()
                    .nth((rng.next() as usize) % reference.len().max(1))
                {
                    assert!(tab.remove(id));
                    reference.remove(&id);
                    gone.push(id);
                    assert!(!tab.remove(id), "a second retire of one id");
                }
            }
            _ => {
                let s = kdomain::pin();
                if let Some((&id, &v)) = reference
                    .iter()
                    .nth((rng.next() as usize) % reference.len().max(1))
                {
                    assert_eq!(tab.get(id, &s), Some(&v));
                }
                // a retired id finds nothing, even when its slot holds a later node
                if let Some(&id) = gone.get((rng.next() as usize) % gone.len().max(1)) {
                    assert!(tab.get(id, &s).is_none(), "a retired id found a node");
                }
            }
        }
        assert_eq!(tab.live(), reference.len());
    }
    let s = kdomain::pin();
    for (id, v) in &reference {
        assert_eq!(tab.get(*id, &s), Some(v));
    }
}

#[test]
fn a_full_table_refuses_a_make_and_changes_nothing() {
    let tab = Tab::new(1, CHUNK, KernelRetire);
    on(0);
    let ids: Vec<u64> = (0..CHUNK as u64)
        .map(|i| tab.make(i).expect("room"))
        .collect();
    assert!(tab.make(0).is_none(), "the table is full");
    assert_eq!(tab.live(), CHUNK);
    assert!(tab.remove(ids[3]));
    assert!(tab.make(77).is_some(), "a freed slot is made again");
    // a hart the table has no part for makes nothing
    on(5);
    assert!(tab.make(1).is_none());
    on(0);
}

#[test]
fn a_lookup_looks_at_one_place_however_many_nodes_there_are() {
    let tab = Tab::new(1, 20_000, KernelRetire);
    on(0);
    let first = tab.make(1).unwrap();
    let probes = |tab: &Tab, id: u64| {
        let s = kdomain::pin();
        let (v, n) = tab.get_probed(id, &s);
        assert!(v.is_some());
        n
    };
    let at_one = probes(&tab, first);
    let mut last = first;
    for i in 0..10_000u64 {
        last = tab.make(i).unwrap();
    }
    assert_eq!(tab.live(), 10_001);
    assert_eq!(
        probes(&tab, first),
        at_one,
        "the first node, at 10,000 nodes"
    );
    assert_eq!(probes(&tab, last), at_one, "the last node, at 10,000 nodes");
    assert_eq!(at_one, 1, "one place");
}
