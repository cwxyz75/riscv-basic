//! What a buffer costs the heap, which is what the owner charges (NET13): not the length of the `Vec` but the pages it commits.
//!
//! The user heap (`heapcore`) serves a request of up to `MEDIUM_MAX` as a run of pages cut from a chunk of `CHUNK_PAGES` pages whose first
//! page is bookkeeping, so a run of `p` pages leaves room for only `(CHUNK_PAGES - 1) / p` runs in a chunk: a 128 KiB ring (32 pages) takes
//! a whole 256 KiB chunk. A larger request is a mapping of its own, exact to the page, and charged no less than the chunk a run of the edge size takes, so that a charge never falls as a ring grows. The footprint is the share of the chunk a run
//! takes, so a pool of charges is never more than the heap commits for them (the chunk's other pages may hold smaller blocks: that is
//! slack in the owner's favour, not a risk).
use alloc::vec::Vec;
use heapcore::{CHUNK_PAGES, MEDIUM_MAX, PAGE};

/// The bytes of heap a block of `n` bytes commits.
pub const fn heap_footprint(n: usize) -> usize {
    if n == 0 {
        return 0;
    }
    let pages = n.div_ceil(PAGE);
    if n > MEDIUM_MAX {
        // (never less than the largest run a chunk holds: the charge does not fall as a ring grows past the edge)
        let own = pages * PAGE;
        let edge = CHUNK_PAGES * PAGE;
        return if own > edge { own } else { edge };
    }
    let per_chunk = (CHUNK_PAGES - 1) / pages;
    // (a chunk's bytes shared by the `per_chunk` runs it holds; never less than the run's own pages)
    let share = (CHUNK_PAGES * PAGE).div_ceil(per_chunk);
    if share > pages * PAGE {
        share
    } else {
        pages * PAGE
    }
}

/// A zeroed `Vec` of `n` bytes, or `None` when the heap cannot give it: a refusal changes nothing.
pub fn try_zeroed(n: usize) -> Option<Vec<u8>> {
    let mut v = Vec::new();
    v.try_reserve_exact(n).ok()?;
    v.resize(n, 0);
    Some(v)
}
