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
//! **The record** is a type of its own whose size ([`RECORD_BYTES`]) the boot carve-out reads, reached only through its methods: an owner word
//! (reclaim, M5) is a change to the record and its methods, not to the allocator or the callers.
//!
//! **Pins** (T323, KERNEL-V1-SPEC 4.1 as amended 2026-12-01). The record has a pin count beside its reference count. A pin says "do not take this
//! frame from its holders now": reclaim skips a pinned frame (`FrameDb::is_pinned`), the write-out path pins the page it is writing, and a device
//! mapping pins the frames it names. **A pin holds a reference** (`FrameDb::pin` adds one and the pin; `FrameDb::unpin` drops the pin and that
//! reference, and frees the frame if it was the last), as NT's probe-and-lock and Linux's `get_page` do: whatever else happens to the frame's other
//! holders (the VMO that had it is shrunk or destroyed, a mapping goes), the frame stays allocated until the pin is dropped, so a device or a
//! write still reaching it never reaches a free frame. So `pins <= refs` always, and a `dec` that would take a reference a pin holds (the holder
//! drops one more than it had) is refused with nothing changed ([`FrameError::Pinned`]). The audit holds `pins <= refs`.

use crate::buddy::{AuditError, Link};
use crate::palloc::{Class, Palloc};
use crate::sync::{AtomicU32, AtomicU64, Ordering};
use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;

pub const PAGE_SIZE: u64 = 4096;
const _: () = assert!(
    PAGE_SIZE == kshared::elf::PAGE_SIZE,
    "the ELF parser lays segments out in these pages"
);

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
    /// A drop of a reference that a pin holds (T323): the references the frame has left are its pins', so a holder's `dec` is one too many.
    /// Nothing changed.
    Pinned,
    /// An unpin of a frame that has no pin (the pins must balance). Nothing changed.
    NotPinned,
}

/// One frame's record in the database. All-zero is a valid value (a frame with no reference), so boot memory needs no initialisation but
/// a clear. Its words are atomic, and **every change of one is a compare-and-swap** (MLK1, OD315 (1)): the database changes the count of a
/// frame leaving the allocator for its first holder (0 to 1) and of its last holder giving it back (1 to 0), a pin and an unpin, and the
/// debug IOMMU mark, with no lock, from any hart; the leaf allocator changes the count of a frame passing between its free lists and a per-hart
/// cache under `PALLOC` the same way. So no word is ever written through two references at once, and no holder of a lock is needed to change a
/// record: `FRAME` is taken only by the frame ledger's audit, with the other harts paused.
#[derive(Debug)]
#[repr(C)]
pub struct Record {
    /// The reference count (the low half, 0 means free) and the pin count (T323, the high half) **in one word**, so a decision that compares them (a drop that
    /// would take a reference a pin holds, `pins <= refs`) and the change it makes are one compare-and-swap: no pin and unpin of other harts between the read and the
    /// swap can make the two halves look as they were. A pin holds one of the references (`pin` adds both in one step).
    rp: AtomicU64,
    /// Device mappings that name the frame (IOMMU6: kept in debug builds only, by `FrameDb::io_mark`; saturating), so that freeing a frame
    /// a device can still reach is caught at the free. Set and cleared by compare-and-swap (MLK1): the IOMMU's map and unmap paths hold no frame
    /// lock, so two maps of one frame on two harts each add theirs.
    io: AtomicU32,
    /// The kernel heap's run that starts at this frame (T271 PR B, KERNEL-V1-SPEC 4.2: a request above the slabs' largest class is a
    /// whole block of frames): its order plus one, 0 for any other frame. Written under `PALLOC` as the run leaves and enters the free
    /// lists (`crate::palloc::RunLeaf`), so the heap's free of a run is checked against what was handed out. Above the cached bit: the frame
    /// ledger's count of the mappings that name the frame (`Record::note_mapping`), non-zero only inside one audit, with every other hart stopped.
    run: AtomicU32,
}

/// The bit of a record's run mark that says the run is in a hart's cache (`Record::cache_run`, MLK4); the order plus one is below it.
const RUN_CACHED: u32 = 1 << 16;

/// The frame ledger's mapping count in a record's run word: one mapping, and the bits that hold the count (those above [`RUN_CACHED`]).
const NOTE: u32 = RUN_CACHED << 1;
const NOTES: u32 = !(NOTE - 1);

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
            rp: AtomicU64::new(0),
            io: AtomicU32::new(0),
            run: AtomicU32::new(0),
        }
    }

    /// The order of the heap run that starts at this frame, if one does (cached or not).
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: a non-zero mark (below the cached bit) is an order plus one
    pub fn run_order(&self) -> Option<usize> {
        match self.run.load(Ordering::Acquire) & (RUN_CACHED - 1) {
            0 => None,
            k => Some(k as usize - 1),
        }
    }

    /// Is the run that starts at this frame in a hart's cache (MLK4)?
    pub fn run_cached(&self) -> bool {
        self.run.load(Ordering::Acquire) & RUN_CACHED != 0
    }

    /// A heap run of `order` that starts here goes into a hart's cache (MLK4, `crate::runcache`): its mark gains the cached bit, by one compare-and-swap, so a
    /// second free of the same run (or the free of a run of another order) fails here, where it is made, and no run is ever in two caches. `false` (nothing
    /// changed) if the frame is not the first of a live run of `order`.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: as `mark_run`
    pub fn cache_run(&self, order: usize) -> bool {
        let live = order as u32 + 1;
        self.run
            .compare_exchange(live, live | RUN_CACHED, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    /// A cached run of `order` is handed out, or drained to the leaf (which unmarks it): the cached bit goes. `false` if it was not cached as such.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: as `mark_run`
    pub fn uncache_run(&self, order: usize) -> bool {
        let live = order as u32 + 1;
        self.run
            .compare_exchange(live | RUN_CACHED, live, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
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

    /// One mapping of the frame seen by the frame ledger's audit. Saturating at 32,767: a saturated count is below the references of a frame that has an
    /// owner besides its mappings, so such a frame is never taken for one with none; a frame with none and more mappings than that is not counted, and the
    /// audit reports it as a frame with no owner.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: not saturated, so one more note fits
    fn note_mapping(&self) {
        let w = self.run.load(Ordering::Relaxed);
        if w & NOTES != NOTES {
            self.run.store(w + NOTE, Ordering::Relaxed);
        }
    }

    /// Take the mappings noted (the count goes back to 0): were there any, and are they, with the pins, all the references the frame has?
    fn take_mappings(&self) -> bool {
        let w = self.run.load(Ordering::Relaxed);
        self.run.store(w & !NOTES, Ordering::Relaxed);
        let notes = u64::from((w & NOTES) / NOTE);
        notes != 0 && u64::from(self.refs()) == notes.saturating_add(u64::from(self.pins()))
    }

    /// The reference count (0: free).
    pub fn refs(&self) -> u32 {
        self.rp.load(Ordering::Acquire) as u32
    }

    /// The pin count (T323).
    pub fn pins(&self) -> u32 {
        (self.rp.load(Ordering::Acquire) >> 32) as u32
    }

    /// One compare-and-swap of the packed word from `from` to `to`. The negative control `fault-frame-plain-store` makes it a plain store, which two harts
    /// dropping the last two references at once both win: the frame is then never given back (the shuttle and loom tests of `frame_concurrency` must fail).
    fn swap_rp(&self, from: u64, to: u64) -> Result<u64, u64> {
        if cfg!(feature = "fault-frame-plain-store") {
            self.rp.store(to, Ordering::Release);
            return Ok(from);
        }
        self.rp
            .compare_exchange(from, to, Ordering::AcqRel, Ordering::Acquire)
    }

    /// Add a pin to an allocated frame: a reference and the pin in one step (`NotAllocated`, `Overflow`), so `pins <= refs` holds throughout.
    fn pin(&self) -> Result<(), FrameError> {
        let mut w = self.rp.load(Ordering::Acquire);
        loop {
            match w as u32 {
                0 => return Err(FrameError::NotAllocated),
                u32::MAX => return Err(FrameError::Overflow),
                _ => {}
            }
            match self.swap_rp(w, w.wrapping_add(1 | 1 << 32)) {
                Ok(_) => return Ok(()),
                Err(now) => w = now,
            }
        }
    }

    /// Drop a pin, not yet its reference (`FrameDb::unpin` drops that, and frees the frame if it was the last): the pin goes first, so `pins <= refs`
    /// holds throughout. `NotPinned` (nothing changed) when there is none. A compare-and-swap, as [`Record::inc`].
    fn unpin_count(&self) -> Result<(), FrameError> {
        let mut w = self.rp.load(Ordering::Acquire);
        loop {
            if w >> 32 == 0 {
                return Err(FrameError::NotPinned);
            }
            match self.swap_rp(w, w.wrapping_sub(1 << 32)) {
                Ok(_) => return Ok(()),
                Err(now) => w = now,
            }
        }
    }

    /// The frame leaves the free lists for its first holder: 0 becomes 1. `false` (nothing changed) if it had references: the two layers
    /// disagree.
    pub fn hold_sole(&self) -> bool {
        self.rp
            .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    /// The frame's one holder lets it go and it returns to the free lists: 1 becomes 0, and the IOMMU mark (debug builds) is checked and
    /// cleared. `false` (nothing changed) if it did not have exactly one reference, or is pinned (a frame in a cache has no pin: nobody can name it):
    /// one swap of the word, from one reference and no pin.
    pub fn release_sole(&self) -> bool {
        if self
            .rp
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
        let mut w = self.rp.load(Ordering::Acquire);
        loop {
            match w as u32 {
                0 => return Err(FrameError::NotAllocated),
                u32::MAX => return Err(FrameError::Overflow),
                _ => {}
            }
            match self.rp.compare_exchange(
                w,
                w.wrapping_add(1),
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Ok(()),
                Err(now) => w = now,
            }
        }
    }

    /// Drop a reference; `Ok(true)` if it was the last (the count is then 0 and the caller gives the frame back to the allocator). A
    /// compare-and-swap of the packed word, as [`Record::inc`]: the pins the decision reads are the pins the swap changes the count against.
    fn dec(&self) -> Result<bool, FrameError> {
        let mut w = self.rp.load(Ordering::Acquire);
        loop {
            let (n, p) = (w as u32, (w >> 32) as u32);
            if n == 0 {
                return Err(FrameError::NotAllocated);
            }
            // (T323: a reference a pin holds is the pin's to drop: a holder that drops one more than it had would free the frame under it)
            if p >= n {
                return Err(FrameError::Pinned);
            }
            match self.swap_rp(w, w.wrapping_sub(1)) {
                Ok(_) if n == 1 => {
                    self.clear_io();
                    return Ok(true);
                }
                Ok(_) => return Ok(false),
                Err(now) => w = now,
            }
        }
    }

    /// Drop a reference that is not the last: `Ok(true)` when the count fell (it was 2 or more), `Ok(false)` when it is 1 or the references left are pins'
    /// (nothing changed: the last reference goes through [`Record::dec`], with the frame's return to the allocator, and reports a pinned one). A
    /// compare-and-swap, as [`Record::dec`]. A count above 1 falls with no lock (T311): no frame leaves its holders, and the audit of the two layers
    /// ("free in the allocator exactly when no reference") cannot tell.
    fn dec_shared(&self) -> Result<bool, FrameError> {
        let mut w = self.rp.load(Ordering::Acquire);
        loop {
            let (n, p) = (w as u32, (w >> 32) as u32);
            match n {
                0 => return Err(FrameError::NotAllocated),
                1 => return Ok(false),
                _ => {}
            }
            // (T323: as `dec`; `Ok(false)` sends the caller to `dec`, which reports it)
            if p >= n {
                return Ok(false);
            }
            match self.swap_rp(w, w.wrapping_sub(1)) {
                Ok(_) => return Ok(true),
                Err(now) => w = now,
            }
        }
    }

    /// One more device mapping names the frame (saturating at `u32::MAX`). A compare-and-swap (MLK1): the IOMMU's map paths do not hold `FRAME`.
    #[cfg(debug_assertions)] // (its only caller, `FrameDb::io_mark`, is debug-only)
    fn io_mark(&self) {
        let mut n = self.io.load(Ordering::Acquire);
        loop {
            match self.io.compare_exchange(
                n,
                n.saturating_add(1),
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return,
                Err(now) => n = now,
            }
        }
    }

    /// One device mapping fewer (a saturated count stays saturated: the true count is no longer known). A compare-and-swap, as `io_mark`.
    #[cfg(debug_assertions)] // (its only caller, `FrameDb::io_unmark`, is debug-only)
    fn io_unmark(&self) {
        let mut n = self.io.load(Ordering::Acquire);
        while n != u32::MAX {
            match self.io.compare_exchange(
                n,
                n.saturating_sub(1),
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return,
                Err(now) => n = now,
            }
        }
    }
}

/// Where the database takes its frames from and gives them back to (T271): the leaf allocator. Allocation-free, every call; the kernel's
/// takes the leaf lock (`PALLOC`) for each block above order 0 and, for order 0, once per batch of a hart's frame cache (MLK2, `order0_counted`).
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
    /// A frame operation begins: a frame is about to leave the allocator for its first holder, or its last holder is about to give it back
    /// (T311). The kernel's memory sections keep the hart's interrupts off from here to [`FrameSource::op_end`] (MLK1: no lock; the frame ledger's
    /// audit pauses the other harts, which stop only with interrupts on, so it never sees a frame between the allocator and its owner's count), unless
    /// the hart is inside such an operation or a whole-run hold already; whether this began one (passed to [`FrameSource::op_end`]). The default begins
    /// nothing.
    fn op_begin(&mut self) -> bool {
        false
    }
    /// The operation begun by [`FrameSource::op_begin`] ends, having moved `delta` frames out of the allocator (negative: back into it). With
    /// `took`, the kernel publishes `delta` as its section's family's frames and lets interrupts go back as they were: the frames and their owner
    /// change in one interrupts-off stretch, which the frame ledger's audit (J6) holds. The default does nothing.
    fn op_end(&mut self, took: bool, delta: i64) {
        let _ = (took, delta);
    }
    /// Do the order-0 frames of this source pass through a per-hart cache (MLK2, OD315 (2))? Then `alloc(0)` hands out a frame whose record **already has count 1**
    /// (the cache holds it so: `crate::palloc::CacheLeaf`), and `free(_, 0)` takes one whose count the database has put back to 1, which the cache keeps. The default
    /// is a source that lists a frame free with no count (the host's own allocator, `alloc_contiguous`'s blocks, and every order above 0).
    fn order0_counted(&self) -> bool {
        false
    }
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

/// Where the ranges live: the database's own (the host tests), or shared by every view of one database (the kernel's: `FrameDb::view`).
enum Spans {
    Own(Vec<(Pfn, usize, usize)>),
    Shared(&'static [(Pfn, usize, usize)]),
}

impl Spans {
    fn get(&self) -> &[(Pfn, usize, usize)] {
        match self {
            Spans::Own(v) => v,
            Spans::Shared(s) => s,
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
    spans: Spans,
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

/// The record of `pfn` in `records` over `spans` (borrowed apart from the source, which a frame operation holds at the same time).
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: off + i is below the records' length (i is inside the range, checked)
fn record_in<'r>(spans: &Spans, records: &'r Records, pfn: Pfn) -> Result<&'r Record, FrameError> {
    for &(base, count, off) in spans.get() {
        if let Some(i) = pfn.checked_sub(base).filter(|&i| i < count as u64) {
            return records
                .get()
                .get(off + i as usize)
                .ok_or(FrameError::NotManaged);
        }
    }
    Err(FrameError::NotManaged)
}

/// A lookup of a frame's record with no lock and no allocator (MLK4): the ranges and the records of one database, shared for the life of the machine, so
/// the heap's run caches can set and test a run's mark (`Record::cache_run`) where they are touched, with interrupts off, without the leaf's lock.
#[derive(Clone, Copy, Debug)]
pub struct RecordIndex {
    spans: &'static [(Pfn, usize, usize)],
    records: &'static [Record],
}

impl RecordIndex {
    /// The index of `records`, laid out over `ranges` as the database lays them out (the spans are made once and kept).
    pub fn new(ranges: &[(Pfn, usize)], records: &'static [Record]) -> RecordIndex {
        RecordIndex {
            spans: Box::leak(spans_of(ranges).into_boxed_slice()),
            records,
        }
    }

    /// The record of `pfn`, if it is a managed frame.
    pub fn get(&self, pfn: Pfn) -> Option<&'static Record> {
        let records: &'static [Record] = self.records;
        for &(base, count, off) in self.spans {
            if let Some(i) = pfn.checked_sub(base).filter(|&i| i < count as u64) {
                return records.get(off.checked_add(usize::try_from(i).ok()?)?);
            }
        }
        None
    }
}

impl FrameDb {
    /// STR16: every frame of `ranges` has a number below 2^44 (RVA23's physical addresses are 56 bits wide): a page map's slot keeps the pager's mark in the bits above (`pagemap::PAGER_HAS`), so a
    /// frame of a higher number would be read as marked. A machine that has one is refused at boot, as one below the profile is.
    pub fn pfns_fit(ranges: &[(Pfn, usize)]) -> bool {
        ranges.iter().all(|&(base, count)| {
            base.saturating_add(count as u64) <= crate::pagemap::PFN_MASK.saturating_add(1)
        })
    }

    /// A database over frames `base .. base + count`, all free, with its records and its own allocator on the heap (the host tests).
    pub fn new(base: Pfn, count: usize) -> FrameDb {
        FrameDb {
            spans: Spans::Own(alloc::vec![(base, count, 0)]),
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
        if !FrameDb::pfns_fit(ranges) {
            return None;
        }
        let palloc = Palloc::with_ranges(ranges, links)?;
        if records.len() < FrameDb::meta_len(ranges) {
            return None;
        }
        Some(FrameDb {
            spans: Spans::Own(spans_of(ranges)),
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
            || !FrameDb::pfns_fit(ranges)
            || !crate::palloc::valid_ranges(ranges)
            || source.total() != FrameDb::meta_len(ranges)
        {
            return None;
        }
        Some(FrameDb {
            // (kept for good, as the records are: every view of this database shares them)
            spans: Spans::Shared(spans_of(ranges).leak()),
            records: Records::Shared(records),
            source: Source::Outside(source),
        })
    }

    /// Another database over the same records and ranges with its own way to the allocator, `source` (T311: the kernel's memory sessions each
    /// have one, whose frame operations keep interrupts off and publish what they move; MLK1: every hart has its own views and none takes a lock for
    /// a record). Every view sees the same counts: the records are atomics changed by compare-and-swap, and the allocator is the same leaf behind its
    /// own lock. `None` for a database that owns its ranges or records (the host's own).
    pub fn view(&self, source: Box<dyn FrameSource>) -> Option<FrameDb> {
        match (&self.spans, &self.records) {
            (Spans::Shared(spans), Records::Shared(records)) => Some(FrameDb {
                spans: Spans::Shared(spans),
                records: Records::Shared(records),
                source: Source::Outside(source),
            }),
            _ => None,
        }
    }

    /// Entries of metadata (records, and the allocator's links) the ranges need: one a frame.
    pub fn meta_len(ranges: &[(Pfn, usize)]) -> usize {
        Palloc::links_len(ranges)
    }

    /// The record of `pfn`.
    fn record(&self, pfn: Pfn) -> Result<&Record, FrameError> {
        record_in(&self.spans, &self.records, pfn)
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
        let FrameDb {
            spans,
            records,
            source,
        } = self;
        let src = source.get_mut();
        // (one frame operation: the frames leave the allocator and get their counts with nothing in between, T311)
        let took = src.op_begin();
        let got = src.alloc_contiguous(n);
        if let Some(pfn) = got {
            for p in pfn..pfn + n as u64 {
                let held = record_in(spans, records, p).is_ok_and(Record::hold_sole);
                debug_assert!(held, "frame {p} came from the allocator with references");
            }
        }
        src.op_end(took, if got.is_some() { n as i64 } else { 0 });
        got
    }

    /// Hold the frame operation open across work of the caller's own (T311): the frames it takes and gives back meanwhile, and what it counts
    /// of them, change in one interrupts-off stretch (the kernel's, for a section's page tables, built or pruned and counted at once), and
    /// none of them is published as a family's. Whether this took it, for [`FrameDb::frames_release`].
    pub fn frames_hold(&mut self) -> bool {
        self.source.get_mut().op_begin()
    }

    /// End a [`FrameDb::frames_hold`].
    pub fn frames_release(&mut self, took: bool) {
        self.source.get_mut().op_end(took, 0);
    }

    /// Take a free frame (reference count 1).
    pub fn alloc(&mut self) -> Option<Pfn> {
        let FrameDb {
            spans,
            records,
            source,
        } = self;
        let src = source.get_mut();
        // (one frame operation, as `alloc_contiguous`)
        let took = src.op_begin();
        let counted = src.order0_counted();
        let got = src.alloc(0);
        if let Some(pfn) = got {
            // (a frame from a per-hart cache has its one reference already: the count is the cache's, handed on to the first holder)
            let held = record_in(spans, records, pfn).is_ok_and(|r| {
                if counted {
                    r.refs() == 1
                } else {
                    r.hold_sole()
                }
            });
            debug_assert!(held, "frame {pfn} came from the allocator with references");
        }
        src.op_end(took, i64::from(got.is_some()));
        got
    }

    /// Add a reference to an allocated frame.
    pub fn inc(&mut self, pfn: Pfn) -> Result<(), FrameError> {
        self.record(pfn)?.inc()
    }

    /// Drop a reference; `Ok(true)` if that freed the frame. The count is cleared before the frame goes back to the allocator, so the
    /// frame is never on the free lists with a reference.
    ///
    /// A count above 1 falls with no frame operation (`Record::dec_shared`); the last reference's fall and the frame's return to the allocator are
    /// one (`FrameSource::op_begin`, T311).
    pub fn dec(&mut self, pfn: Pfn) -> Result<bool, FrameError> {
        let FrameDb {
            spans,
            records,
            source,
        } = self;
        let r = record_in(spans, records, pfn)?;
        if r.dec_shared()? {
            return Ok(false);
        }
        let src = source.get_mut();
        let took = src.op_begin();
        // (the count may have risen since `dec_shared` saw 1: `dec` takes it down by one whatever it is now)
        let freed = r.dec();
        if freed == Ok(true) {
            // (a source that keeps its frames in a per-hart cache keeps them at count 1: nobody can name this frame, its last holder just let it go)
            let kept = !src.order0_counted() || r.hold_sole();
            debug_assert!(kept, "frame {pfn} was named while it was given back");
            src.free(pfn, 0);
        }
        src.op_end(took, if freed == Ok(true) { -1 } else { 0 });
        freed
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

    /// Pin an allocated frame (T323): it takes a reference and a pin, and the frame stays where it is, allocated, until the matching [`FrameDb::unpin`],
    /// whatever its other holders do. Under the frame operation (interrupts off in the kernel; no lock). `NotAllocated` for a free frame, `NotManaged` outside the ranges,
    /// `Overflow` at 2^32 - 1 references.
    pub fn pin(&mut self, pfn: Pfn) -> Result<(), FrameError> {
        let FrameDb {
            spans,
            records,
            source,
        } = self;
        let r = record_in(spans, records, pfn)?;
        let src = source.get_mut();
        let took = src.op_begin();
        let result = r.pin();
        src.op_end(took, 0);
        result
    }

    /// Drop a pin and its reference (T323); `Ok(true)` if that freed the frame (it was the last reference: the pin was all that kept it). `NotPinned` when
    /// the frame has no pin (the pins must balance), `NotManaged` outside the ranges.
    pub fn unpin(&mut self, pfn: Pfn) -> Result<bool, FrameError> {
        {
            // (the pin count goes down under the frame operation like every change of a count (a compare-and-swap); the reference it held goes by `dec`, which takes it itself)
            let FrameDb {
                spans,
                records,
                source,
            } = self;
            let r = record_in(spans, records, pfn)?;
            let src = source.get_mut();
            let took = src.op_begin();
            let result = r.unpin_count();
            src.op_end(took, 0);
            result?;
        }
        self.dec(pfn)
    }

    /// The pin count of an allocated frame (`None` if free or unmanaged); each pin is one of the references `refs` counts.
    pub fn pins(&self, pfn: Pfn) -> Option<u32> {
        let r = self.record(pfn).ok()?;
        (r.refs() != 0).then(|| r.pins())
    }

    /// Is the frame pinned (T323)? False for a free or unmanaged frame. What reclaim asks before it takes a page.
    pub fn is_pinned(&self, pfn: Pfn) -> bool {
        self.record(pfn).is_ok_and(|r| r.pins() != 0)
    }

    /// The frame ledger's walk of the mappings (J6 L1), first pass: a mapping names `pfn` (nothing for a frame not managed here: device memory). The
    /// caller is the audit, with every other hart stopped, and takes what it noted with [`FrameDb::take_held`] before it lets them go.
    pub fn note_mapping(&self, pfn: Pfn) {
        if let Ok(r) = self.record(pfn) {
            r.note_mapping();
        }
    }

    /// The second pass, over the same mappings: true the first time `pfn` is asked about if the mappings noted and its pins are **all** its
    /// references. No owner (no VMO's index, no table, nothing else that counts it) holds such a frame: its mappings do, until they go. A VMO that
    /// let go of a frame a dying process still maps leaves exactly such a frame. A frame with a reference that nothing shows (a leak) has more
    /// references than mappings and pins, and is not one.
    pub fn take_held(&self, pfn: Pfn) -> bool {
        self.record(pfn).is_ok_and(Record::take_mappings)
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
            .map_err(|e| alloc::format!("{e}"))?;
        // (T323) every pin holds a reference, so a frame with more pins than references was freed, or had a reference dropped, under a pin
        for (i, r) in self.records.get().iter().enumerate() {
            if r.pins() > r.refs() {
                return Err(alloc::format!(
                    "record {i}: {} pins on a frame with {} references",
                    r.pins(),
                    r.refs()
                ));
            }
        }
        Ok(())
    }
}
