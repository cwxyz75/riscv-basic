//! The no-lost-wake pair of a starved swap read (AVR6, OD417, invariant PG4): a read that found **no frame** is left with its event, which is the answer to a write
//! (it frees a frame), and the two sides meet in two atomics: the area's **starved mark** and the **count of writes in flight** (all areas).
//!
//! * **Entry** (a flush under the area's pager's `OBJ` found the oldest waiter's read cannot begin for want of a frame): [`starve`] sets the area's mark, **then** loads
//!   the count. Nonzero: a write is in flight, and its answer (below) sees the mark. Zero: no write will come of what is in flight; the entry's finder
//!   looks once more for a frame (a write answered before its load freed one: [`write_ended`] lowers the count only **after** the frame is freed) and else
//!   writes pages out itself or, for a page that nothing can write out, ends the page's waiters NO_MEMORY.
//! * **An answer to a write** ([`write_ended`], then [`marked`]): the count goes down **then** the marks are loaded; every marked area is flushed (a flush that begins the
//!   last starved read of its area clears the mark).
//!
//! Store then load on one side, change then load on the other, all `SeqCst`: one of the two sees the other, so a starved read is never left with its event
//! past. The functions are generic over the two cells so that the host's loom and shuttle models run **these** functions over the checker's atomics
//! (`tests/swap_starved_loom.rs`, `ksys/tests/swap_events.rs`) and the kernel runs them over `core`'s (`crate::swap`'s statics).
//!
//! Negative control `fault-starved-count-first`: [`starve`] loads the count before it sets the mark (a write answered between the two sees no mark, and the entry
//! saw the count before the answer lowered it: the read is left with no event).

use core::sync::atomic::Ordering;

/// The pages' waiters ended NO_MEMORY by the starved entry's S5 branch (no frame, no write in flight, nothing the pass queued), since boot: the suite's oracle that a
/// NO_MEMORY it sees came by this path and not another (`debug_stat` 401). Statistics only: `Relaxed`, no ordering is built on it.
pub static S5_ENDS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
/// The areas flushed by an answer to a write on **another** area, since boot (`debug_stat` 402): the suite's oracle that the cross-area flush ran. Statistics only.
pub static OTHER_FLUSHES: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// A starved mark: 0 not starved, else the highest effective priority of the starved waiters plus one (the lift of the memory worker's unit).
pub trait Cell32 {
    fn load_sc(&self) -> u32;
    /// Raise the cell to at least `v` (one read-modify-write).
    fn raise_sc(&self, v: u32);
    fn zero_sc(&self);
}

/// A count of writes in flight.
pub trait Cell64 {
    fn load_sc(&self) -> u64;
    fn up_sc(&self);
    fn down_sc(&self);
}

/// One off the count, never below zero (a write that ends was counted when it began).
fn sub_floor(c: &core::sync::atomic::AtomicU64) {
    let mut n = c.load(Ordering::SeqCst);
    while n > 0 {
        match c.compare_exchange(n, n.saturating_sub(1), Ordering::SeqCst, Ordering::SeqCst) {
            Ok(_) => return,
            Err(now) => n = now,
        }
    }
}

impl Cell32 for core::sync::atomic::AtomicU32 {
    fn load_sc(&self) -> u32 {
        self.load(Ordering::SeqCst)
    }
    fn raise_sc(&self, v: u32) {
        self.fetch_max(v, Ordering::SeqCst);
    }
    fn zero_sc(&self) {
        self.store(0, Ordering::SeqCst);
    }
}

impl Cell64 for core::sync::atomic::AtomicU64 {
    fn load_sc(&self) -> u64 {
        self.load(Ordering::SeqCst)
    }
    fn up_sc(&self) {
        self.fetch_add(1, Ordering::SeqCst);
    }
    fn down_sc(&self) {
        sub_floor(self);
    }
}

#[cfg(any(loom, shuttle))]
impl Cell32 for crate::sync::AtomicU32 {
    fn load_sc(&self) -> u32 {
        self.load(crate::sync::Ordering::SeqCst)
    }
    fn raise_sc(&self, v: u32) {
        self.fetch_max(v, crate::sync::Ordering::SeqCst);
    }
    fn zero_sc(&self) {
        self.store(0, crate::sync::Ordering::SeqCst);
    }
}

#[cfg(any(loom, shuttle))]
impl Cell64 for crate::sync::AtomicU64 {
    fn load_sc(&self) -> u64 {
        self.load(crate::sync::Ordering::SeqCst)
    }
    fn up_sc(&self) {
        self.fetch_add(1, crate::sync::Ordering::SeqCst);
    }
    fn down_sc(&self) {
        let mut n = self.load(crate::sync::Ordering::SeqCst);
        while n > 0 {
            match self.compare_exchange(
                n,
                n.saturating_sub(1),
                crate::sync::Ordering::SeqCst,
                crate::sync::Ordering::SeqCst,
            ) {
                Ok(_) => return,
                Err(now) => n = now,
            }
        }
    }
}

/// The entry to the starved state: the area's `mark` is raised to `prio` (an effective priority, stored plus one), **then** the writes in flight are counted. The
/// count seen: nonzero is state S4 (an answer will flush the area), zero is S5's candidate.
pub fn starve<M: Cell32, W: Cell64>(mark: &M, writes: &W, prio: u8) -> u64 {
    starve_hooked(mark, writes, prio, &mut || {})
}

/// [`starve`] with `mid` run **between** its two accesses (after the mark is set, or, under `fault-starved-count-first`, after the count was loaded): the boot's
/// handshake (`kcore::swap::knobs`, the feature `test-knobs`) holds the entry there until a write's answer has been taken, so that the interleaving the pair is for is made on purpose.
pub fn starve_hooked<M: Cell32, W: Cell64>(
    mark: &M,
    writes: &W,
    prio: u8,
    mid: &mut impl FnMut(),
) -> u64 {
    let v = u32::from(prio).saturating_add(1);
    if cfg!(feature = "fault-starved-count-first") {
        let n = writes.load_sc();
        crate::sync::fence(crate::sync::Ordering::SeqCst);
        mid();
        mark.raise_sc(v);
        return n;
    }
    mark.raise_sc(v);
    // (a store then a load of another word: the fence is the store-load order, which loom's `SeqCst` accesses alone do not give; the kernel's accesses are `SeqCst`)
    crate::sync::fence(crate::sync::Ordering::SeqCst);
    mid();
    writes.load_sc()
}

/// A write began (its request is on an area's window).
pub fn write_began<W: Cell64>(writes: &W) {
    writes.up_sc();
}

/// A write ended (its answer was taken, its frame freed if it was to be, or it was undone): the count goes down. **After** the frame is freed: an entry that
/// sees the count without this write sees the frame.
pub fn write_ended<W: Cell64>(writes: &W) {
    writes.down_sc();
    // (the change, then the loads of `marked`: the same store-load order, from the other side)
    crate::sync::fence(crate::sync::Ordering::SeqCst);
}

/// The writes in flight now.
pub fn in_flight<W: Cell64>(writes: &W) -> u64 {
    writes.load_sc()
}

/// After a write ended (and its count went down): call `f(i)` for each area whose mark is set (`SeqCst` loads), at most `marks.len()` calls.
pub fn marked<M: Cell32>(marks: &[M], f: &mut dyn FnMut(usize)) {
    for (i, m) in marks.iter().enumerate() {
        if m.load_sc() != 0 {
            f(i);
        }
    }
}

/// The areas an answer flushes, as a set of bits (`marked`, after the count went down): every marked area. Negative control `fault-swap-flush-own-only`: none (only
/// the answering area, which the caller flushes itself, is flushed: a read starved on another area is never begun by a write answered here).
pub fn answer_set<M: Cell32>(marks: &[M]) -> u32 {
    if cfg!(feature = "fault-swap-flush-own-only") {
        return 0;
    }
    let mut set = 0u32;
    marked(marks, &mut |i| {
        set |= u32::try_from(i)
            .ok()
            .and_then(|i| 1u32.checked_shl(i))
            .unwrap_or(0)
    });
    set
}

/// The best (highest) effective priority among the marks set, if one is.
pub fn best<M: Cell32>(marks: &[M]) -> Option<u8> {
    marks
        .iter()
        .map(Cell32::load_sc)
        .filter(|&v| v != 0)
        .max()
        .map(|v| u8::try_from(v.saturating_sub(1)).unwrap_or(u8::MAX))
}

/// Clear a mark (the flush that began the last starved read of the area, or the area's death).
pub fn clear<M: Cell32>(mark: &M) {
    mark.zero_sc();
}

/// Who found a swap read with no frame (`ksys::pager::Finder`, without the priority).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Who {
    /// A thread beginning its own wait: it writes pages out itself.
    Waiter,
    /// Any other flush (a swap pager's answer, its read of its channel, a pass's flush): with nothing in flight it queues the memory worker's unit.
    Flush,
    /// The memory worker's unit, whose pass has run.
    Worker,
}

/// What the finder does next (`Entry::decide`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Next {
    /// Nothing more: a write is in flight and its answer flushes the area (S4), or the unit was queued and decides.
    Stop,
    /// Run one swap-out pass here (the waiter's own), then ask [`Entry::after_pass`].
    Pass,
    /// Queue the memory worker's unit, then stop.
    QueueUnit,
    /// Try for a frame once more (after a look that found nothing in flight): the read begins, or comes here again.
    Retry,
    /// S5: no frame, nothing in flight, nothing to write out: end the page's waiters NO_MEMORY at once.
    NoMemory,
}

/// A finder's state across the steps of one flush: whether its own pass ran, and whether a look at no write in flight has been followed by one more try for a
/// frame. The rule of the starved state, one function, run by the kernel (`ksys::pager::starved_entry`) and by the models.
///
/// Negative control `fault-swap-keep-s5`: S5 keeps its waiters (`Stop` for `NoMemory`): a page nothing can free a frame for is left with no event.
#[derive(Debug, Default, Clone, Copy)]
pub struct Entry {
    passed: bool,
    fresh: bool,
    /// The page (VMO uid, page) the retry belongs to: the one more try is made **per page** (F5), so a flush that ended one page and goes on to the next does not
    /// carry the first's spent try.
    key: Option<(u64, u64)>,
}

impl Entry {
    /// The decision after the entry's mark and count (`writes`, the count seen by [`starve`]).
    pub fn decide(&mut self, who: Who, writes: u64, key: (u64, u64)) -> Next {
        // (negative control `fault-starved-entry-global`: the one more try is the flush's, not the page's)
        if self.key != Some(key) && !cfg!(feature = "fault-starved-entry-global") {
            self.key = Some(key);
            self.fresh = false;
        }
        if writes > 0 {
            self.fresh = false;
            return Next::Stop;
        }
        match who {
            Who::Flush => return Next::QueueUnit,
            Who::Waiter if !self.passed => {
                self.passed = true;
                return Next::Pass;
            }
            _ => {}
        }
        self.nothing_in_flight()
    }

    /// The decision after the finder's own pass, with the count read again (`writes`).
    pub fn after_pass(&mut self, writes: u64) -> Next {
        if writes > 0 {
            self.fresh = false;
            return Next::Stop;
        }
        self.nothing_in_flight()
    }

    /// Nothing is in flight: a write answered before the count was read freed its frame before it lowered the count (`write_ended` is after the free), so one
    /// more try is made; a read that finds no frame again with the count still zero is S5.
    fn nothing_in_flight(&mut self) -> Next {
        if !self.fresh {
            self.fresh = true;
            return Next::Retry;
        }
        if cfg!(feature = "fault-swap-keep-s5") {
            return Next::Stop;
        }
        Next::NoMemory
    }

    /// The read got its frame: the next one starts afresh.
    pub fn began(&mut self) {
        self.fresh = false;
    }
}
