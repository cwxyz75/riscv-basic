//! The frame database: which physical frames exist and who holds them. Reference counts exist from day one so sharing and copy-on-write
//! are not a redesign later (OS-ARCHITECTURE.md, 6.1).
//!
//! Frames are identified by frame number (`Pfn`, the physical address >> 12). Since T271 (OD154 (2), OD224) the database is a layer above
//! the frame allocator: it keeps one [`Record`] a frame (its reference count and, in debug builds, its IOMMU mark) in an array of its own
//! (on the heap in the host tests, carved from boot memory in the kernel: never the heap), and takes its frames from an allocator through
//! [`FrameSource`]: the leaf allocator (`crate::palloc::Palloc`) it owns in the host tests, the kernel's leaf behind its own lock
//! (`PALLOC`) in the kernel. An allocated frame has a count of at least 1; a count that falls to 0 gives the frame back to the allocator.
//! Every frame the allocator does not list free has a count (the per-hart caches' frames have 1, held by the cache: `crate::palloc`), so
//! the audit holds the two layers to "free in the allocator exactly when no reference". Misuse (freeing a free frame, touching a frame
//! outside the ranges) is an error value, never a panic, because the callers are driven by user-controlled state.
//!
//! **The record** is a type of its own whose size ([`RECORD_BYTES`]) the boot carve-out reads, reached only through its methods: a pin
//! count or an owner word (reclaim, M5) is a change to the record and its methods, not to the allocator or the callers.

use crate::buddy::{AuditError, Link};
use crate::palloc::{Class, Palloc};
use crate::sync::{AtomicU32, Ordering};
use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;

pub const PAGE_SIZE: u64 = 4096;

/// A physical frame number.
pub type Pfn = u64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameError {
    /// The frame is not in the range this database manages.
    NotManaged,
    /// The frame is managed but free.
    NotAllocated,
    /// The reference count would overflow.
    Overflow,
}

/// One frame's record in the database. All-zero is a valid value (a frame with no reference), so boot memory needs no initialisation but
/// a clear. Its words are atomic: the database writes them under `FRAME`, and the leaf allocator writes the count of a frame passing between
/// its free lists and a per-hart cache under `PALLOC` (a frame no holder of `FRAME` can name), so no word is ever written through two
/// references at once.
#[derive(Debug)]
#[repr(C)]
pub struct Record {
    /// Holders of the frame; 0 means free.
    refs: AtomicU32,
    /// Device mappings that name the frame (IOMMU6: kept in debug builds only, by `FrameDb::io_mark`; saturating), so that freeing a frame
    /// a device can still reach is caught at the free.
    io: AtomicU32,
    /// The kernel heap's run that starts at this frame (T271 PR B, KERNEL-V1-SPEC 4.2: a request above the slabs' largest class is a
    /// whole block of frames): its order plus one, 0 for any other frame. Written under `PALLOC` as the run leaves and enters the free
    /// lists (`crate::palloc::RunLeaf`), so the heap's free of a run is checked against what was handed out.
    run: AtomicU32,
}

/// Bytes of a record per frame (the boot carve-out reads it).
pub const RECORD_BYTES: usize = core::mem::size_of::<Record>();

impl Default for Record {
    fn default() -> Self {
        Self::new()
    }
}

impl Record {
    /// A record with no reference.
    pub fn new() -> Record {
        Record {
            refs: AtomicU32::new(0),
            io: AtomicU32::new(0),
            run: AtomicU32::new(0),
        }
    }

    /// The order of the heap run that starts at this frame, if one does.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: a non-zero mark is an order plus one
    pub fn run_order(&self) -> Option<usize> {
        match self.run.load(Ordering::Acquire) {
            0 => None,
            k => Some(k as usize - 1),
        }
    }

    /// Mark this frame as the first of a heap run of `order` (0 becomes `order + 1`); `false` (nothing changed) if it was marked.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: an order is at most `buddy::MAX_ORDER`, far below u32::MAX
    pub(crate) fn mark_run(&self, order: usize) -> bool {
        self.run
            .compare_exchange(0, order as u32 + 1, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    /// Clear the mark of a heap run of `order` (`order + 1` becomes 0); `false` (nothing changed) if the frame is not the first of such a run.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: as `mark_run`
    pub(crate) fn unmark_run(&self, order: usize) -> bool {
        self.run
            .compare_exchange(order as u32 + 1, 0, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    /// The reference count (0: free).
    pub fn refs(&self) -> u32 {
        self.refs.load(Ordering::Acquire)
    }

    /// The frame leaves the free lists for its first holder: 0 becomes 1. `false` (nothing changed) if it had references: the two layers
    /// disagree.
    pub fn hold_sole(&self) -> bool {
        self.refs
            .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    /// The frame's one holder lets it go and it returns to the free lists: 1 becomes 0, and the IOMMU mark (debug builds) is checked and
    /// cleared. `false` (nothing changed) if it did not have exactly one reference.
    pub fn release_sole(&self) -> bool {
        if self
            .refs
            .compare_exchange(1, 0, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return false;
        }
        self.clear_io();
        true
    }

    /// The IO3 check of a frame being freed, and its mark cleared (a saturated mark, `u32::MAX`, is no longer known: not asserted on, and
    /// reset by the free).
    fn clear_io(&self) {
        let io = self.io.swap(0, Ordering::AcqRel);
        debug_assert!(
            io == 0 || io == u32::MAX,
            "IO3: a frame is freed while a device mapping names it"
        );
    }

    /// Add a reference to an allocated frame. A compare-and-swap, as the cache's moves are (OD225): a count a misused `free_sole` changed under
    /// `PALLOC` meanwhile is seen, not overwritten.
    fn inc(&self) -> Result<(), FrameError> {
        let mut n = self.refs();
        loop {
            match n {
                0 => return Err(FrameError::NotAllocated),
                u32::MAX => return Err(FrameError::Overflow),
                _ => {}
            }
            match self.refs.compare_exchange(
                n,
                n.saturating_add(1),
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Ok(()),
                Err(now) => n = now,
            }
        }
    }

    /// Drop a reference; `Ok(true)` if it was the last (the count is then 0 and the caller gives the frame back to the allocator). A
    /// compare-and-swap, as [`Record::inc`].
    fn dec(&self) -> Result<bool, FrameError> {
        let mut n = self.refs();
        loop {
            if n == 0 {
                return Err(FrameError::NotAllocated);
            }
            match self.refs.compare_exchange(
                n,
                n.saturating_sub(1),
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) if n == 1 => {
                    self.clear_io();
                    return Ok(true);
                }
                Ok(_) => return Ok(false),
                Err(now) => n = now,
            }
        }
    }

    fn io_mark(&self) {
        let n = self.io.load(Ordering::Acquire);
        self.io.store(n.saturating_add(1), Ordering::Release);
    }

    fn io_unmark(&self) {
        let n = self.io.load(Ordering::Acquire);
        if n != u32::MAX {
            self.io.store(n.saturating_sub(1), Ordering::Release);
        }
    }
}

/// Where the database takes its frames from and gives them back to (T271): the leaf allocator. Allocation-free, every call; the kernel's
/// takes the leaf lock for each.
pub trait FrameSource: Send {
    /// A block of `2^order` frames (`None`: none free).
    fn alloc(&mut self, order: usize) -> Option<Pfn>;
    /// `n` contiguous frames, the rounded-up tail already given back (`None`: no block that large).
    fn alloc_contiguous(&mut self, n: usize) -> Option<Pfn>;
    /// Give back a block of `2^order` frames the database held.
    fn free(&mut self, pfn: Pfn, order: usize);
    /// Frames managed.
    fn total(&self) -> usize;
    /// Frames free in the allocator.
    fn free_count(&self) -> usize;
    /// Is a block of `order` or larger free?
    fn has_order(&self, order: usize) -> bool;
    /// The allocator's audit against `held` (is the frame in use above it?).
    fn audit(&self, held: &dyn Fn(Pfn) -> bool) -> Result<(), AuditError>;
}

impl FrameSource for Palloc {
    fn alloc(&mut self, order: usize) -> Option<Pfn> {
        Palloc::alloc(self, order, Class::R)
    }
    fn alloc_contiguous(&mut self, n: usize) -> Option<Pfn> {
        Palloc::alloc_contiguous(self, n, Class::R)
    }
    fn free(&mut self, pfn: Pfn, order: usize) {
        Palloc::free(self, pfn, order);
    }
    fn total(&self) -> usize {
        Palloc::total(self)
    }
    fn free_count(&self) -> usize {
        Palloc::free_count(self)
    }
    fn has_order(&self, order: usize) -> bool {
        Palloc::has_order(self, order)
    }
    fn audit(&self, held: &dyn Fn(Pfn) -> bool) -> Result<(), AuditError> {
        Palloc::audit(self, held)
    }
}

/// Where the records live.
enum Records {
    Heap(Vec<Record>),
    Shared(&'static [Record]),
}

impl Records {
    fn get(&self) -> &[Record] {
        match self {
            Records::Heap(v) => v,
            Records::Shared(s) => s,
        }
    }
}

/// The allocator the database takes from: its own (the host tests), or an outside one (the kernel's leaf, behind its lock).
enum Source {
    Own(Palloc),
    Outside(Box<dyn FrameSource>),
}

impl Source {
    fn get(&self) -> &dyn FrameSource {
        match self {
            Source::Own(p) => p,
            Source::Outside(s) => &**s,
        }
    }
    fn get_mut(&mut self) -> &mut dyn FrameSource {
        match self {
            Source::Own(p) => p,
            Source::Outside(s) => &mut **s,
        }
    }
}

pub struct FrameDb {
    /// The ranges, `(first frame, count, index of its first record)`.
    spans: Vec<(Pfn, usize, usize)>,
    records: Records,
    source: Source,
}

/// The ranges with the index of each one's first record (the records, like the allocator's links, are laid out in range order).
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: the counts of valid ranges sum to at most the number of frames below 2^52
fn spans_of(ranges: &[(Pfn, usize)]) -> Vec<(Pfn, usize, usize)> {
    let mut off = 0;
    ranges
        .iter()
        .map(|&(base, count)| {
            let s = (base, count, off);
            off += count;
            s
        })
        .collect()
}

impl FrameDb {
    /// A database over frames `base .. base + count`, all free, with its records and its own allocator on the heap (the host tests).
    pub fn new(base: Pfn, count: usize) -> FrameDb {
        FrameDb {
            spans: alloc::vec![(base, count, 0)],
            records: Records::Heap((0..count).map(|_| Record::new()).collect()),
            source: Source::Own(Palloc::new(base, count)),
        }
    }

    /// A database over several ranges (frame number, count), all free, with its own allocator over `links` and its records in `records`.
    /// `None` if the ranges are not real ranges (`palloc::valid_ranges`) or either slice is smaller than [`FrameDb::meta_len`] of them.
    #[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under (the frame database, built once)
    pub fn with_ranges(
        ranges: &[(Pfn, usize)],
        links: &'static mut [Link],
        records: &'static [Record],
    ) -> Option<FrameDb> {
        let palloc = Palloc::with_ranges(ranges, links)?;
        if records.len() < FrameDb::meta_len(ranges) {
            return None;
        }
        Some(FrameDb {
            spans: spans_of(ranges),
            records: Records::Shared(records),
            source: Source::Own(palloc),
        })
    }

    /// A database over several ranges whose frames an outside allocator hands out (the kernel's leaf), with its records in `records`
    /// (which the allocator's cache side shares: `palloc::CacheLeaf`). The allocator must manage exactly these ranges, in this order, all
    /// free. `None` as [`FrameDb::with_ranges`].
    pub fn over(
        ranges: &[(Pfn, usize)],
        records: &'static [Record],
        source: Box<dyn FrameSource>,
    ) -> Option<FrameDb> {
        if records.len() < FrameDb::meta_len(ranges)
            || !crate::palloc::valid_ranges(ranges)
            || source.total() != FrameDb::meta_len(ranges)
        {
            return None;
        }
        Some(FrameDb {
            spans: spans_of(ranges),
            records: Records::Shared(records),
            source: Source::Outside(source),
        })
    }

    /// Entries of metadata (records, and the allocator's links) the ranges need: one a frame.
    pub fn meta_len(ranges: &[(Pfn, usize)]) -> usize {
        Palloc::links_len(ranges)
    }

    /// The record of `pfn`.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: off + i is below the records' length (i is inside the range, checked)
    fn record(&self, pfn: Pfn) -> Result<&Record, FrameError> {
        for &(base, count, off) in &self.spans {
            if let Some(i) = pfn.checked_sub(base).filter(|&i| i < count as u64) {
                return self
                    .records
                    .get()
                    .get(off + i as usize)
                    .ok_or(FrameError::NotManaged);
            }
        }
        Err(FrameError::NotManaged)
    }

    /// The free blocks of every range as `(first frame, order)`, lowest address first within each range (for tests and diagnostics). `None` for
    /// a database over an outside allocator (the list would be made under the leaf lock, under which nothing allocates: ask the allocator).
    pub fn free_blocks(&self) -> Option<Vec<(Pfn, usize)>> {
        match &self.source {
            Source::Own(p) => Some(p.free_blocks()),
            Source::Outside(_) => None,
        }
    }

    /// Is a block of `order` or larger free?
    pub fn has_order(&self, order: usize) -> bool {
        self.source.get().has_order(order)
    }

    pub fn total(&self) -> usize {
        self.source.get().total()
    }

    pub fn free_count(&self) -> usize {
        self.source.get().free_count()
    }

    /// Does the database manage this frame (as opposed to device memory, which it never sees)?
    pub fn is_managed(&self, pfn: Pfn) -> bool {
        self.record(pfn).is_ok()
    }

    /// Take `n` physically contiguous free frames (each with reference count 1); the first frame number. The allocator rounds the request
    /// up to a power of two and gives the unused tail straight back. `None` if no block that large is free.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: the run lies inside one range of the allocator
    pub fn alloc_contiguous(&mut self, n: usize) -> Option<Pfn> {
        let pfn = self.source.get_mut().alloc_contiguous(n)?;
        for p in pfn..pfn + n as u64 {
            let held = self.record(p).is_ok_and(Record::hold_sole);
            debug_assert!(held, "frame {p} came from the allocator with references");
        }
        Some(pfn)
    }

    /// Take a free frame (reference count 1).
    pub fn alloc(&mut self) -> Option<Pfn> {
        let pfn = self.source.get_mut().alloc(0)?;
        let held = self.record(pfn).is_ok_and(Record::hold_sole);
        debug_assert!(held, "frame {pfn} came from the allocator with references");
        Some(pfn)
    }

    /// Add a reference to an allocated frame.
    pub fn inc(&mut self, pfn: Pfn) -> Result<(), FrameError> {
        self.record(pfn)?.inc()
    }

    /// Drop a reference; `Ok(true)` if that freed the frame. The count is cleared before the frame goes back to the allocator, so the
    /// frame is never on the free lists with a reference.
    pub fn dec(&mut self, pfn: Pfn) -> Result<bool, FrameError> {
        let freed = self.record(pfn)?.dec()?;
        if freed {
            self.source.get_mut().free(pfn, 0);
        }
        Ok(freed)
    }

    /// A device mapping names the frame (IOMMU6, debug builds: the mark is checked by `dec`, which must never free a marked frame).
    /// Taken after the mapping's hold on the frame's VMO and before any leaf names the frame; dropped by `io_unmark` after the
    /// mapping's fence and before its hold is dropped.
    #[cfg(debug_assertions)]
    pub fn io_mark(&mut self, pfn: Pfn) {
        if let Ok(r) = self.record(pfn) {
            r.io_mark();
        }
    }

    /// Drop one `io_mark`. A saturated count stays saturated (the true count is no longer known), and the IO3 assertion of the free
    /// skips it: a frame mapped more than `u32::MAX - 1` times at once loses the check, never a free that is allowed.
    #[cfg(debug_assertions)]
    pub fn io_unmark(&mut self, pfn: Pfn) {
        if let Ok(r) = self.record(pfn) {
            r.io_unmark();
        }
    }

    /// The reference count of an allocated frame (`None` if free or unmanaged).
    pub fn refs(&self, pfn: Pfn) -> Option<u32> {
        let n = self.record(pfn).ok()?.refs();
        (n != 0).then_some(n)
    }

    /// Check both layers: the allocator's free lists and links are consistent, and a frame is free in the allocator exactly when its record
    /// has no reference (no frame both free and counted, none counted by nobody and on no list): see `Buddy::audit`.
    pub fn audit(&self) -> Result<(), String> {
        let held = |p: Pfn| self.record(p).is_ok_and(|r| r.refs() != 0);
        self.source
            .get()
            .audit(&held)
            .map_err(|e| alloc::format!("{e}"))
    }
}
