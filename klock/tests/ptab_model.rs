//! OLF1: the process table's writers, per shard, against a `BTreeMap`: inserts and removes from several threads keep every bucket sorted, so
//! `next_at_or_after` walks the table in order, and a lookup answers as the map does. A removed record is taken back by value after the wait.

use klock::ptab::{KernelRetire, ProcTab, Quiesce, Section};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

std::thread_local! {
    static HART: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Each writing thread is a hart of its own (the lock names its holder by hart).
struct M;
impl klock::Machine for M {
    fn irq_save() -> bool {
        false
    }
    fn irq_restore(_: bool) {}
    fn hart() -> usize {
        HART.with(std::cell::Cell::get)
    }
    fn relax() {
        std::thread::yield_now();
    }
    fn acquired(_: klock::Class, _: u32) {}
    fn released(_: klock::Class, _: u32) {}
}

type Tab = ProcTab<u64, M, KernelRetire>;

struct Pin;
// SAFETY: the test removes nothing while it holds a reference found under this (each thread looks only at its own pids while others write, and
// with no epoch domain installed a removed record is freed only when its `Removed` is dropped by the thread that owns the pid).
unsafe impl Section for Pin {}

struct NoWait;
impl Quiesce for NoWait {
    fn grace_begin(&mut self) -> Option<u64> {
        None
    }
    fn grace_over(&mut self, _: Option<u64>) -> bool {
        true
    }
    fn pause(&mut self, _: u64) {}
}

fn walk(tab: &Tab) -> Vec<u64> {
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(v) = tab.shared().next_at_or_after(from, &Pin) {
        out.push(*v / 10);
        from = *v / 10 + 1;
    }
    out
}

fn step(tab: &Tab, model: &mut BTreeMap<u64, u64>, pid: u64, add: bool) {
    if add && !model.contains_key(&pid) {
        tab.insert(pid, pid * 10, Tab::room().unwrap());
        model.insert(pid, pid * 10);
    } else if !add {
        let got = tab
            .remove(pid)
            .map(|r| r.reclaim(&mut NoWait, 1).ok().unwrap());
        assert_eq!(got, model.remove(&pid));
    }
    assert_eq!(
        tab.shared().head(pid, &Pin).copied(),
        model.get(&pid).copied()
    );
}

#[test]
fn the_table_against_a_map() {
    for seed in 1..200u64 {
        let tab = Tab::new(1 + (seed % 8) as usize, KernelRetire);
        let mut model = BTreeMap::new();
        let mut x = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
        for _ in 0..400 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            step(&tab, &mut model, 1 + x % 200, (x >> 32) % 5 < 3);
        }
        assert_eq!(tab.shared().count(), model.len(), "seed {seed}");
        assert_eq!(walk(&tab), model.keys().copied().collect::<Vec<_>>());
    }
}

/// Writers on several threads, each with its own pids (spread over the same shards and buckets): the shard locks keep the lists whole and sorted.
#[test]
fn writers_in_the_same_shards() {
    let tab = Arc::new(Tab::new(2, KernelRetire));
    let all = Arc::new(Mutex::new(BTreeMap::new()));
    let threads: Vec<_> = (0..4u64)
        .map(|t| {
            let (tab, all) = (tab.clone(), all.clone());
            std::thread::spawn(move || {
                HART.with(|h| h.set(t as usize + 1));
                let mut model = BTreeMap::new();
                for i in 0..3000u64 {
                    let pid = 1 + t + 4 * ((i * 7 + t) % 97);
                    if i % 3 != 2 && !model.contains_key(&pid) {
                        tab.insert(pid, pid * 10, Tab::room().unwrap());
                        model.insert(pid, pid * 10);
                    } else if model.remove(&pid).is_some() {
                        // (dropped, not waited for: nothing holds a reference to this thread's pid)
                        std::mem::forget(tab.remove(pid).expect("there"));
                    }
                }
                all.lock().unwrap().append(&mut model);
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }
    let model = all.lock().unwrap();
    assert_eq!(tab.shared().count(), model.len());
    assert_eq!(walk(&tab), model.keys().copied().collect::<Vec<_>>());
}
