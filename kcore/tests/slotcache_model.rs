//! MLK4: the per-hart cache of free kernel-stack slots (`kcore::slotcache`) over the slot set (`kcore::kslots::SlotSet`), as the kernel builds it: the
//! shared side is the set under its lock (a take counted), the admission of stacks is the atomic `Admission`.
//!
//! * **No double hand-out**: every slot is out with a stack, in a cache, or on the set's free list or unmapped list, never two; a slot's poison count goes with it.
//! * **Takes per batch**: a thread's creation and its reap on one hart take the set's lock only when a cache runs empty or full; on two harts, once a batch.
//! * **Tight mode** (the caches are emptied and a slot goes straight through) and **drains**: a flush returns every cached slot to the set, which then trims
//!   them as before.
//! * **Admission** counts are exact under several threads (`admission_is_exact_across_threads`).

use kcore::kslots::{Admission, Kind, Mapped, SlotPages, SlotSet};
use kcore::slotcache::{Slot, SlotCache, SlotShared, BATCH, CACHE_MAX};
use std::collections::BTreeSet;

mod common;
use common::Rng;

/// The machine side: every slot maps, nothing else is checked here (`kslots_model.rs` is the set's own oracle).
struct Pages;
impl SlotPages for Pages {
    fn map(&mut self, _: u32, _: bool) -> Mapped {
        Mapped::Yes
    }
    fn unmap(&mut self, _: u32, _: u32) {}
    fn flush(&mut self) {}
    fn release(&mut self) {}
}

/// The shared side: the set, each call one take of its lock (counted). `maps` is how many slots to make when the free list is empty (the kernel makes one in
/// its slow path, outside the cache; the model makes them here so the walk has slots).
struct Shared {
    set: SlotSet,
    takes: u64,
}

impl SlotShared for Shared {
    fn refill(&mut self, out: &mut [Slot]) -> usize {
        self.takes += 1;
        let mut n = 0;
        for slot in out.iter_mut() {
            match self.set.take_free() {
                Some(s) => {
                    *slot = s;
                    n += 1;
                }
                None => break,
            }
        }
        n
    }
    fn drain(&mut self, slots: &[Slot]) {
        self.takes += 1;
        for &(s, p) in slots {
            self.set.free(s, p);
        }
    }
}

fn shared(max: u32) -> Shared {
    Shared {
        set: SlotSet::new(max),
        takes: 0,
    }
}

/// A stack as the kernel takes it: a cached or free slot, else a mapped one.
fn stack(cache: &mut SlotCache, sh: &mut Shared) -> Option<Slot> {
    if let Some(s) = cache.alloc(sh) {
        return Some(s);
    }
    sh.set.take_mapped(&mut Pages).ok().map(|s| (s, 0))
}

#[test]
fn caches_and_set_account_for_every_slot_exactly() {
    const MAX: u32 = 60;
    for seed in 1..=30u64 {
        let mut sh = shared(MAX);
        let mut caches = [SlotCache::new(), SlotCache::new(), SlotCache::new()];
        let mut out: Vec<Vec<Slot>> = vec![Vec::new(); 3];
        let mut rng = Rng::new(seed);
        let mut tight = false;
        for step in 0..6000 {
            if step % 300 == 0 {
                tight = rng.next().is_multiple_of(3);
            }
            let c = (rng.next() % 3) as usize;
            if rng.next().is_multiple_of(2) {
                let got = if tight {
                    caches[c].alloc_direct(&mut sh)
                } else {
                    stack(&mut caches[c], &mut sh)
                };
                if let Some((s, p)) = got {
                    assert!(
                        out.iter().flatten().all(|&(q, _)| q != s),
                        "slot {s} handed out twice"
                    );
                    assert!(caches.iter().all(|c| c.held().iter().all(|&(q, _)| q != s)));
                    out[c].push((s, p));
                }
            } else if let Some((s, _)) = out[c].pop() {
                // (a poison count that goes with the slot: its slot number plus 100)
                let slot = (s, s + 100);
                let other = (rng.next() % 3) as usize;
                if tight {
                    caches[other].free_direct(slot, &mut sh);
                } else {
                    caches[other].free(slot, &mut sh);
                }
            }
            for cache in &caches {
                assert!(cache.len() <= CACHE_MAX);
                assert!(cache.held().iter().all(|&(s, p)| p == 0 || p == s + 100));
            }
            let cached: usize = caches.iter().map(|c| c.len()).sum();
            let user: usize = out.iter().map(|v| v.len()).sum();
            assert_eq!(
                sh.set.free_len() + cached + user,
                sh.set.next() as usize,
                "seed {seed} step {step}: every slot made is out, cached or free"
            );
        }
        for c in &mut caches {
            c.flush(&mut sh);
        }
        let user: usize = out.iter().map(|v| v.len()).sum();
        assert_eq!(sh.set.free_len() + user, sh.set.next() as usize);
        let free: BTreeSet<u32> = sh.set.free_slots().iter().map(|&(s, _)| s).collect();
        assert_eq!(free.len(), sh.set.free_len(), "no slot on the list twice");
    }
}

#[test]
fn a_thread_that_exits_and_one_that_starts_take_the_lock_once_per_batch() {
    let mut sh = shared(100);
    let mut c = SlotCache::new();
    // (some slots made and freed first, as a program's earlier threads do)
    let first: Vec<Slot> = (0..BATCH * 2)
        .map(|_| stack(&mut c, &mut sh).unwrap())
        .collect();
    for s in first {
        c.free(s, &mut sh);
    }
    let before = sh.takes;
    // 500 spawn and exit pairs on one hart: none
    for _ in 0..500 {
        let s = stack(&mut c, &mut sh).unwrap();
        c.free(s, &mut sh);
    }
    assert_eq!(sh.takes, before, "pairs on one hart take no lock");
    // spawn on one hart, exit (the reap) on another: a take a batch each way
    let (mut a, mut b) = (SlotCache::new(), SlotCache::new());
    let before = sh.takes;
    for _ in 0..500 {
        let s = stack(&mut a, &mut sh).unwrap();
        b.free(s, &mut sh);
    }
    let takes = sh.takes - before;
    assert!(
        takes <= 2 * (500 / BATCH as u64) + 8,
        "{takes} takes for 500 cross-hart pairs"
    );
}

#[test]
fn a_flush_gives_every_slot_back_to_the_set_to_trim() {
    let mut sh = shared(100);
    let mut c = SlotCache::new();
    let held: Vec<Slot> = (0..6).map(|_| stack(&mut c, &mut sh).unwrap()).collect();
    for s in held {
        c.free(s, &mut sh);
    }
    assert!(!c.is_empty());
    let free_before = sh.set.free_len();
    let n = c.len();
    c.flush(&mut sh);
    assert_eq!(c.len(), 0);
    assert_eq!(sh.set.free_len(), free_before + n);
}

#[test]
fn admission_is_exact_across_threads() {
    use std::sync::Arc;
    const USER: u32 = 300;
    const KERNEL: u32 = 7;
    let adm = Arc::new(Admission::with_caps(USER, KERNEL));
    let handles: Vec<_> = (0..6)
        .map(|t| {
            let adm = adm.clone();
            std::thread::spawn(move || {
                let (mut mine_u, mut mine_k) = (0u32, 0u32);
                for i in 0..2000 {
                    if (i + t) % 3 == 0 {
                        if adm.admit(Kind::Kernel) {
                            mine_k += 1;
                        }
                    } else if adm.admit(Kind::User) {
                        mine_u += 1;
                    }
                    if i % 5 == 0 && mine_u > 0 {
                        adm.release(Kind::User);
                        mine_u -= 1;
                    }
                    assert!(adm.out(Kind::User) <= USER && adm.out(Kind::Kernel) <= KERNEL);
                }
                (mine_u, mine_k)
            })
        })
        .collect();
    let (u, k) = handles
        .into_iter()
        .map(|h| h.join().unwrap())
        .fold((0, 0), |(a, b), (c, d)| (a + c, b + d));
    assert_eq!(
        adm.out(Kind::User),
        u,
        "the count is the sum of what the threads hold"
    );
    assert_eq!(adm.out(Kind::Kernel), k);
    assert!(u <= USER && k <= KERNEL);
}
