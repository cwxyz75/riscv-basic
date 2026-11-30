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
