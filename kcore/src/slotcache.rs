//! The per-hart cache of free kernel-stack slots (MLK4, OD315 (6), OD349): a small stack of slots (each with the count of words its free poisoned, T164)
//! that one hart takes from and gives back to with no lock, as [`crate::fcache`] does for frames. An empty cache refills [`BATCH`] slots from the shared side in
//! one take of its lock; a full one drains [`BATCH`] back in one take. The shared side is [`SlotShared`]: the kernel implements it with the slot lock over
//! `kcore::kslots::SlotSet`, the tests with a model.
//!
//! A cached slot is **free and mapped** like one on the set's free list (its frames stay mapped, so a thread made from it costs no frame traffic and no
//! shootdown), but the set counts it as in use: it is on no list, so no trim takes it and no other hart is handed it. The kernel counts the slots the caches
//! hold with the free ones (`debug_stat` 220) and gives them back to the set when frames are tight and when a hart goes offline or idles for long while frames are tight
//! ([`SlotCache::flush`]), so the slots free longest are trimmed from the set as before.
//!
//! The cache is plain data: the kernel keeps one per hart and touches it with interrupts off (`klock::OwnerCell`).

/// Slots a cache holds at most (a thread's stack is four frames, so a hart pins at most 32 frames beside its frame cache).
pub const CACHE_MAX: usize = 8;
/// Slots moved between a cache and the shared side in one take of its lock.
pub const BATCH: usize = 4;

/// A free slot with the count of words its free poisoned.
pub type Slot = (u32, u32);

/// The shared side as a cache sees it: each call is one take of its lock.
pub trait SlotShared {
    /// Take up to `out.len()` free slots into `out` (mapping a new one, one, when none is free and a stack is wanted: the kernel decides); returns how many.
    /// A slot taken is the caller's alone.
    fn refill(&mut self, out: &mut [Slot]) -> usize;
    /// Give free slots back (each was handed out by `refill` or freed by a thread).
    fn drain(&mut self, slots: &[Slot]);
}

/// One hart's cache.
#[derive(Debug)]
pub struct SlotCache {
    slots: [Slot; CACHE_MAX],
    len: usize,
}

impl Default for SlotCache {
    fn default() -> Self {
        Self::new()
    }
}

impl SlotCache {
    pub const fn new() -> SlotCache {
        SlotCache {
            slots: [(0, 0); CACHE_MAX],
            len: 0,
        }
    }

    /// Slots held now.
    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The slots held (for the models and the kernel's checks).
    pub fn held(&self) -> &[Slot] {
        self.slots.get(..self.len).unwrap_or(&[])
    }

    /// A free slot: the most recently freed, or (when none) the first of a batch taken from `shared`, the rest of it cached. `None` when the shared side has
    /// none to give.
    pub fn alloc(&mut self, shared: &mut impl SlotShared) -> Option<Slot> {
        if self.len == 0 {
            // (refilled into the cache's own array: the first goes to the caller, the rest stay as the cache's)
            let n = shared.refill(self.slots.get_mut(..BATCH)?).min(BATCH);
            if n == 0 {
                return None;
            }
            let first = *self.slots.first()?;
            self.slots.copy_within(1..n, 0);
            self.len = n.saturating_sub(1);
            return Some(first);
        }
        self.len = self.len.checked_sub(1)?;
        self.slots.get(self.len).copied()
    }

    /// Give a slot back (the caller's stack was freed). A full cache drains a batch first.
    pub fn free(&mut self, slot: Slot, shared: &mut impl SlotShared) {
        if self.len >= CACHE_MAX {
            let keep = CACHE_MAX.saturating_sub(BATCH);
            if let Some(out) = self.slots.get(keep..CACHE_MAX) {
                shared.drain(out);
            }
            self.len = keep;
        }
        if let Some(s) = self.slots.get_mut(self.len) {
            *s = slot;
            self.len = self.len.saturating_add(1); // (below the maximum: room was just made)
        }
    }

    /// A slot straight from the shared side (frames are tight): the cache is emptied first.
    pub fn alloc_direct(&mut self, shared: &mut impl SlotShared) -> Option<Slot> {
        self.flush(shared);
        let mut one = [(0u32, 0u32); 1];
        (shared.refill(&mut one) == 1).then_some(one[0])
    }

    /// Give a slot straight back to the shared side (frames are tight), the cache emptied with it.
    pub fn free_direct(&mut self, slot: Slot, shared: &mut impl SlotShared) {
        self.flush(shared);
        shared.drain(&[slot]);
    }

    /// Return every cached slot to the shared side (frames are tight, a hart going idle for long while tight, or offline, a test's end).
    pub fn flush(&mut self, shared: &mut impl SlotShared) {
        if let Some(out) = self.slots.get(..self.len) {
            if !out.is_empty() {
                shared.drain(out);
            }
        }
        self.len = 0;
    }
}
