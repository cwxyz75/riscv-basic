//! T271 (OD154 (1), OD224): the leaf frame allocator. Three properties, each against an independent oracle:
//!
//! * **The leaf property**: a random walk of block allocations and frees, contiguous runs, per-hart cache refills and drains, tight mode
//!   and audits makes **zero heap allocations** (a counting allocator; the kernel takes it under `PALLOC`, after `HEAP`, where an
//!   allocation would take the heap's lock again). A bitmap says which frames are out, and the free count, the caches and the frames out
//!   add up to the whole after every step.
//! * **The floor**: a request that is not class N never leaves fewer free frames than the floor; class N may take it.
//! * **The heap's runs** (T271 PR B): `palloc::RunLeaf` takes and gives back blocks for the kernel heap's large requests inside the same walk,
//!   allocation-free; every frame of a run has the heap's one reference and its first frame's record its order, and a free that names the
//!   wrong order, a frame inside a run or a run already given back changes nothing (mutation: drop the order check in `RunLeaf::give`).
//! * **The two layers**: the frame database over the leaf (`FrameDb::over`, as the kernel builds it) with the caches on the leaf's side
//!   (`palloc::CacheLeaf`): reference counts against a count map (M3), and after every step the database's audit, which holds a frame free in
//!   the allocator exactly when its record has no reference (a frame never both free and counted).

use kcore::fcache::{tight_next, FrameCache, Shared};
use kcore::frame::{FrameDb, FrameSource, Pfn, Record};
use kcore::palloc::{CacheLeaf, Class, Palloc, RunLeaf};
use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

mod common;
use common::Rng;

thread_local! {
    static COUNT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}
struct Counting;
// SAFETY: forwards to the system allocator; the counter is per thread.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        COUNT.with(|c| c.set(c.get() + 1));
        System.alloc(l)
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        System.dealloc(p, l)
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
        COUNT.with(|c| c.set(c.get() + 1));
        System.realloc(p, l, n)
    }
}
#[global_allocator]
static A: Counting = Counting;

fn allocs() -> usize {
    COUNT.with(|c| c.get())
}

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

const RANGES: [(u64, usize); 2] = [(1000, 300), (4096, 700)];
const TOTAL: usize = 1000;

/// What one walk has out: blocks and runs `(first, frames)` taken straight from the leaf, and single frames from the caches (record 1).
struct Out {
    blocks: Vec<(Pfn, usize)>,
    frames: Vec<Pfn>,
    /// the heap's runs `(first, order)`
    runs: Vec<(Pfn, usize)>,
}

#[test]
fn the_leaf_allocates_nothing_and_accounts_for_every_frame() {
    for seed in 0..60u64 {
        let mut rng = Rng::new(seed);
        let n = Palloc::links_len(&RANGES);
        let mut leaf = Palloc::with_ranges(&RANGES, links(n)).unwrap();
        let recs = records(n);
        let mut caches = [FrameCache::new(), FrameCache::new(), FrameCache::new()];
        let mut used = vec![false; n]; // the oracle: which frames are out of the allocator (in use or cached)
        let mut out = Out {
            blocks: Vec::with_capacity(4096),
            frames: Vec::with_capacity(4096),
            runs: Vec::with_capacity(4096),
        };
        let marks = (120, 240);
        let mut tight = false;
        let before = allocs();
        for step in 0..3000u64 {
            let ctx = format!("seed {seed} step {step}");
            let at = allocs();
            let c = rng.below(3) as usize;
            let mut side = CacheLeaf {
                palloc: &mut leaf,
                records: recs,
                class: Class::R,
            };
            match rng.below(12) {
                10 => {
                    let order = rng.below(4) as usize;
                    let mut heap = RunLeaf {
                        palloc: &mut *side.palloc,
                        records: recs,
                    };
                    if let Some(p) = heap.take(order, Class::R) {
                        assert_eq!(p % (1 << order), 0, "{ctx}: a run is aligned to its size");
                        out.runs.push((p, order));
                    }
                }
                11 => {
                    if !out.runs.is_empty() {
                        let k = rng.below(out.runs.len() as u64) as usize;
                        let (p, order) = out.runs[k];
                        let mut heap = RunLeaf {
                            palloc: &mut *side.palloc,
                            records: recs,
                        };
                        // (a free of the wrong order, or of a frame inside the run, is refused and changes nothing)
                        let free = heap.palloc.free_count();
                        assert!(
                            !heap.give(p, order + 1),
                            "{ctx}: the wrong order is refused"
                        );
                        if order > 0 {
                            assert!(
                                !heap.give(p + 1, order - 1),
                                "{ctx}: a frame inside a run is refused"
                            );
                        }
                        assert_eq!(heap.palloc.free_count(), free, "{ctx}: and nothing changed");
                        assert!(heap.give(p, order), "{ctx}: the run goes back");
                        assert!(!heap.give(p, order), "{ctx}: but not twice");
                        out.runs.swap_remove(k);
                    }
                }
                0 => {
                    let order = rng.below(5) as usize;
                    if let Some(p) = side.palloc.alloc(order, Class::R) {
                        assert_eq!(p % (1 << order), 0);
                        out.blocks.push((p, 1 << order));
                    }
                }
                1 => {
                    let k = 1 + rng.below(20) as usize;
                    if let Some(p) = side.palloc.alloc_contiguous(k, Class::R) {
                        out.blocks.push((p, k));
                    }
                }
                2 => {
                    if !out.blocks.is_empty() {
                        let (p, k) = out
                            .blocks
                            .swap_remove(rng.below(out.blocks.len() as u64) as usize);
                        if k.is_power_of_two() && p % k as u64 == 0 {
                            side.palloc.free(p, k.trailing_zeros() as usize);
                        } else {
                            side.palloc.free_run(p, k);
                        }
                    }
                }
                3..=5 => {
                    let got = if tight {
                        caches[c].alloc_tight(&mut side)
                    } else {
                        caches[c].alloc(&mut side)
                    };
                    if let Some(p) = got {
                        assert_eq!(recs[side.palloc.index(p).unwrap()].refs(), 1, "{ctx}");
                        out.frames.push(p);
                    }
                }
                6..=8 => {
                    if !out.frames.is_empty() {
                        let p = out
                            .frames
                            .swap_remove(rng.below(out.frames.len() as u64) as usize);
                        let other = rng.below(3) as usize; // (freed on another hart than took it)
                        if tight {
                            caches[other].free_tight(p, &mut side);
                        } else {
                            caches[other].free_sole(p, &mut side);
                        }
                    }
                }
                _ => {
                    if tight {
                        for k in &mut caches {
                            k.flush(&mut side);
                        }
                    }
                }
            }
            tight = tight_next(tight, leaf.free_count(), marks);
            // the oracle, rebuilt (outside the counted stretch): every frame out of the allocator is a block, a run, a frame out or a cached frame
            assert_eq!(allocs(), at, "{ctx}: a step of the leaf allocated");
            let cached: usize = caches.iter().map(FrameCache::len).sum();
            let blocks: usize = out.blocks.iter().map(|b| b.1).sum();
            let runs: usize = out.runs.iter().map(|r| 1usize << r.1).sum();
            assert_eq!(
                leaf.free_count() + cached + blocks + runs + out.frames.len(),
                TOTAL,
                "{ctx}: free, cached and out add up"
            );
            used.iter_mut().for_each(|u| *u = false);
            for &(p, k) in &out.blocks {
                for f in p..p + k as u64 {
                    let i = leaf.index(f).unwrap();
                    assert!(!used[i], "{ctx}: frame {f} out twice");
                    used[i] = true;
                }
            }
            for &p in &out.frames {
                let i = leaf.index(p).unwrap();
                assert!(!used[i], "{ctx}: frame {p} out twice");
                used[i] = true;
            }
            for &(p, order) in &out.runs {
                for f in p..p + (1u64 << order) {
                    let i = leaf.index(f).unwrap();
                    assert!(!used[i], "{ctx}: frame {f} out twice");
                    assert_eq!(
                        recs[i].refs(),
                        1,
                        "{ctx}: a run's frame has the heap's reference"
                    );
                    let mark = if f == p { Some(order) } else { None };
                    assert_eq!(
                        recs[i].run_order(),
                        mark,
                        "{ctx}: the run's first frame keeps its order"
                    );
                    used[i] = true;
                }
            }
            let held = |p: Pfn| {
                let i = leaf.index(p).unwrap();
                used[i] || recs[i].refs() != 0
            };
            let at = allocs();
            leaf.audit(&held).unwrap_or_else(|e| panic!("{ctx}: {e}"));
            assert_eq!(allocs(), at, "{ctx}: the audit allocated");
        }
        assert!(allocs() >= before);
        // everything back: fully merged
        let mut side = CacheLeaf {
            palloc: &mut leaf,
            records: recs,
            class: Class::R,
        };
        for k in &mut caches {
            k.flush(&mut side);
        }
        for p in out.frames.drain(..) {
            caches[0].free_sole(p, &mut side);
        }
        caches[0].flush(&mut side);
        for (p, k) in out.blocks.drain(..) {
            side.palloc.free_run(p, k);
        }
        for (p, order) in out.runs.drain(..) {
            assert!(RunLeaf {
                palloc: &mut *side.palloc,
                records: recs,
            }
            .give(p, order));
        }
        assert_eq!(leaf.free_count(), TOTAL, "seed {seed}");
        leaf.audit(&|_| false).unwrap();
        assert!(recs
            .iter()
            .all(|r| r.refs() == 0 && r.run_order().is_none()));
    }
}

/// T271 PR B: a heap run below the floor is class N's alone, as any block is; and a run taken whole comes back whole (the free count returns
/// exactly).
#[test]
fn a_heap_run_respects_the_floor_and_comes_back_exactly() {
    let mut leaf = Palloc::new(0, 64);
    let records: Vec<Record> = (0..64).map(|_| Record::new()).collect();
    leaf.set_floor(40);
    let mut heap = RunLeaf {
        palloc: &mut leaf,
        records: &records,
    };
    let a = heap
        .take(4, Class::R)
        .expect("16 frames above a floor of 40");
    assert_eq!(heap.palloc.free_count(), 48);
    assert!(
        heap.take(4, Class::R).is_none(),
        "class R would pass the floor"
    );
    let b = heap.take(4, Class::N).expect("class N may");
    assert_eq!(heap.palloc.free_count(), 32);
    assert!(heap.give(b, 4) && heap.give(a, 4));
    assert_eq!(heap.palloc.free_count(), 64, "every frame back");
    assert!(records
        .iter()
        .all(|r| r.refs() == 0 && r.run_order().is_none()));
}

#[test]
fn a_cache_refill_takes_from_below_the_floor_only_the_frame_class_n_asked_for() {
    let mut leaf = Palloc::new(0, 64);
    leaf.set_floor(60);
    let mut held: Vec<Pfn> = Vec::new();
    while let Some(p) = leaf.alloc(0, Class::R) {
        held.push(p);
    }
    assert_eq!(leaf.free_count(), 60, "class R stops at the floor");
    let records: Vec<Record> = (0..64).map(|_| Record::new()).collect();
    for p in &held {
        assert!(records[*p as usize].hold_sole());
    }
    let mut out = [0 as Pfn; 16];
    let got = CacheLeaf {
        palloc: &mut leaf,
        records: &records,
        class: Class::R,
    }
    .refill(&mut out);
    assert_eq!(got, 0, "a class-R refill at the floor takes nothing");
    let got = CacheLeaf {
        palloc: &mut leaf,
        records: &records,
        class: Class::N,
    }
    .refill(&mut out);
    assert_eq!(
        got, 1,
        "a class-N refill at the floor takes the one frame it needs, not a batch"
    );
    assert_eq!(leaf.free_count(), 59);
    assert_eq!(
        records[out[0] as usize].refs(),
        1,
        "and holds it for the cache"
    );
}

#[test]
fn class_r_never_takes_the_floor_and_class_n_may() {
    let mut took_floor = false;
    for seed in 0..60u64 {
        let mut rng = Rng::new(seed);
        let mut leaf = Palloc::new(0, 256);
        let floor = 40 + rng.below(40) as usize;
        leaf.set_floor(floor);
        let mut out: Vec<(Pfn, usize)> = Vec::new();
        for step in 0..2000 {
            let ctx = format!("seed {seed} step {step}");
            let class = if rng.chance(20) { Class::N } else { Class::R };
            let free = leaf.free_count();
            match rng.below(4) {
                0 | 1 => {
                    let order = rng.below(4) as usize;
                    match leaf.alloc(order, class) {
                        Some(p) => {
                            if class == Class::R {
                                assert!(
                                    leaf.free_count() >= floor,
                                    "{ctx}: class R left {} free below the floor {floor}",
                                    leaf.free_count()
                                );
                            } else {
                                took_floor |= leaf.free_count() < floor;
                            }
                            out.push((p, 1 << order));
                        }
                        None => {
                            if class == Class::R && free >= floor + (1 << order) {
                                assert!(
                                    !leaf.has_order(order),
                                    "{ctx}: refused above the floor with a block free"
                                );
                            }
                        }
                    }
                }
                2 => {
                    let k = 1 + rng.below(6) as usize;
                    if let Some(p) = leaf.alloc_contiguous(k, class) {
                        if class == Class::R {
                            assert!(
                                leaf.free_count() >= floor,
                                "{ctx}: a class-R run took the floor"
                            );
                        }
                        out.push((p, k));
                    }
                }
                _ => {
                    if !out.is_empty() {
                        let (p, k) = out.swap_remove(rng.below(out.len() as u64) as usize);
                        leaf.free_run(p, k);
                    }
                }
            }
        }
        for (p, k) in out {
            leaf.free_run(p, k);
        }
        assert_eq!(leaf.free_count(), 256);
    }
    assert!(took_floor, "some class-N request took the floor");
    // and the edge exactly: class R stops at the floor, class N goes below it
    let mut leaf = Palloc::new(0, 64);
    leaf.set_floor(10);
    let mut n = 0;
    while leaf.alloc(0, Class::R).is_some() {
        n += 1;
    }
    assert_eq!(
        (n, leaf.free_count()),
        (54, 10),
        "class R stops at the floor"
    );
    assert!(leaf.alloc_contiguous(1, Class::R).is_none());
    assert!(
        leaf.alloc(0, Class::N).is_some(),
        "class N may take the floor"
    );
    assert_eq!(leaf.free_count(), 9);
}

/// The kernel's leaf as the two sides see it: the database through `FrameSource`, the caches through `CacheLeaf`, one lock.
struct Leaf {
    palloc: Palloc,
    records: &'static [Record],
}

struct DbSide(Arc<Mutex<Leaf>>);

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

struct CacheSide(Arc<Mutex<Leaf>>);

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

#[test]
fn the_database_over_the_leaf_conserves_counts_and_never_counts_a_free_frame() {
    for seed in 0..60u64 {
        let mut rng = Rng::new(seed);
        let n = Palloc::links_len(&RANGES);
        let recs = records(n);
        let leaf = Arc::new(Mutex::new(Leaf {
            palloc: Palloc::with_ranges(&RANGES, links(n)).unwrap(),
            records: recs,
        }));
        let mut db = FrameDb::over(&RANGES, recs, Box::new(DbSide(leaf.clone()))).unwrap();
        let mut cs = CacheSide(leaf.clone());
        let mut caches = [FrameCache::new(), FrameCache::new()];
        let mut refs: BTreeMap<Pfn, u32> = BTreeMap::new(); // the oracle: the database's frames and their holders
        let mut kernel: Vec<Pfn> = Vec::new(); // frames out of a cache (sole reference)
        for step in 0..1500 {
            let ctx = format!("seed {seed} step {step}");
            let c = rng.below(2) as usize;
            match rng.below(8) {
                0 => {
                    if let Some(p) = db.alloc() {
                        assert_eq!(refs.insert(p, 1), None, "{ctx}: frame {p} handed out twice");
                    }
                }
                1 => {
                    let k = 1 + rng.below(9) as usize;
                    if let Some(p) = db.alloc_contiguous(k) {
                        for f in p..p + k as u64 {
                            assert_eq!(
                                refs.insert(f, 1),
                                None,
                                "{ctx}: frame {f} handed out twice"
                            );
                        }
                    }
                }
                2 => {
                    if let Some((&f, _)) = refs
                        .iter()
                        .nth(rng.below(refs.len().max(1) as u64) as usize)
                    {
                        db.inc(f).unwrap();
                        *refs.get_mut(&f).unwrap() += 1;
                    }
                }
                3 | 4 => {
                    if let Some((&f, &k)) = refs
                        .iter()
                        .nth(rng.below(refs.len().max(1) as u64) as usize)
                    {
                        assert_eq!(db.dec(f), Ok(k == 1), "{ctx}");
                        if k == 1 {
                            refs.remove(&f);
                        } else {
                            *refs.get_mut(&f).unwrap() -= 1;
                        }
                    }
                }
                5 => {
                    if let Some(p) = caches[c].alloc(&mut cs) {
                        assert!(
                            !refs.contains_key(&p) && !kernel.contains(&p),
                            "{ctx}: frame {p} out twice"
                        );
                        assert_eq!(
                            db.refs(p),
                            Some(1),
                            "{ctx}: a cached frame has its one reference"
                        );
                        kernel.push(p);
                    }
                }
                6 => {
                    if !kernel.is_empty() {
                        let p = kernel.swap_remove(rng.below(kernel.len() as u64) as usize);
                        caches[1 - c].free_sole(p, &mut cs);
                    }
                }
                _ => caches[c].flush(&mut cs),
            }
            let cached: usize = caches.iter().map(FrameCache::len).sum();
            assert_eq!(
                db.free_count() + cached + kernel.len() + refs.len(),
                TOTAL,
                "{ctx}: every frame is free, cached, the kernel's or the database's"
            );
            for (&f, &k) in &refs {
                assert_eq!(db.refs(f), Some(k), "{ctx}: refs of {f}");
            }
            db.audit().unwrap_or_else(|e| panic!("{ctx}: audit: {e}"));
        }
        for k in &mut caches {
            k.flush(&mut cs);
        }
        for p in kernel.drain(..) {
            assert_eq!(db.dec(p), Ok(true));
        }
        for (f, k) in std::mem::take(&mut refs) {
            for _ in 0..k {
                db.dec(f).unwrap();
            }
        }
        assert_eq!(
            db.free_count(),
            TOTAL,
            "seed {seed}: back to the baseline (M3)"
        );
        db.audit().unwrap();
    }
}

/// The audit catches a frame the two layers disagree on: a frame freed to the allocator while its record still counts it.
#[test]
fn a_frame_free_in_the_allocator_and_counted_in_the_database_fails_the_audit() {
    let n = Palloc::links_len(&RANGES);
    let recs = records(n);
    let leaf = Arc::new(Mutex::new(Leaf {
        palloc: Palloc::with_ranges(&RANGES, links(n)).unwrap(),
        records: recs,
    }));
    let mut db = FrameDb::over(&RANGES, recs, Box::new(DbSide(leaf.clone()))).unwrap();
    let p = db.alloc().unwrap();
    db.inc(p).unwrap();
    db.audit().unwrap();
    leaf.lock().unwrap().palloc.free(p, 0); // (a path that frees to the leaf a frame the database still counts)
    let e = db.audit().unwrap_err();
    assert!(e.contains("has references"), "{e}");
}
