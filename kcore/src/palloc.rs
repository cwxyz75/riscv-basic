//! The leaf frame allocator (T271, OD154 (1), OD224; KERNEL-V1-SPEC 6 and SCHED-SMP-SPEC 3.3 as amended 2026-11-30): the free frame lists
//! of every range the kernel manages, a buddy allocator each ([`crate::buddy`]), over list links of their own carved from boot memory.
//! It hands frames out and takes them back; it knows nothing of reference counts, owners or jobs (the frame database, `crate::frame`, is
//! the layer above, and the caller charges the job). **It allocates nothing and takes no lock**: the kernel wraps one [`Palloc`] in its
//! leaf lock `PALLOC` (after `HEAP`, interrupts off), under which nothing allocates and no other lock is taken, so any code may take a
//! frame under any lock, the heap's included.
//!
//! **The floor.** A request that is not class N ([`Class::N`]: an allocation that must not fail, KT9) is refused when it would leave
//! fewer free frames than the floor; class N may take the floor. The floor is zero until the class-N reserve becomes frames (T271 PR B,
//! OD223).
//!
//! **The per-hart caches** (`crate::fcache`, SCHED-SMP-SPEC 3.10) refill and drain through [`CacheLeaf`], under the same lock. A cached
//! frame is allocated with reference count 1, held by the cache (the amendment of 2026-11-21, which the amendment of 2026-11-30 keeps): so
//! the refill and the drain set and clear the frame's record (`crate::frame::Record`) as the frame leaves and enters the free lists. That
//! write is made under the leaf lock, and is safe because no holder of a frame record can name such a frame (MLK1: records change by compare-and-swap): it is free, or held by
//! the cache alone, and a record is atomic, so the two locks never write one word through two references (OD225).

use crate::buddy::{AuditError, Buddy, Link};
use crate::fcache::Shared;
use crate::frame::{Pfn, Record};
use alloc::vec::Vec;

pub use crate::buddy::{LINK_BYTES, MAX_ORDER};

/// Which allocations may take the floor (KT9, T177).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Class {
    /// An allocation a call can be refused (NO_MEMORY): refused below the floor.
    R,
    /// An allocation that cannot be refused because nobody could be told: may take the floor.
    N,
}

/// Where the links live.
enum Store {
    Heap(Vec<Link>),
    Borrowed(&'static mut [Link]),
}

impl Store {
    fn get(&self) -> &[Link] {
        match self {
            Store::Heap(v) => v,
            Store::Borrowed(s) => s,
        }
    }
    fn get_mut(&mut self) -> &mut [Link] {
        match self {
            Store::Heap(v) => v,
            Store::Borrowed(s) => s,
        }
    }
}

struct Span {
    buddy: Buddy,
    /// Where this range's links start in the store (and its records in the database's: both are laid out in range order).
    off: usize,
}

/// The leaf allocator: see the module comment.
pub struct Palloc {
    spans: Vec<Span>,
    store: Store,
    floor: usize,
}

/// Are these ranges (frame number, count) real ranges of frames: no overflow, links that fit (`u32`, index + 1), no overlap?
pub fn valid_ranges(ranges: &[(Pfn, usize)]) -> bool {
    for (k, &(base, count)) in ranges.iter().enumerate() {
        let Some(end) = base.checked_add(count as u64) else {
            return false;
        };
        if count >= u32::MAX as usize {
            return false;
        }
        for &(b2, c2) in ranges.iter().skip(k.saturating_add(1)) {
            let Some(e2) = b2.checked_add(c2 as u64) else {
                return false;
            };
            if base < e2 && b2 < end {
                return false;
            }
        }
    }
    true
}

impl Palloc {
    /// An allocator over frames `base .. base + count`, all free, with its links on the heap (the host tests).
    pub fn new(base: Pfn, count: usize) -> Palloc {
        let mut store = Store::Heap(alloc::vec![Link::default(); count]);
        let buddy = Buddy::new(base, count, store.get_mut());
        Palloc {
            spans: alloc::vec![Span { buddy, off: 0 }],
            store,
            floor: 0,
        }
    }

    /// An allocator over several ranges (frame number, count), all free, with the links in `links` (the kernel carves it out of boot
    /// memory before any allocator exists). `None` if the ranges are not real ranges ([`valid_ranges`]) or `links` is shorter than
    /// [`Palloc::links_len`] of them. Building it allocates its list of ranges, once; nothing after does.
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: off + count is at most links.len(), checked first
    pub fn with_ranges(ranges: &[(Pfn, usize)], links: &'static mut [Link]) -> Option<Palloc> {
        if links.len() < Palloc::links_len(ranges) || !valid_ranges(ranges) {
            return None;
        }
        let mut spans = Vec::with_capacity(ranges.len());
        let mut off = 0;
        for &(base, count) in ranges {
            let buddy = Buddy::new(base, count, &mut links[off..off + count]);
            spans.push(Span { buddy, off });
            off += count;
        }
        Some(Palloc {
            spans,
            store: Store::Borrowed(links),
            floor: 0,
        })
    }

    /// Entries of links (and of the database's records) the ranges need: one a frame.
    pub fn links_len(ranges: &[(Pfn, usize)]) -> usize {
        ranges
            .iter()
            .map(|r| r.1)
            .fold(0usize, usize::saturating_add)
    }

    /// The frame's index among every range's frames (the index of its link, and of its record in the database), if it is managed.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: off + i is below the store's length (i is inside the range)
    pub fn index(&self, pfn: Pfn) -> Option<usize> {
        self.spans
            .iter()
            .find_map(|s| s.buddy.index(pfn).map(|i| s.off + i))
    }

    /// The span holding `pfn`.
    fn span_of(&self, pfn: Pfn) -> Option<usize> {
        self.spans.iter().position(|s| s.buddy.index(pfn).is_some())
    }

    /// Frames managed.
    pub fn total(&self) -> usize {
        self.spans
            .iter()
            .map(|s| s.buddy.count())
            .fold(0, usize::saturating_add)
    }

    /// Frames free (on the lists; not the caches').
    pub fn free_count(&self) -> usize {
        self.spans
            .iter()
            .map(|s| s.buddy.free_count())
            .fold(0, usize::saturating_add)
    }

    /// The floor: free frames only class N may take.
    pub fn floor(&self) -> usize {
        self.floor
    }

    /// Set the floor (T271 PR B: the class-N reserve, OD223; zero until then).
    pub fn set_floor(&mut self, frames: usize) {
        self.floor = frames;
    }

    /// May a request of `n` frames of `class` be served now (class R: not below the floor)?
    fn admits(&self, n: usize, class: Class) -> bool {
        let free = self.free_count();
        class == Class::N || (free >= n && free.saturating_sub(n) >= self.floor)
    }

    /// Take a block of `2^order` frames from the first range that has one (`None`: none free, or class R would pass the floor).
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: off + count is inside the store by construction
    pub fn alloc(&mut self, order: usize, class: Class) -> Option<Pfn> {
        if order > MAX_ORDER || !self.admits(1usize << order, class) {
            return None;
        }
        let Palloc { spans, store, .. } = self;
        spans.iter_mut().find_map(|s| {
            let window = &mut store.get_mut()[s.off..s.off + s.buddy.count()];
            s.buddy.alloc(window, order)
        })
    }

    /// Take `n` physically contiguous free frames; the first frame number. The request is rounded up to a power of two for the
    /// allocation and the unused tail goes straight back. `None` if no block that large is free, or class R would pass the floor.
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: the block and its tail lie inside the range it came from; order is checked against MAX_ORDER first
    pub fn alloc_contiguous(&mut self, n: usize, class: Class) -> Option<Pfn> {
        if n == 0 || !self.admits(n, class) {
            return None;
        }
        let order = n.checked_next_power_of_two()?.trailing_zeros() as usize;
        if order > MAX_ORDER {
            return None;
        }
        let Palloc { spans, store, .. } = self;
        for s in spans.iter_mut() {
            let window = &mut store.get_mut()[s.off..s.off + s.buddy.count()];
            if let Some(pfn) = s.buddy.alloc(window, order) {
                let tail = (1usize << order) - n;
                if tail > 0 {
                    s.buddy.free_run(window, pfn + n as u64, tail);
                }
                return Some(pfn);
            }
        }
        None
    }

    /// Give back a block of `2^order` frames at `pfn`. **Precondition** (the layer above guarantees it): it was handed out by this
    /// allocator, whole, and is not free; a frame outside every range is ignored (a debug build stops).
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: off + count is inside the store by construction
    pub fn free(&mut self, pfn: Pfn, order: usize) {
        let Some(k) = self.span_of(pfn) else {
            debug_assert!(false, "frame {pfn:#x} is not managed by the allocator");
            return;
        };
        let Palloc { spans, store, .. } = self;
        let s = &mut spans[k];
        let window = &mut store.get_mut()[s.off..s.off + s.buddy.count()];
        s.buddy.free_block(window, pfn, order);
    }

    /// Give back `n` frames from `pfn` (a run of one range), as the largest aligned blocks that fit. Precondition as [`Palloc::free`].
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: off + count is inside the store by construction
    pub fn free_run(&mut self, pfn: Pfn, n: usize) {
        let Some(k) = self.span_of(pfn) else {
            debug_assert!(n == 0, "frame {pfn:#x} is not managed by the allocator");
            return;
        };
        let Palloc { spans, store, .. } = self;
        let s = &mut spans[k];
        let window = &mut store.get_mut()[s.off..s.off + s.buddy.count()];
        s.buddy.free_run(window, pfn, n);
    }

    /// Is a block of `order` or larger free in some range (allocation-free)?
    pub fn has_order(&self, order: usize) -> bool {
        self.spans.iter().any(|s| s.buddy.has_order(order))
    }

    /// The free blocks of every range as `(first frame, order)`, lowest address first within each range (tests and diagnostics: it
    /// allocates the list, so never under the kernel's leaf lock).
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: off + count is inside the store by construction
    pub fn free_blocks(&self) -> Vec<(Pfn, usize)> {
        let mut out = Vec::new();
        for s in &self.spans {
            let window = &self.store.get()[s.off..s.off + s.buddy.count()];
            out.extend(s.buddy.free_blocks(window));
        }
        out
    }

    /// Check every range's free lists against its links and against `held` (by frame number: is the frame in use above the
    /// allocator?): see `Buddy::audit`. Allocates nothing.
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: off + count is inside the store by construction
    pub fn audit(&self, held: &dyn Fn(Pfn) -> bool) -> Result<(), AuditError> {
        for s in &self.spans {
            let window = &self.store.get()[s.off..s.off + s.buddy.count()];
            let base = s.buddy.base();
            s.buddy.audit(window, &|i| held(base + i as u64))?;
        }
        Ok(())
    }
}

/// The per-hart caches' side of the leaf (`fcache::Shared`): each call is one take of the leaf lock, in the kernel. A frame a refill takes
/// gets reference count 1 in its record, held by the cache; a frame a drain gives back must have exactly that one reference, which the
/// drain clears before the frame goes back on the lists. `records` is indexed as the allocator's links are ([`Palloc::index`]).
pub struct CacheLeaf<'a> {
    pub palloc: &'a mut Palloc,
    pub records: &'a [Record],
    /// The class of the cache's requests (KT9).
    pub class: Class,
}

impl Shared for CacheLeaf<'_> {
    fn refill(&mut self, out: &mut [Pfn]) -> usize {
        let mut n = 0usize;
        while let Some(slot) = out.get_mut(n) {
            // (only the frame the caller asked for may come from below the floor: the rest of the batch is class R, so a class-N refill never
            // carries the floor into a cache where class-R callers on that hart would find it)
            let class = if n == 0 { self.class } else { Class::R };
            let Some(p) = self.palloc.alloc(0, class) else {
                break;
            };
            let held = self
                .palloc
                .index(p)
                .and_then(|i| self.records.get(i))
                .is_some_and(Record::hold_sole);
            // (a free frame with references, or no record: the two layers disagree; the frame stays out of every list rather than be handed
            // out twice, and a debug build stops)
            debug_assert!(
                held,
                "frame {p} was free in the allocator but has references"
            );
            if held {
                *slot = p;
                n = n.saturating_add(1);
            }
        }
        n
    }

    fn drain(&mut self, frames: &[Pfn]) {
        for &p in frames {
            let rec = self.palloc.index(p).and_then(|i| self.records.get(i));
            let sole = rec.is_some_and(Record::release_sole);
            // (a cached frame has exactly one reference, the cache's: anything else is a double free or a free of a shared frame; the frame is
            // kept off the lists, never freed while someone holds it, and a debug build stops)
            debug_assert!(
                sole,
                "frame {p} came back from a cache with a bad count: {:?}",
                rec.map(Record::refs)
            );
            if sole {
                self.palloc.free(p, 0);
            }
        }
    }
}

/// The kernel heap's side of the leaf for requests above the slabs' largest class (T271 PR B; KERNEL-V1-SPEC 4.2: "larger requests are whole
/// frame runs from the buddy allocator, addressed through the direct map"): each call is one take of the leaf lock, in the kernel. A run is
/// a block of `2^order` frames (`slab::run_order` of the request, the size `job::charged_bytes` charges), so it is aligned to its own size;
/// every frame of it gets reference count 1 in its record, held by the heap, and the first frame's record keeps the run's order
/// (`Record::run_order`), which the free checks: a free that names a frame that does not start a run of that order changes nothing. As the
/// caches' moves (OD225), the records are written under the leaf lock, except a run's cached mark (MLK4), which the heap's caches set and clear with a
/// compare-and-swap on the hart that holds the run: no holder of a frame record can name a frame that is free or a
/// heap run's.
pub struct RunLeaf<'a> {
    pub palloc: &'a mut Palloc,
    pub records: &'a [Record],
}

impl RunLeaf<'_> {
    /// The records of the `2^order` frames from `pfn`, if every one is managed (a block never straddles two ranges).
    fn records_of(&self, pfn: Pfn, order: usize) -> Option<&[Record]> {
        let i = self.palloc.index(pfn)?;
        let n = 1usize.checked_shl(u32::try_from(order).ok()?)?;
        self.records.get(i..i.checked_add(n)?)
    }

    /// Take a run of `2^order` frames for the heap (`None`: no block that large, or class R would pass the floor; nothing changed).
    pub fn take(&mut self, order: usize, class: Class) -> Option<Pfn> {
        let pfn = self.palloc.alloc(order, class)?;
        let ok = self.records_of(pfn, order).is_some_and(|recs| {
            recs.iter().all(|r| r.refs() == 0)
                && recs.first().is_some_and(|r| r.mark_run(order))
                && recs.iter().all(Record::hold_sole)
        });
        // (a free block whose frames have references or a mark: the two layers disagree; the block stays out of every list rather than be
        // handed out twice, and a debug build stops)
        debug_assert!(ok, "a free block at {pfn} has references or a run mark");
        ok.then_some(pfn)
    }

    /// Give back the run of `2^order` frames from `pfn`. `false` (nothing changed) if `pfn` does not start a heap run of that order, or a
    /// frame of it does not have exactly the heap's one reference: a stray or double free, never put on the free lists.
    pub fn give(&mut self, pfn: Pfn, order: usize) -> bool {
        let Some(recs) = self.records_of(pfn, order) else {
            return false;
        };
        if recs.iter().any(|r| r.refs() != 1)
            || recs.first().and_then(Record::run_order) != Some(order)
            || recs.first().is_some_and(Record::run_cached)
        {
            return false;
        }
        // (MLK4: the run's mark is written by the heap's caches with no lock, so the compare-and-swap that clears it is the gate: of two frees of one run, the
        // one that does not clear it changes nothing)
        if !recs.first().is_some_and(|r| r.unmark_run(order)) {
            return false;
        }
        for r in recs {
            let sole = r.release_sole();
            debug_assert!(sole, "a heap run's frame lost its count while it was freed");
        }
        self.palloc.free(pfn, order);
        true
    }
}
