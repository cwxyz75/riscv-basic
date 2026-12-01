//! L16: the per-hart frame caches under shuttle. Three model threads (harts), each with its own cache over one database behind a mutex
//! (`FRAME`): random allocs and frees, with refills and drains racing. Properties: no frame is held by two threads, and when every
//! cache is flushed the database has every frame back and passes its audit.
//!
//! Run by `make os-test` with `RUSTFLAGS="--cfg shuttle"`; without the cfg this file is empty.
#![cfg(shuttle)]

use kcore::fcache::{FrameCache, Shared};
use kcore::frame::{FrameDb, Pfn};
use shuttle::rand::Rng;
use shuttle::sync::{Arc, Mutex};
use shuttle::thread;
use std::collections::BTreeSet;

struct Locked(Arc<Mutex<FrameDb>>);
impl Shared for Locked {
    fn refill(&mut self, out: &mut [Pfn]) -> usize {
        self.0.lock().unwrap().refill(out)
    }
    fn drain(&mut self, frames: &[Pfn]) {
        self.0.lock().unwrap().drain(frames)
    }
}

fn run() {
    let total = 96usize;
    let db = Arc::new(Mutex::new(FrameDb::new(0, total)));
    let owned = Arc::new(Mutex::new(BTreeSet::<Pfn>::new()));
    let mut hs = vec![];
    for _ in 0..3 {
        let (db, owned) = (db.clone(), owned.clone());
        hs.push(thread::spawn(move || {
            let mut shared = Locked(db);
            let mut cache = FrameCache::new();
            let mut mine = vec![];
            let mut rng = shuttle::rand::thread_rng();
            for _ in 0..60 {
                if rng.gen_bool(0.55) {
                    if let Some(p) = cache.alloc(&mut shared) {
                        assert!(owned.lock().unwrap().insert(p), "frame {p} held twice");
                        mine.push(p);
                    }
                } else if let Some(p) = mine.pop() {
                    assert!(owned.lock().unwrap().remove(&p));
                    cache.free_sole(p, &mut shared);
                }
            }
            for p in mine {
                assert!(owned.lock().unwrap().remove(&p));
                cache.free_sole(p, &mut shared);
            }
            cache.flush(&mut shared);
        }));
    }
    for h in hs {
        h.join().unwrap();
    }
    let db = db.lock().unwrap();
    assert_eq!(db.free_count(), total);
    db.audit().unwrap();
}

/// The PR 351 review (T255): hart B frees frames hart A allocated. Allocations go into one shared pool of frames in hand, and any thread frees
/// from it into its own cache, so frames cross harts in both directions while refills and drains race; some steps run tight (straight to the
/// database, the cache emptied first). Nothing is held twice, nothing is lost, and the database has every frame back at the end.
fn cross() {
    let total = 64usize;
    let db = Arc::new(Mutex::new(FrameDb::new(0, total)));
    let hand = Arc::new(Mutex::new(Vec::<Pfn>::new()));
    let owned = Arc::new(Mutex::new(BTreeSet::<Pfn>::new()));
    let mut hs = vec![];
    for _ in 0..3 {
        let (db, hand, owned) = (db.clone(), hand.clone(), owned.clone());
        hs.push(thread::spawn(move || {
            let mut shared = Locked(db);
            let mut cache = FrameCache::new();
            let mut rng = shuttle::rand::thread_rng();
            for _ in 0..50 {
                let tight = rng.gen_bool(0.2);
                if rng.gen_bool(0.5) {
                    let got = if tight {
                        cache.alloc_tight(&mut shared)
                    } else {
                        cache.alloc(&mut shared)
                    };
                    if let Some(p) = got {
                        assert!(owned.lock().unwrap().insert(p), "frame {p} held twice");
                        hand.lock().unwrap().push(p);
                    }
                } else {
                    let p = hand.lock().unwrap().pop();
                    if let Some(p) = p {
                        assert!(owned.lock().unwrap().remove(&p));
                        if tight {
                            cache.free_tight(p, &mut shared);
                        } else {
                            cache.free_sole(p, &mut shared);
                        }
                    }
                }
            }
            cache.flush(&mut shared);
        }));
    }
    for h in hs {
        h.join().unwrap();
    }
    let mut db = db.lock().unwrap();
    for p in hand.lock().unwrap().drain(..) {
        db.dec(p).unwrap();
    }
    assert_eq!(db.free_count(), total);
    db.audit().unwrap();
}

#[test]
fn frames_freed_on_another_hart_are_neither_lost_nor_doubled() {
    shuttle::check_random(cross, 300);
}

#[test]
fn caches_over_one_locked_database_lose_and_duplicate_nothing() {
    shuttle::check_random(run, 300);
}

/// T271 (OD224): the kernel's shape. The caches refill and drain through the leaf allocator under its own lock (`PALLOC`, a mutex here:
/// `palloc::CacheLeaf`, which sets and clears the records of the frames it moves), while a database layer over the same leaf
/// (`FrameDb::over`) allocates, increments and decrements under its lock (`FRAME`, another mutex), taking the leaf's lock inside its own
/// as the kernel does. Three harts: each takes frames from its cache and frees them into its own or another's, and takes, shares and
/// drops database frames. No frame is held twice, none is lost, and at the end every frame is back on the leaf's lists with no reference
/// and the database's two-layer audit passes.
mod two_layers {
    use super::*;
    use kcore::frame::{FrameSource, Record};
    use kcore::palloc::{CacheLeaf, Class, Palloc};

    pub struct Leaf {
        pub palloc: Palloc,
        pub records: &'static [Record],
    }

    pub struct DbSide(pub Arc<Mutex<Leaf>>);
    impl FrameSource for DbSide {
        fn alloc(&mut self, order: usize) -> Option<Pfn> {
            self.0.lock().unwrap().palloc.alloc(order, Class::R)
        }
        fn alloc_contiguous(&mut self, n: usize) -> Option<Pfn> {
            self.0.lock().unwrap().palloc.alloc_contiguous(n, Class::R)
        }
        fn free(&mut self, pfn: Pfn, order: usize) {
            self.0.lock().unwrap().palloc.free(pfn, order)
        }
        fn total(&self) -> usize {
            self.0.lock().unwrap().palloc.total()
        }
        fn free_count(&self) -> usize {
            self.0.lock().unwrap().palloc.free_count()
        }
        fn has_order(&self, order: usize) -> bool {
            self.0.lock().unwrap().palloc.has_order(order)
        }
        fn audit(&self, held: &dyn Fn(Pfn) -> bool) -> Result<(), kcore::buddy::AuditError> {
            self.0.lock().unwrap().palloc.audit(held)
        }
    }

    pub struct CacheSide(pub Arc<Mutex<Leaf>>);
    impl Shared for CacheSide {
        fn refill(&mut self, out: &mut [Pfn]) -> usize {
            let mut l = self.0.lock().unwrap();
            let Leaf { palloc, records } = &mut *l;
            CacheLeaf {
                palloc,
                records,
                class: Class::R,
            }
            .refill(out)
        }
        fn drain(&mut self, frames: &[Pfn]) {
            let mut l = self.0.lock().unwrap();
            let Leaf { palloc, records } = &mut *l;
            CacheLeaf {
                palloc,
                records,
                class: Class::R,
            }
            .drain(frames)
        }
    }

    pub fn run() {
        let total = 64usize;
        let records: &'static [Record] = Box::leak(
            (0..total)
                .map(|_| Record::new())
                .collect::<Vec<_>>()
                .into_boxed_slice(),
        );
        let leaf = Arc::new(Mutex::new(Leaf {
            palloc: Palloc::new(0, total),
            records,
        }));
        let db = Arc::new(Mutex::new(
            FrameDb::over(&[(0, total)], records, Box::new(DbSide(leaf.clone()))).unwrap(),
        ));
        let hand = Arc::new(Mutex::new(Vec::<Pfn>::new())); // kernel frames out of a cache, freed by any hart
        let owned = Arc::new(Mutex::new(BTreeSet::<Pfn>::new()));
        let mut hs = vec![];
        for _ in 0..3 {
            let (leaf, db, hand, owned) = (leaf.clone(), db.clone(), hand.clone(), owned.clone());
            hs.push(thread::spawn(move || {
                let mut side = CacheSide(leaf);
                let mut cache = FrameCache::new();
                let mut mine: Vec<(Pfn, u32)> = vec![]; // database frames and the references this hart holds on each
                let mut rng = shuttle::rand::thread_rng();
                for _ in 0..40 {
                    match rng.gen_range(0..6) {
                        0 => {
                            if let Some(p) = cache.alloc(&mut side) {
                                assert!(owned.lock().unwrap().insert(p), "frame {p} held twice");
                                hand.lock().unwrap().push(p);
                            }
                        }
                        1 => {
                            let p = hand.lock().unwrap().pop();
                            if let Some(p) = p {
                                assert!(owned.lock().unwrap().remove(&p));
                                cache.free_sole(p, &mut side);
                            }
                        }
                        2 => {
                            let p = db.lock().unwrap().alloc();
                            if let Some(p) = p {
                                assert!(owned.lock().unwrap().insert(p), "frame {p} held twice");
                                mine.push((p, 1));
                            }
                        }
                        3 => {
                            if let Some(m) = mine.last_mut() {
                                db.lock().unwrap().inc(m.0).unwrap();
                                m.1 += 1;
                            }
                        }
                        4 => {
                            if let Some(m) = mine.last_mut() {
                                // (the frame leaves `owned` before the decrement that frees it: once freed, another hart may take it)
                                if m.1 == 1 {
                                    assert!(owned.lock().unwrap().remove(&m.0));
                                }
                                let freed = db.lock().unwrap().dec(m.0).unwrap();
                                assert_eq!(freed, m.1 == 1);
                                m.1 -= 1;
                                if m.1 == 0 {
                                    mine.pop();
                                }
                            }
                        }
                        _ => cache.flush(&mut side),
                    }
                }
                for (p, k) in mine {
                    assert!(owned.lock().unwrap().remove(&p));
                    for _ in 0..k {
                        db.lock().unwrap().dec(p).unwrap();
                    }
                }
                cache.flush(&mut side);
            }));
        }
        for h in hs {
            h.join().unwrap();
        }
        let mut side = CacheSide(leaf.clone());
        let mut last = FrameCache::new();
        for p in hand.lock().unwrap().drain(..) {
            last.free_sole(p, &mut side);
        }
        last.flush(&mut side);
        let db = db.lock().unwrap();
        assert_eq!(db.free_count(), total);
        db.audit().unwrap();
        assert!(records.iter().all(|r| r.refs() == 0));
    }
}

#[test]
fn caches_on_the_leaf_and_a_database_over_it_lose_and_duplicate_nothing() {
    shuttle::check_random(two_layers::run, 300);
}
