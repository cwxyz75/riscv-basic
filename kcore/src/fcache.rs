//! The per-hart frame cache (L16, SCHED-SMP-SPEC 3.10): a small stack of frames one hart takes from and gives back to without a lock. A cache
//! holds up to [`CACHE_MAX`] frames; an empty cache refills [`BATCH`] frames from the shared side in one take of its lock, a full one drains
//! [`BATCH`] back in one take. Since T271 (OD224) the shared side in the kernel is the leaf allocator under its lock `PALLOC`
//! (`crate::palloc::CacheLeaf`), not the frame database under `FRAME`.
//!
//! A cached frame stays allocated (reference count 1 in its record, held by the cache: the amendment of 2026-11-21), so the allocator never
//! lists it free and the database never counts it free (a stray `dec` of it would, so the cache's own drain checks that each frame was still
//! held) and the leak oracles count it as free by adding the caches' lengths (`FrameCache::len`). Only a frame whose **sole** reference the
//! caller holds may be given back to a cache (`free_sole`): the kernel's own frames (stacks, page tables, slabs), not a user page that a
//! mapping and a VMO share.
//!
//! The cache is plain data; the kernel keeps one per hart and touches it with interrupts off. The shared side is the [`Shared`] trait,
//! which the kernel implements by taking `PALLOC` (`palloc::CacheLeaf`), and the tests by a mutex or a plain database.
//!
//! **Tight frames (T255, FC1).** The frame ledger counts a cached frame as free (J6 L4), but no other hart can take it: a commit admitted against
//! frames that sit in another hart's cache could meet an empty allocator at its fault. So when the allocator's free count falls below a low
//! mark (`tight_marks`: the kernel's reserve and 64 frames a hart) the kernel raises `FRAMES_TIGHT` under `PALLOC`, and lowers it above twice
//! that ([`tight_next`]). While it is up, allocation and free go straight to the allocator ([`FrameCache::alloc_tight`],
//! [`FrameCache::free_tight`], which empty the cache first) and every hart flushes its own cache at its next safe point. The flag is read
//! without the lock, as a hint: a hart that read it just before it rose does at most one more cache operation, and a cache never holds more
//! than [`CACHE_MAX`], which the reserve keeps for every hart until its safe point (`limits::kernel_reserve_frames`). The marks live with the
//! leaf, the one place a later memory-pressure signal would be raised from (M5).

use crate::frame::{FrameDb, Pfn};

/// Frames a cache holds at most.
pub const CACHE_MAX: usize = 32;
/// Frames moved between a cache and the shared side in one take of its lock.
pub const BATCH: usize = 16;

/// The shared side as a cache sees it (the leaf allocator in the kernel, `palloc::CacheLeaf`; a plain database in some tests): each call
/// is one take of its lock.
pub trait Shared {
    /// Allocate up to `out.len()` frames (each with reference count 1) into `out`; returns how many.
    fn refill(&mut self, out: &mut [Pfn]) -> usize;
    /// Give back frames the cache held (each with reference count 1).
    fn drain(&mut self, frames: &[Pfn]);
}

impl Shared for FrameDb {
    fn refill(&mut self, out: &mut [Pfn]) -> usize {
        let mut n = 0usize;
        for slot in out.iter_mut() {
            match self.alloc() {
                Some(p) => {
                    *slot = p;
                    n = n.saturating_add(1);
                }
                None => break,
            }
        }
        n
    }
    fn drain(&mut self, frames: &[Pfn]) {
        for &p in frames {
            let r = self.dec(p);
            // (a cached frame has exactly one reference, the cache's: anything else is a double free or a free of a shared frame)
            debug_assert!(
                r == Ok(true),
                "frame {p} came back from a cache with a bad count: {r:?}"
            );
        }
    }
}

/// One hart's cache.
#[derive(Debug)]
pub struct FrameCache {
    frames: [Pfn; CACHE_MAX],
    len: usize,
}

impl Default for FrameCache {
    fn default() -> Self {
        Self::new()
    }
}

impl FrameCache {
    pub const fn new() -> FrameCache {
        FrameCache {
            frames: [0; CACHE_MAX],
            len: 0,
        }
    }

    /// Frames held now.
    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// A frame with reference count 1: from the cache, or (when empty) after a refill from `shared`. `None` when the allocator is out of
    /// frames too.
    pub fn alloc(&mut self, shared: &mut impl Shared) -> Option<Pfn> {
        if self.len == 0 {
            self.len = shared.refill(self.frames.get_mut(..BATCH)?);
        }
        self.len = self.len.checked_sub(1)?;
        self.frames.get(self.len).copied()
    }

    /// Give back a frame whose only reference the caller holds (it stays allocated, held by the cache). A full cache drains a batch first.
    pub fn free_sole(&mut self, pfn: Pfn, shared: &mut impl Shared) {
        if self.len >= CACHE_MAX {
            let keep = CACHE_MAX.saturating_sub(BATCH);
            if let Some(out) = self.frames.get(keep..CACHE_MAX) {
                shared.drain(out);
            }
            self.len = keep;
        }
        if let Some(slot) = self.frames.get_mut(self.len) {
            *slot = pfn;
            self.len = self.len.saturating_add(1); // (below CACHE_MAX: just made room)
        }
    }

    /// A frame straight from the allocator (frames are tight): the cache is emptied first, so it holds nothing another hart could need.
    pub fn alloc_tight(&mut self, shared: &mut impl Shared) -> Option<Pfn> {
        self.flush(shared);
        let mut one = [0 as Pfn; 1];
        (shared.refill(&mut one) == 1).then_some(one[0])
    }

    /// Give a frame whose only reference the caller holds straight back to the allocator (frames are tight), the cache emptied with it.
    pub fn free_tight(&mut self, pfn: Pfn, shared: &mut impl Shared) {
        self.flush(shared);
        shared.drain(&[pfn]);
    }

    /// Return every cached frame to the shared side (a hart going offline, a test's end).
    pub fn flush(&mut self, shared: &mut impl Shared) {
        if let Some(out) = self.frames.get(..self.len) {
            shared.drain(out);
        }
        self.len = 0;
    }
}

/// Frames a hart's share of the low mark is: twice [`CACHE_MAX`], so the caches together can never hold the margin between the mark and the reserve.
pub const TIGHT_PER_HART: usize = 64;

/// The marks of `FRAMES_TIGHT` (T255): it rises when the allocator's free frames fall below `low` (the kernel's reserve and [`TIGHT_PER_HART`] for
/// every online hart) and falls when they pass `high` (twice `low`), so it does not flap at the edge.
pub fn tight_marks(reserve: usize, harts: usize) -> (usize, usize) {
    let low = reserve.saturating_add(TIGHT_PER_HART.saturating_mul(harts));
    (low, low.saturating_mul(2))
}

/// The flag after a change of the allocator's free count to `free` (taken under `PALLOC`): up below `low`, down above `high`, else as it was.
pub fn tight_next(was: bool, free: usize, (low, high): (usize, usize)) -> bool {
    if free < low {
        true
    } else if free > high {
        false
    } else {
        was
    }
}
