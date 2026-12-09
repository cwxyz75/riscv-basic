//! The per-hart cache of the kernel heap's runs (MLK4, OD315 (5), OD349): the runs of 1 to 16 frames (orders 0 to 4: a request over the slabs' largest
//! class, 2 KiB, and up to 64 KiB, `MAX_MSG_BYTES`) that one hart takes and gives back with no lock, as [`crate::fcache`] does for single frames. An
//! empty list refills a batch from the shared side in one take of its locks (`HEAP`, then `PALLOC`, in the kernel); a full one drains a batch back in
//! one take. The shared side is the [`RunShared`] trait: the kernel implements it with the heap's lock and the leaf allocator, the tests with a model.
//!
//! **A cached run stays the heap's.** It is paid for (its frames are counted in the heap's charge and in `run_frames`, as a slab frame in a magazine
//! is) and its frames keep the count 1 of the heap: only the run's record changes, from "a run of order k" to "a run of order k that is cached"
//! ([`crate::frame::Record::cache_run`]), so a second free of a run that is cached is refused where it is made, and a run handed out twice is
//! impossible by construction. The cache is plain data: the kernel keeps one per hart and touches it with interrupts off.
//!
//! **Tight frames (T255, FC1).** While the leaf is tight a run goes straight to or from the shared side, the cache emptied first
//! ([`RunCache::alloc_direct`], [`RunCache::free_direct`], [`RunCache::flush`]): the heap gives its cached runs back to the leaf as the frame caches do.

use crate::frame::Pfn;

/// The orders the cache serves: 0 (a request of 2049 to 4096 bytes) to 4 (32 KiB + 1 to 64 KiB, `MAX_MSG_BYTES`).
pub const ORDERS: usize = 5;

/// The most runs one order holds, at most [`SLOTS`].
pub const SLOTS: usize = 8;

/// Runs a cache of `order` holds at most: more of the small ones, so a hart pins at most [`MAX_FRAMES`] frames.
pub const fn cap(order: usize) -> usize {
    match order {
        0 => 8,
        1..=4 => 4,
        _ => 0,
    }
}

/// Runs moved between a cache of `order` and the shared side in one take of its locks: half the cap.
pub const fn batch(order: usize) -> usize {
    cap(order) / 2
}

/// The frames a hart's cache holds at most, every order full: 8 + 4 * (2 + 4 + 8 + 16).
pub const MAX_FRAMES: usize = 8 + 4 * (2 + 4 + 8 + 16);

/// The shared side as a cache sees it: each call is one take of its locks (in the kernel `HEAP` and `PALLOC`).
pub trait RunShared {
    /// Take up to `out.len()` runs of `order` (paid for, marked as the heap's, not yet cached) into `out`; returns how many. A refusal (nothing to pay with, no
    /// block free) ends the batch early.
    fn refill(&mut self, order: usize, out: &mut [Pfn]) -> usize;
    /// Give back runs of `order` that the cache held (each was the heap's, marked cached, and in no list).
    fn drain(&mut self, order: usize, runs: &[Pfn]);
    /// Give back a run of `order` that was never cached (a run freed straight through while frames are tight): the caller held it alone, and its record must say
    /// it is a live run, not a cached one (a free of a cached run is a double free, and is refused).
    fn release(&mut self, order: usize, run: Pfn);
}

/// One hart's cache.
#[derive(Debug)]
pub struct RunCache {
    runs: [[Pfn; SLOTS]; ORDERS],
    len: [u8; ORDERS],
}

impl Default for RunCache {
    fn default() -> Self {
        Self::new()
    }
}

impl RunCache {
    pub const fn new() -> RunCache {
        RunCache {
            runs: [[0; SLOTS]; ORDERS],
            len: [0; ORDERS],
        }
    }

    /// Runs of `order` held now.
    pub fn len_of(&self, order: usize) -> usize {
        self.len.get(order).map_or(0, |&l| usize::from(l))
    }

    /// The frames held now, over every order.
    pub fn frames(&self) -> usize {
        (0..ORDERS)
            .map(|o| self.len_of(o).saturating_mul(1usize << o))
            .sum()
    }

    pub fn is_empty(&self) -> bool {
        self.frames() == 0
    }

    /// A run of `order` for the caller: the most recently given back, or (when none) the first of a batch taken from `shared`, the rest of it cached. `None`
    /// when `order` is not cached or the shared side has none.
    pub fn alloc(&mut self, order: usize, shared: &mut impl RunShared) -> Option<Pfn> {
        let limit = cap(order);
        if limit == 0 {
            return None;
        }
        if self.len_of(order) == 0 {
            let want = batch(order).max(1);
            // (refilled into the order's own row: the first goes to the caller, the rest stay as the cache's)
            let row = self.runs.get_mut(order)?;
            let n = shared.refill(order, row.get_mut(..want)?).min(want);
            if n == 0 {
                return None;
            }
            let first = *row.first()?;
            row.copy_within(1..n, 0);
            *self.len.get_mut(order)? = u8::try_from(n.saturating_sub(1)).ok()?;
            return Some(first);
        }
        let n = self.len_of(order).checked_sub(1)?;
        *self.len.get_mut(order)? = u8::try_from(n).ok()?;
        self.runs.get(order)?.get(n).copied()
    }

    /// Give back a run of `order`, which the caller held alone. A full cache drains a batch first. `false` (nothing changed) if `order` is not cached: the
    /// caller gives it to the shared side itself.
    pub fn free(&mut self, order: usize, pfn: Pfn, shared: &mut impl RunShared) -> bool {
        let limit = cap(order);
        if limit == 0 {
            return false;
        }
        let n = self.len_of(order);
        if n >= limit {
            let keep = limit.saturating_sub(batch(order).max(1));
            if let Some(out) = self.runs.get(order).and_then(|r| r.get(keep..n)) {
                shared.drain(order, out);
            }
            self.set_len(order, keep);
        }
        let n = self.len_of(order);
        if let Some(slot) = self.runs.get_mut(order).and_then(|r| r.get_mut(n)) {
            *slot = pfn;
            self.set_len(order, n.saturating_add(1)); // (below the cap: room was just made)
        }
        true
    }

    /// A run straight from the shared side (frames are tight): the cache is emptied first, so it holds nothing the leaf could need.
    pub fn alloc_direct(&mut self, order: usize, shared: &mut impl RunShared) -> Option<Pfn> {
        self.flush(shared);
        let mut one = [0 as Pfn; 1];
        (shared.refill(order, &mut one) == 1).then_some(one[0])
    }

    /// Give a run straight back to the shared side (frames are tight), the cache emptied with it.
    pub fn free_direct(&mut self, order: usize, pfn: Pfn, shared: &mut impl RunShared) {
        self.flush(shared);
        shared.release(order, pfn);
    }

    /// Return every cached run to the shared side (frames are tight, a hart going idle or offline, a test's end).
    pub fn flush(&mut self, shared: &mut impl RunShared) {
        for order in 0..ORDERS {
            let n = self.len_of(order);
            if n > 0 {
                if let Some(out) = self.runs.get(order).and_then(|r| r.get(..n)) {
                    shared.drain(order, out);
                }
                self.set_len(order, 0);
            }
        }
    }

    fn set_len(&mut self, order: usize, n: usize) {
        if let Some(l) = self.len.get_mut(order) {
            *l = u8::try_from(n).unwrap_or(u8::MAX);
        }
    }

    /// The runs held of `order`, in no order (for the kernel's checks and the models).
    pub fn held(&self, order: usize) -> &[Pfn] {
        self.runs
            .get(order)
            .and_then(|r| r.get(..self.len_of(order)))
            .unwrap_or(&[])
    }
}

/// The payment side of a refill of `want` runs of `n` frames each (MLK4; the kernel's `heap::refill_runs`, under `HEAP`): the first run is paid as a request
/// is (headroom, or the class-N reserve for class N), each further one only from ordinary headroom that stays at `low` or more after it. Returns how many runs
/// were paid for and how the first was paid.
pub fn pay_batch(
    acct: &crate::heapacct::AtomicHeapAccount,
    n: u64,
    class: crate::palloc::Class,
    want: usize,
    low: u64,
) -> (usize, Option<crate::heapacct::Paid>) {
    let mut first = None;
    let mut k = 0usize;
    while k < want {
        if k > 0 && acct.ordinary() < n.saturating_add(low) {
            break; // (a run beyond the first is not worth the headroom's low mark)
        }
        let Some(p) = acct.pay(n, class) else {
            break;
        };
        if k == 0 {
            first = Some(p);
        }
        k = k.saturating_add(1);
    }
    (k, first)
}

/// What `pay_batch` paid for the runs the leaf did not give (`paid` runs paid, `got` taken): the first payment as it was made, the rest were headroom.
pub fn unpay_untaken(
    acct: &crate::heapacct::AtomicHeapAccount,
    n: u64,
    first: Option<crate::heapacct::Paid>,
    paid: usize,
    got: usize,
) {
    for i in got..paid {
        match (i, first) {
            (0, Some(p)) => acct.unpay(n, p),
            _ => acct.unpay(n, crate::heapacct::Paid::Headroom),
        }
    }
}
