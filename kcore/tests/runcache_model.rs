//! MLK4: the per-hart cache of the heap's runs (`kcore::runcache`) against the leaf allocator it sits on, as an exact oracle, and the cached mark of a run's
//! record (`Record::cache_run`) that keeps a run from being freed twice or handed out twice.
//!
//! * **Every run is in exactly one place**: out with a user, in one of the caches, or free in the leaf; the frames add up after every step; nothing is handed out
//!   twice; a cache never holds more than its cap; the leaf's takes are counted and are at most one a batch of the operations that cause them.
//! * **Tight mode**: while the leaf says it is tight the caches are emptied and runs go straight through; the walk toggles it at random.
//! * **The mark**: a cached run's record says so, a second free of it (or a free with the wrong order) is refused where it is made, and the leaf refuses to take
//!   a cached run back until it is uncached (mutation: drop the `run_cached` check in `RunLeaf::give`, or let `cache_run` succeed twice, and these fail).

use kcore::frame::{Pfn, Record, RecordIndex};
use kcore::palloc::{Class, Palloc, RunLeaf};
use kcore::runcache::{batch, cap, RunCache, RunShared, MAX_FRAMES, ORDERS};
use std::collections::BTreeSet;

mod common;
use common::Rng;

fn records(n: usize) -> &'static [Record] {
    Box::leak(
        (0..n)
            .map(|_| Record::new())
            .collect::<Vec<_>>()
            .into_boxed_slice(),
    )
}

fn links(n: usize) -> &'static mut [kcore::buddy::Link] {
    Box::leak(vec![kcore::buddy::Link::default(); n].into_boxed_slice())
}

const BASE: Pfn = 1000;
const TOTAL: usize = 1024;

/// The shared side: the leaf, each call one take of its lock (counted), with the runs' records marked as the heap marks them.
struct Leaf {
    palloc: Palloc,
    recs: &'static [Record],
    takes: u64,
    index: RecordIndex,
}

impl Leaf {
    fn new() -> Leaf {
        let recs = records(TOTAL);
        Leaf {
            palloc: Palloc::with_ranges(&[(BASE, TOTAL)], links(TOTAL)).unwrap(),
            recs,
            takes: 0,
            index: RecordIndex::new(&[(BASE, TOTAL)], recs),
        }
    }
    fn run(&mut self) -> RunLeaf<'_> {
        RunLeaf {
            palloc: &mut self.palloc,
            records: self.recs,
        }
    }
}

impl RunShared for Leaf {
    fn refill(&mut self, order: usize, out: &mut [Pfn]) -> usize {
        self.takes += 1;
        let mut n = 0;
        for slot in out.iter_mut() {
            match self.run().take(order, Class::R) {
                Some(p) => {
                    // (every run a refill brings is marked cached; the one the caller gets loses the mark as it is handed out, `take`)
                    assert!(self.index.get(p).unwrap().cache_run(order));
                    *slot = p;
                    n += 1;
                }
                None => break,
            }
        }
        n
    }
    fn drain(&mut self, order: usize, runs: &[Pfn]) {
        self.takes += 1;
        for &p in runs {
            // (a cached run's mark goes before the leaf takes it back, as the kernel's drain does)
            assert!(
                self.index.get(p).unwrap().uncache_run(order),
                "run {p} drained but not cached"
            );
            assert!(self.run().give(p, order), "run {p} refused by the leaf");
        }
    }
    fn release(&mut self, order: usize, run: Pfn) {
        self.takes += 1;
        // (a run freed straight through was never marked cached; the leaf refuses one that is)
        assert!(self.run().give(run, order), "run {run} refused by the leaf");
    }
}

/// The kernel's free of a run: mark it cached first (refused if it is not a live run of that order), then put it in the cache.
fn give(
    cache: &mut RunCache,
    leaf: &mut Leaf,
    index: &RecordIndex,
    order: usize,
    pfn: Pfn,
) -> bool {
    if cap(order) == 0 {
        return leaf.run().give(pfn, order);
    }
    if !index.get(pfn).unwrap().cache_run(order) {
        return false;
    }
    assert!(cache.free(order, pfn, leaf));
    true
}

/// The kernel's allocation of a run: the cache's, whose mark goes as it is handed out.
fn take(cache: &mut RunCache, leaf: &mut Leaf, index: &RecordIndex, order: usize) -> Option<Pfn> {
    let p = cache.alloc(order, leaf)?;
    assert!(index.get(p).unwrap().uncache_run(order));
    Some(p)
}

#[test]
fn caches_and_leaf_account_for_every_run_exactly() {
    for seed in 1..=30u64 {
        let mut leaf = Leaf::new();
        let index = RecordIndex::new(&[(BASE, TOTAL)], leaf.recs);
        let mut caches = [RunCache::new(), RunCache::new(), RunCache::new()];
        let mut out: Vec<BTreeSet<(usize, Pfn)>> = vec![BTreeSet::new(); 3];
        let mut rng = Rng::new(seed);
        let mut tight = false;
        for step in 0..8000 {
            if step % 400 == 0 {
                tight = rng.next().is_multiple_of(3);
            }
            let c = (rng.next() % 3) as usize;
            let order = (rng.next() % ORDERS as u64) as usize;
            if rng.next().is_multiple_of(2) {
                let got = if tight {
                    let p = caches[c].alloc_direct(order, &mut leaf);
                    if let Some(p) = p {
                        assert!(index.get(p).unwrap().uncache_run(order));
                    }
                    p
                } else {
                    take(&mut caches[c], &mut leaf, &index, order)
                };
                if let Some(p) = got {
                    assert!(
                        out.iter().all(|s| !s.iter().any(|&(_, q)| q == p)),
                        "run {p} handed out twice"
                    );
                    assert!(
                        caches
                            .iter()
                            .all(|c| (0..ORDERS).all(|o| !c.held(o).contains(&p))),
                        "run {p} handed out while cached"
                    );
                    out[c].insert((order, p));
                }
            } else if let Some(&(o, p)) = out[c].iter().next() {
                out[c].remove(&(o, p));
                let other = (rng.next() % 3) as usize;
                if tight {
                    caches[other].free_direct(o, p, &mut leaf);
                } else {
                    assert!(give(&mut caches[other], &mut leaf, &index, o, p));
                    // (a second free of the same run is refused wherever the first went)
                    if cap(o) > 0 {
                        assert!(
                            !give(&mut caches[c], &mut leaf, &index, o, p),
                            "a double free was accepted"
                        );
                    }
                }
            }
            let cached: usize = caches.iter().map(|c| c.frames()).sum();
            let user: usize = out.iter().flatten().map(|&(o, _)| 1usize << o).sum();
            assert_eq!(
                leaf.palloc.free_count() + cached + user,
                TOTAL,
                "seed {seed} step {step}"
            );
            for c in &caches {
                assert!(c.frames() <= MAX_FRAMES);
                for o in 0..ORDERS {
                    assert!(c.len_of(o) <= cap(o));
                }
            }
        }
        for c in &mut caches {
            c.flush(&mut leaf);
        }
        let user: usize = out.iter().flatten().map(|&(o, _)| 1usize << o).sum();
        assert_eq!(leaf.palloc.free_count() + user, TOTAL);
        for s in &out {
            for &(o, p) in s {
                assert!(leaf.run().give(p, o));
            }
        }
        assert_eq!(leaf.palloc.free_count(), TOTAL);
    }
}

/// The leaf's lock is taken once per batch: a hart that allocates and frees runs of one order in a steady pattern takes it at most once per `batch` operations
/// that cross the cache's edge, and a pair of an allocation and its free on one hart takes it never after the first.
#[test]
fn takes_of_the_leaf_are_per_batch() {
    for order in 0..ORDERS {
        let mut leaf = Leaf::new();
        let index = RecordIndex::new(&[(BASE, TOTAL)], leaf.recs);
        let mut c = RunCache::new();
        // a pair, a thousand times: one refill for the first, none after
        for _ in 0..1000 {
            let p = take(&mut c, &mut leaf, &index, order).unwrap();
            assert!(give(&mut c, &mut leaf, &index, order, p));
        }
        assert_eq!(leaf.takes, 1, "order {order}: pairs on one hart");
        // a producer: a thousand allocations with the frees on another cache (as a channel's write and read on two harts): a take a batch each way
        let mut a = RunCache::new();
        let mut b = RunCache::new();
        let before = leaf.takes;
        let mut n = 0u64;
        for _ in 0..200 {
            match take(&mut a, &mut leaf, &index, order) {
                Some(p) => {
                    assert!(give(&mut b, &mut leaf, &index, order, p));
                    n += 1;
                }
                None => break,
            }
        }
        let bound = 2 * n / batch(order) as u64 + 4;
        assert!(
            leaf.takes - before <= bound,
            "order {order}: {} takes for {n} cross-hart pairs, more than {bound}",
            leaf.takes - before
        );
        a.flush(&mut leaf);
        b.flush(&mut leaf);
        c.flush(&mut leaf);
        assert_eq!(leaf.palloc.free_count(), TOTAL, "order {order}");
    }
}

#[test]
fn a_cached_run_is_marked_and_a_second_free_is_refused() {
    let mut leaf = Leaf::new();
    let index = RecordIndex::new(&[(BASE, TOTAL)], leaf.recs);
    let p = leaf.run().take(2, Class::R).unwrap();
    let rec = index.get(p).unwrap();
    assert_eq!(rec.run_order(), Some(2));
    assert!(!rec.run_cached());
    assert!(!rec.cache_run(3), "the wrong order is refused");
    assert!(rec.cache_run(2));
    assert!(rec.run_cached());
    assert_eq!(rec.run_order(), Some(2), "the order reads the same cached");
    assert!(
        !rec.cache_run(2),
        "a second free of a cached run is refused"
    );
    assert!(
        !leaf.run().give(p, 2),
        "the leaf does not take a cached run back"
    );
    assert!(!rec.uncache_run(1));
    assert!(rec.uncache_run(2));
    assert!(!rec.uncache_run(2), "a run handed out is not cached");
    assert!(leaf.run().give(p, 2));
    assert_eq!(rec.run_order(), None);
    assert!(index.get(BASE - 1).is_none() && index.get(BASE + TOTAL as u64).is_none());
}
