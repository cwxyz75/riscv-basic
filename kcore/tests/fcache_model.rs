//! L16: the per-hart frame cache against the frame database, as an exact oracle: every frame is in exactly one place (free in the
//! database, held by a cache, or out with a user), the counts always add up, nothing is handed out twice, and the database's audit
//! passes after the caches are flushed.
use kcore::fcache::{FrameCache, Shared, BATCH, CACHE_MAX};
use kcore::frame::{FrameDb, Pfn};
use std::collections::BTreeSet;

struct Lcg(u64);
impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0 >> 33
    }
}

#[test]
fn caches_and_database_account_for_every_frame_exactly() {
    for seed in 1..=40u64 {
        let total = 200usize;
        let mut db = FrameDb::new(100, total);
        let mut caches = [FrameCache::new(), FrameCache::new(), FrameCache::new()];
        let mut out: Vec<BTreeSet<Pfn>> = vec![BTreeSet::new(); 3];
        let mut rng = Lcg(seed);
        for _ in 0..6000 {
            let c = (rng.next() % 3) as usize;
            if rng.next().is_multiple_of(2) {
                if let Some(p) = caches[c].alloc(&mut db) {
                    assert!(
                        out.iter().all(|s| !s.contains(&p)),
                        "frame {p} handed out twice"
                    );
                    assert_eq!(db.refs(p), Some(1), "a handed-out frame has one reference");
                    out[c].insert(p);
                } else {
                    // out of frames: the caches and the others hold everything
                    assert_eq!(db.free_count(), 0);
                }
            } else if let Some(&p) = out[c].iter().next() {
                out[c].remove(&p);
                // (into another cache, as the kernel does: one hart stocks a frame, another gives it back)
                let other = (rng.next() % 3) as usize;
                caches[other].free_sole(p, &mut db);
            }
            let cached: usize = caches.iter().map(|c| c.len()).sum();
            let user: usize = out.iter().map(|s| s.len()).sum();
            assert_eq!(db.free_count() + cached + user, total, "seed {seed}");
            assert!(caches.iter().all(|c| c.len() <= CACHE_MAX));
        }
        for c in &mut caches {
            c.flush(&mut db);
        }
        let user: usize = out.iter().map(|s| s.len()).sum();
        assert_eq!(db.free_count() + user, total);
        for s in &out {
            for &p in s {
                db.dec(p).unwrap();
            }
        }
        assert_eq!(db.free_count(), total);
        db.audit().unwrap();
    }
}

#[test]
fn refills_and_drains_move_a_batch_in_one_take() {
    struct Count {
        db: FrameDb,
        refills: usize,
        drains: usize,
        sizes: Vec<usize>,
    }
    impl Shared for Count {
        fn refill(&mut self, out: &mut [Pfn]) -> usize {
            self.refills += 1;
            self.db.refill(out)
        }
        fn drain(&mut self, frames: &[Pfn]) {
            self.drains += 1;
            self.sizes.push(frames.len());
            self.db.drain(frames);
        }
    }
    let mut s = Count {
        db: FrameDb::new(0, 256),
        refills: 0,
        drains: 0,
        sizes: vec![],
    };
    let mut c = FrameCache::new();
    let mut got = vec![];
    for _ in 0..BATCH {
        got.push(c.alloc(&mut s).unwrap());
    }
    assert_eq!(
        s.refills, 1,
        "a batch of allocations is one take of the lock"
    );
    got.push(c.alloc(&mut s).unwrap());
    assert_eq!(s.refills, 2);
    for p in got {
        c.free_sole(p, &mut s);
    }
    assert_eq!(s.drains, 0, "17 frames fit in a cache of {CACHE_MAX}");
    c.flush(&mut s);
    s.sizes.clear();
    // fill the cache, then one more frame: exactly one batch goes back
    let mut more = vec![];
    for _ in 0..(CACHE_MAX + 1) {
        more.push(s.db.alloc().unwrap());
    }
    for p in more {
        c.free_sole(p, &mut s);
    }
    assert_eq!(s.sizes, vec![BATCH], "a full cache drains one batch");
    c.flush(&mut s);
    assert_eq!(s.db.free_count(), 256);
}

#[test]
fn a_full_cache_drains_and_an_empty_database_says_so() {
    let mut db = FrameDb::new(0, 40);
    let mut c = FrameCache::new();
    let mut held = vec![];
    while let Some(p) = c.alloc(&mut db) {
        held.push(p);
    }
    assert_eq!(held.len(), 40);
    assert!(c.alloc(&mut db).is_none());
    for p in held {
        c.free_sole(p, &mut db);
    }
    assert!(c.len() <= CACHE_MAX);
    c.flush(&mut db);
    assert_eq!(db.free_count(), 40);
    db.audit().unwrap();
}

/// T255 (FC1): tight frames. A database of 200 frames, three caches, the flag computed from the database's free count after every step as the kernel
/// does under `FRAME` (`tight_next`). While it is up, allocations and frees go straight to the database (`alloc_tight`, `free_tight`), and at every
/// "safe point" step each hart flushes its own cache. After any safe point with the flag up, every cache is empty; at every step the frames in the
/// database, the caches and the users' hands add up to the whole, and nothing is handed out twice.
#[test]
fn tight_frames_go_straight_to_the_database_and_a_safe_point_empties_the_caches() {
    use kcore::fcache::tight_next;
    for seed in 1..=40u64 {
        let total = 200usize;
        let mut db = FrameDb::new(0, total);
        let mut caches = [FrameCache::new(), FrameCache::new(), FrameCache::new()];
        let mut out: Vec<BTreeSet<Pfn>> = vec![BTreeSet::new(); 3];
        let marks = (50, 100); // (both states are reached)
        let mut tight = false;
        let mut rng = Lcg(seed);
        let (mut saw_tight, mut saw_loose) = (false, false);
        for step in 0..6000 {
            let c = (rng.next() % 3) as usize;
            // (phases of 500 steps that mostly take, then mostly give back, so the database runs low and recovers)
            let take = if (step / 500) % 2 == 0 { 4 } else { 1 };
            match rng.next() % 6 {
                k if k < take => {
                    let got = if tight {
                        caches[c].alloc_tight(&mut db)
                    } else {
                        caches[c].alloc(&mut db)
                    };
                    if let Some(p) = got {
                        assert!(
                            out.iter().all(|s| !s.contains(&p)),
                            "frame {p} handed out twice"
                        );
                        out[c].insert(p);
                    }
                }
                k if k < 5 => {
                    if let Some(&p) = out[c].iter().next() {
                        out[c].remove(&p);
                        let other = (rng.next() % 3) as usize; // (freed on another hart than took it)
                        if tight {
                            caches[other].free_tight(p, &mut db);
                        } else {
                            caches[other].free_sole(p, &mut db);
                        }
                    }
                }
                _ => {
                    // a safe point on every hart: a hart flushes its own cache while frames are tight
                    if tight {
                        for k in &mut caches {
                            k.flush(&mut db);
                        }
                        assert!(
                            caches.iter().all(|k| k.is_empty()),
                            "a cache kept frames through a tight safe point"
                        );
                    }
                }
            }
            tight = tight_next(tight, db.free_count(), marks);
            saw_tight |= tight;
            saw_loose |= !tight;
            let cached: usize = caches.iter().map(|k| k.len()).sum();
            let user: usize = out.iter().map(|s| s.len()).sum();
            assert_eq!(db.free_count() + cached + user, total, "seed {seed}");
        }
        assert!(saw_tight && saw_loose, "seed {seed} reached both states");
        for k in &mut caches {
            k.flush(&mut db);
        }
        for s in &out {
            for &p in s {
                db.dec(p).unwrap();
            }
        }
        db.audit().unwrap();
    }
}

/// The flag's marks: up strictly below the low mark, down strictly above the high one, unchanged between.
#[test]
fn the_tight_flag_has_hysteresis() {
    use kcore::fcache::{tight_marks, tight_next, TIGHT_PER_HART};
    let m = tight_marks(100, 4);
    assert_eq!(
        m,
        (100 + 4 * TIGHT_PER_HART, 2 * (100 + 4 * TIGHT_PER_HART))
    );
    assert!(tight_next(false, m.0 - 1, m));
    assert!(!tight_next(false, m.0, m));
    assert!(tight_next(true, m.1, m), "held up to the high mark");
    assert!(!tight_next(true, m.1 + 1, m));
}

/// Misuse (the PR 351 review): a frame somebody else still references given to a cache as if the caller held its only reference. The cache
/// cannot see it, but its drain checks every frame's count and stops (a debug build: what the host tests and the debug kernel run).
#[test]
#[should_panic(expected = "bad count")]
fn a_shared_frame_given_to_free_sole_is_caught_at_the_drain() {
    let mut db = FrameDb::new(0, 16);
    let mut c = FrameCache::new();
    let p = db.alloc().unwrap();
    db.inc(p).unwrap(); // (a second holder: a mapping and a VMO share a user page)
    c.free_sole(p, &mut db);
    c.flush(&mut db);
}

/// Misuse: one frame freed twice into caches. The second drain finds it already free.
#[test]
#[should_panic(expected = "bad count")]
fn a_frame_freed_twice_is_caught_at_the_drain() {
    let mut db = FrameDb::new(0, 16);
    let (mut a, mut b) = (FrameCache::new(), FrameCache::new());
    let p = db.alloc().unwrap();
    a.free_sole(p, &mut db);
    b.free_sole(p, &mut db);
    a.flush(&mut db);
    b.flush(&mut db);
}

// MLK2 (OD315 (2)): user frames through the per-hart caches. The database's own order-0 frames come from a hart's cache and go back to it
// (`FrameSource::order0_counted`), as the kernel's `SectionLeaf` and `KernelLeaf` now do.
mod user_frames {
    use super::{BTreeSet, Lcg};
    use kcore::fcache::{tight_next, FrameCache, BATCH, CACHE_MAX};
    use kcore::frame::{FrameDb, FrameSource, Pfn, Record};
    use kcore::palloc::{CacheLeaf, Class, Palloc};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    /// The leaf shared by every hart: the allocator, and the takes of its lock (`PALLOC`) counted.
    struct Leaf {
        palloc: Mutex<Palloc>,
        records: &'static [Record],
        takes: AtomicUsize,
        tight: AtomicBool,
    }

    /// The side of the leaf a cache refills from and drains to (one take of the lock a call, as in the kernel).
    struct Side<'a>(&'a Leaf);
    impl kcore::fcache::Shared for Side<'_> {
        fn refill(&mut self, out: &mut [Pfn]) -> usize {
            self.0.takes.fetch_add(1, Ordering::Relaxed);
            let mut p = self.0.palloc.lock().unwrap();
            CacheLeaf {
                palloc: &mut p,
                records: self.0.records,
                class: Class::R,
            }
            .refill(out)
        }
        fn drain(&mut self, frames: &[Pfn]) {
            self.0.takes.fetch_add(1, Ordering::Relaxed);
            let mut p = self.0.palloc.lock().unwrap();
            CacheLeaf {
                palloc: &mut p,
                records: self.0.records,
                class: Class::R,
            }
            .drain(frames)
        }
    }

    /// One hart's way to the leaf: its cache (kept in the test's hand too, for the kernel's own frames), and the tight flag.
    struct HartSource {
        leaf: Arc<Leaf>,
        cache: Arc<Mutex<FrameCache>>,
    }
    impl FrameSource for HartSource {
        fn alloc(&mut self, order: usize) -> Option<Pfn> {
            assert_eq!(order, 0, "only order 0 is asked of the caches");
            let mut c = self.cache.lock().unwrap();
            if self.leaf.tight.load(Ordering::Relaxed) {
                c.alloc_tight(&mut Side(&self.leaf))
            } else {
                c.alloc(&mut Side(&self.leaf))
            }
        }
        fn alloc_contiguous(&mut self, n: usize) -> Option<Pfn> {
            self.leaf.takes.fetch_add(1, Ordering::Relaxed);
            self.leaf
                .palloc
                .lock()
                .unwrap()
                .alloc_contiguous(n, Class::R)
        }
        fn free(&mut self, pfn: Pfn, order: usize) {
            if order != 0 {
                self.leaf.palloc.lock().unwrap().free(pfn, order);
                return;
            }
            let mut c = self.cache.lock().unwrap();
            if self.leaf.tight.load(Ordering::Relaxed) {
                c.free_tight(pfn, &mut Side(&self.leaf));
            } else {
                c.free_sole(pfn, &mut Side(&self.leaf));
            }
        }
        fn total(&self) -> usize {
            self.leaf.palloc.lock().unwrap().total()
        }
        fn free_count(&self) -> usize {
            self.leaf.palloc.lock().unwrap().free_count()
        }
        fn has_order(&self, order: usize) -> bool {
            self.leaf.palloc.lock().unwrap().has_order(order)
        }
        fn audit(&self, held: &dyn Fn(Pfn) -> bool) -> Result<(), kcore::buddy::AuditError> {
            self.leaf.palloc.lock().unwrap().audit(held)
        }
        fn order0_counted(&self) -> bool {
            true
        }
    }

    struct World {
        leaf: Arc<Leaf>,
        caches: Vec<Arc<Mutex<FrameCache>>>,
        dbs: Vec<FrameDb>,
    }

    fn world(total: usize, harts: usize) -> World {
        let records: &'static [Record] = Box::leak(
            (0..total)
                .map(|_| Record::new())
                .collect::<Vec<_>>()
                .into_boxed_slice(),
        );
        let leaf = Arc::new(Leaf {
            palloc: Mutex::new(Palloc::new(0, total)),
            records,
            takes: AtomicUsize::new(0),
            tight: AtomicBool::new(false),
        });
        let mk = |cache: &Arc<Mutex<FrameCache>>| -> Box<dyn FrameSource> {
            Box::new(HartSource {
                leaf: leaf.clone(),
                cache: cache.clone(),
            })
        };
        let caches: Vec<_> = (0..harts)
            .map(|_| Arc::new(Mutex::new(FrameCache::new())))
            .collect();
        let first = FrameDb::over(&[(0, total)], records, mk(&caches[0])).unwrap();
        let mut dbs = vec![];
        for c in &caches[1..] {
            dbs.push(first.view(mk(c)).unwrap());
        }
        dbs.insert(0, first);
        World { leaf, caches, dbs }
    }

    /// User frames and kernel frames mixed on three harts, the tight flag computed from the leaf's free count after every step as the kernel does: a frame
    /// is held by exactly one place (the leaf's lists, a cache, a user's hand with its count), counts add up at every step, nothing is handed out twice, a
    /// shared frame (a second reference) goes back only with its last, and the audit passes at the end.
    #[test]
    fn user_and_kernel_frames_mixed_account_for_every_frame() {
        for seed in 1..=40u64 {
            let total = 300usize;
            let mut w = world(total, 3);
            let marks = (60, 120);
            let mut out: Vec<BTreeSet<Pfn>> = vec![BTreeSet::new(); 3]; // (user frames, one reference each at least)
            let mut kern: Vec<BTreeSet<Pfn>> = vec![BTreeSet::new(); 3];
            let mut shared: Vec<Pfn> = vec![]; // (user frames with a second reference)
            let mut rng = Lcg(seed);
            let (mut saw_tight, mut saw_loose) = (false, false);
            for step in 0..8000 {
                let c = (rng.next() % 3) as usize;
                let take = if (step / 600) % 2 == 0 { 5 } else { 2 };
                match rng.next() % 9 {
                    k if k < take => {
                        // a user frame (the database's)
                        if let Some(p) = w.dbs[c].alloc() {
                            assert!(
                                out.iter().chain(kern.iter()).all(|s| !s.contains(&p)),
                                "frame {p} handed out twice"
                            );
                            assert_eq!(w.dbs[c].refs(p), Some(1));
                            out[c].insert(p);
                        }
                    }
                    k if k < 6 => {
                        // a kernel frame (the cache directly, as `frame_alloc`)
                        let mut ch = w.caches[c].lock().unwrap();
                        let got = if w.leaf.tight.load(Ordering::Relaxed) {
                            ch.alloc_tight(&mut Side(&w.leaf))
                        } else {
                            ch.alloc(&mut Side(&w.leaf))
                        };
                        if let Some(p) = got {
                            assert!(
                                out.iter().chain(kern.iter()).all(|s| !s.contains(&p)),
                                "frame {p} handed out twice"
                            );
                            kern[c].insert(p);
                        }
                    }
                    6 => {
                        // a user frame given back by another hart (the last reference), or shared first
                        if let Some(&p) = out[c].iter().find(|p| !shared.contains(p)) {
                            let other = (rng.next() % 3) as usize;
                            if rng.next().is_multiple_of(3) {
                                w.dbs[other].inc(p).unwrap();
                                shared.push(p);
                            } else {
                                out[c].remove(&p);
                                let gone = w.dbs[other].dec(p).unwrap();
                                assert!(gone, "the last reference frees the frame");
                            }
                        }
                    }
                    7 => {
                        if let Some(p) = shared.pop() {
                            // (the second reference first: the frame stays held, then the first goes)
                            assert_eq!(w.dbs[c].dec(p), Ok(false));
                            let owner = (0..3).find(|&i| out[i].contains(&p)).unwrap();
                            out[owner].remove(&p);
                            assert_eq!(w.dbs[c].dec(p), Ok(true));
                        }
                    }
                    _ => {
                        if let Some(&p) = kern[c].iter().next() {
                            kern[c].remove(&p);
                            let other = (rng.next() % 3) as usize;
                            let mut ch = w.caches[other].lock().unwrap();
                            if w.leaf.tight.load(Ordering::Relaxed) {
                                ch.free_tight(p, &mut Side(&w.leaf));
                            } else {
                                ch.free_sole(p, &mut Side(&w.leaf));
                            }
                        }
                        // (and a safe point: while frames are tight, a hart empties its own cache)
                        if w.leaf.tight.load(Ordering::Relaxed) {
                            for ch in &w.caches {
                                ch.lock().unwrap().flush(&mut Side(&w.leaf));
                            }
                        }
                    }
                }
                let free = w.leaf.palloc.lock().unwrap().free_count();
                let now = tight_next(w.leaf.tight.load(Ordering::Relaxed), free, marks);
                w.leaf.tight.store(now, Ordering::Relaxed);
                saw_tight |= now;
                saw_loose |= !now;
                let cached: usize = w.caches.iter().map(|k| k.lock().unwrap().len()).sum();
                let user: usize = out.iter().map(|s| s.len()).sum();
                let kernel: usize = kern.iter().map(|s| s.len()).sum();
                assert_eq!(
                    free + cached + user + kernel,
                    total,
                    "seed {seed} step {step}"
                );
                assert!(w
                    .caches
                    .iter()
                    .all(|k| k.lock().unwrap().len() <= CACHE_MAX));
            }
            assert!(saw_tight && saw_loose, "seed {seed} reached both states");
            for ch in &w.caches {
                ch.lock().unwrap().flush(&mut Side(&w.leaf));
            }
            for p in shared {
                assert_eq!(w.dbs[0].dec(p), Ok(false));
            }
            for s in &out {
                for &p in s {
                    assert_eq!(w.dbs[1].dec(p), Ok(true));
                }
            }
            for s in &kern {
                for &p in s {
                    w.caches[2].lock().unwrap().free_sole(p, &mut Side(&w.leaf));
                }
            }
            for ch in &w.caches {
                ch.lock().unwrap().flush(&mut Side(&w.leaf));
            }
            assert_eq!(w.leaf.palloc.lock().unwrap().free_count(), total);
            w.dbs[0].audit().unwrap();
        }
    }

    /// The acceptance of the ticket on the host: 4,096 user frames taken and 4,096 given back through the database's own order-0 path on two harts take the
    /// leaf's lock once per batch (plus one a hart), where the old path took it once per frame.
    #[test]
    fn user_frames_take_the_leaf_once_per_batch() {
        let total = 9000;
        let mut w = world(total, 2);
        let mut held: Vec<Vec<Pfn>> = vec![vec![], vec![]];
        for i in 0..4096usize {
            let h = i % 2;
            held[h].push(w.dbs[h].alloc().unwrap());
        }
        let takes = w.leaf.takes.load(Ordering::Relaxed);
        assert!(
            takes <= 4096 / BATCH + 2,
            "4,096 allocations took the leaf {takes} times"
        );
        for h in 0..2 {
            for &p in &held[h] {
                assert_eq!(w.dbs[h].dec(p), Ok(true));
            }
        }
        let takes = w.leaf.takes.load(Ordering::Relaxed);
        assert!(
            takes <= 2 * (4096 / BATCH + 2) + 4,
            "4,096 allocations and frees took the leaf {takes} times"
        );
        for ch in &w.caches {
            ch.lock().unwrap().flush(&mut Side(&w.leaf));
        }
        assert_eq!(w.leaf.palloc.lock().unwrap().free_count(), total);
        w.dbs[0].audit().unwrap();
    }
}
