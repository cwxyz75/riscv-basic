//! The swap areas' slot maps with no lock (LGS2, OD313; T324, OD254): one bitmap per area, a slot claimed and freed by a compare-and-swap on
//! its word. `swap_done` answers every page written or read, so a lock here, even one per area, would be one instance on a steady-state path.
//!
//! **An area** is one of [`SWAP_AREAS_MAX`] places, each a **state word** (`gen << 45 | id << 25 | present << 24 | alive << 23 | uses`), its
//! slot count, scope and search hint, and its bitmap, which lives in a [`SwapStore`] (the kernel's holds raw blocks; the host's leaks them).
//! `uses` counts the slots in use **and** the operations reading or writing the bitmap at this moment: every access to the bitmap is made with
//! a use held, taken by a compare-and-swap on the state word that names the area's id and generation (so it never lands on an area attached
//! later in the same place), and the bitmap is freed only by the one whose compare-and-swap takes `uses` to 0 on an area that is no longer
//! alive (or by the death's own compare-and-swap when no use is held): that same compare-and-swap clears `present`, so no use can be taken
//! after it, and the place stays out of an attach's reach (its id still set) until the bitmap is freed and the next generation stored. So no
//! bitmap is freed while anyone can touch it, whatever a caller does wrong (a slot freed twice holds a use of its own while it looks, finds
//! the bit clear and answers `false`).
//!
//! * **claim** (`alloc`): a use is taken if the area is alive, then a free bit below the slot count is set by a compare-and-swap on its word,
//!   the search starting at the hint; the use stays with the slot. No free bit: the use goes back and the answer is `None`.
//! * **free**: a use is taken, the bit cleared (`fetch_and`); if it was set, the slot's use goes with this one's; if not, only this one's.
//! * **death** (`kill`): `alive` is cleared; with no use held, `present` too in the same compare-and-swap, and the bitmap is freed and the
//!   place emptied at once.
//! * **attach** (OMM1: no caller serialises attaches and deaths any more): a place that is empty is **reserved** by a compare-and-swap of its
//!   word to the area's id with neither `present` nor `alive` (no claim reaches it, no other attach takes it), then a second area of the same
//!   number reserved or present elsewhere makes the attach give the place back (`Exists`: two attaches of one number that meet may both give up;
//!   the reservation and the look are `SeqCst`, so of two that race at least one sees the other), then the bitmap is made and the word published
//!   `present | alive`.
//!
//! Counts read with no lock (`used`, `free_slots`, ...) are each exact for one area at one instant and summed over the areas without a common
//! instant: exact at rest, which is when the audit reads them (it waits out the swap's staging and holds the memory locks).

use crate::job::{JobId, SWAP_AREA_SHIFT, SWAP_SLOTS_MAX};
use crate::sync::{AtomicU64, Ordering};

/// The most swap areas attached at once.
pub const SWAP_AREAS_MAX: usize = 8;

/// Where an area's bitmap lives: blocks of words made at an attach, read under a use, freed by the last use's holder.
pub trait SwapStore: Send + Sync {
    /// Make place `i`'s bitmap, `words` words, all zero; `false` when there is no memory. Only for a place with none (an attach, which holds the
    /// place's reservation).
    fn make(&self, i: usize, words: usize) -> bool;
    /// Place `i`'s bitmap. Only while the caller holds a use of the area there (see the module comment), so it is not freed meanwhile; empty
    /// if there is none.
    fn words(&self, i: usize) -> &[AtomicU64];
    /// Free place `i`'s bitmap: the caller took the area's last use (or found none at its death), so no one else can reach it.
    fn free(&self, i: usize);
}

/// A store that has no memory (a ledger with no swap: the kernel's own store is installed with its ledger, the host tests' with `std-cells`).
pub struct NoStore;

impl SwapStore for NoStore {
    fn make(&self, _: usize, _: usize) -> bool {
        false
    }
    fn words(&self, _: usize) -> &[AtomicU64] {
        &[]
    }
    fn free(&self, _: usize) {}
}

/// The host tests' store: each bitmap a leaked block, its reference kept behind the standard library's mutex (the tests attach a handful of
/// small areas; nothing here is the kernel's).
#[cfg(feature = "std-cells")]
pub struct HostStore {
    blocks: std::sync::Mutex<[Option<&'static [AtomicU64]>; SWAP_AREAS_MAX]>,
}

#[cfg(feature = "std-cells")]
extern crate std;

#[cfg(feature = "std-cells")]
impl Default for HostStore {
    fn default() -> Self {
        HostStore {
            blocks: std::sync::Mutex::new([None; SWAP_AREAS_MAX]),
        }
    }
}

#[cfg(feature = "std-cells")]
impl SwapStore for HostStore {
    fn make(&self, i: usize, words: usize) -> bool {
        let block: alloc::vec::Vec<AtomicU64> = (0..words).map(|_| AtomicU64::new(0)).collect();
        let block: &'static [AtomicU64] = alloc::boxed::Box::leak(block.into_boxed_slice());
        let mut b = self.blocks.lock().unwrap_or_else(|e| e.into_inner());
        match b.get_mut(i) {
            Some(slot) => {
                *slot = Some(block);
                true
            }
            None => false,
        }
    }
    fn words(&self, i: usize) -> &[AtomicU64] {
        let b = self.blocks.lock().unwrap_or_else(|e| e.into_inner());
        b.get(i).copied().flatten().unwrap_or(&[])
    }
    fn free(&self, i: usize) {
        let mut b = self.blocks.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = b.get_mut(i) {
            *slot = None;
        }
    }
}

const USES_BITS: u32 = 23;
const USES: u64 = (1 << USES_BITS) - 1;
const ALIVE: u64 = 1 << 23;
const PRESENT: u64 = 1 << 24;
const ID_SHIFT: u32 = 25;
const ID_MASK: u64 = (1 << 20) - 1;
const GEN_SHIFT: u32 = 45;

const fn uses(w: u64) -> u64 {
    w & USES
}
const fn id_of(w: u64) -> u64 {
    (w >> ID_SHIFT) & ID_MASK
}
const fn gen_of(w: u64) -> u64 {
    w >> GEN_SHIFT
}
const fn present(w: u64) -> bool {
    w & PRESENT != 0
}
const fn alive(w: u64) -> bool {
    w & ALIVE != 0
}

/// One place of the table.
struct Place {
    state: AtomicU64,
    /// The area's slot count (written before the state names the area).
    total: AtomicU64,
    /// Slots in use (bits set).
    used: AtomicU64,
    /// The scope's job index plus one, 0 for every job's.
    scope: AtomicU64,
    /// Where the next search starts (a word index).
    hint: AtomicU64,
}

impl Place {
    fn new() -> Place {
        Place {
            state: AtomicU64::new(0),
            total: AtomicU64::new(0),
            used: AtomicU64::new(0),
            scope: AtomicU64::new(0),
            hint: AtomicU64::new(0),
        }
    }
}

/// What an attach answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Attached {
    Ok,
    /// An area of that number is attached (alive, or dead with pages), or every place is taken.
    Exists,
    NoMemory,
}

/// The table (see the module comment).
pub struct SwapMap {
    places: [Place; SWAP_AREAS_MAX],
    store: alloc::boxed::Box<dyn SwapStore>,
    /// The slots of the areas that died, in all (their commit may stand above the limit for ever).
    lost: AtomicU64,
}

impl SwapMap {
    pub fn new(store: alloc::boxed::Box<dyn SwapStore>) -> SwapMap {
        SwapMap {
            places: core::array::from_fn(|_| Place::new()),
            store,
            lost: AtomicU64::new(0),
        }
    }

    /// The place whose state names area `area` and is present, with its state word now.
    fn find(&self, area: u64) -> Option<(usize, &Place, u64)> {
        self.places.iter().enumerate().find_map(|(i, p)| {
            let w = p.state.load(Ordering::Acquire);
            (present(w) && id_of(w) == area).then_some((i, p, w))
        })
    }

    /// Take a use of the area at `p` whose state was `w` (the same area: id and generation), if it is still there (and alive, if `live`).
    fn take_use(p: &Place, mut w: u64, live: bool) -> Option<u64> {
        let (id, gen) = (id_of(w), gen_of(w));
        loop {
            if !present(w)
                || id_of(w) != id
                || gen_of(w) != gen
                || live && !alive(w)
                || uses(w) == USES
            {
                return None;
            }
            #[allow(clippy::arithmetic_side_effects)]
            // INVARIANT: uses < USES (checked), so the add stays in its field
            let next = w + 1;
            match p
                .state
                .compare_exchange_weak(w, next, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => return Some(next),
                Err(now) => w = now,
            }
        }
    }

    /// Give back `n` uses of the area at place `i`; the one who takes them to 0 on a dead area clears `present` in the same compare-and-swap
    /// (no use can be taken after it), then frees its bitmap and empties the place.
    fn drop_uses(&self, i: usize, p: &Place, n: u64) {
        #[cfg(feature = "fault-swapmap-sub-then-empty")]
        {
            // (the negative control: the uses taken to 0 with a subtraction, the place emptied after it: a use taken between the two reads a
            // freed bitmap and its give-back borrows through the word)
            let now = p.state.fetch_sub(n, Ordering::AcqRel).wrapping_sub(n);
            if uses(now) == 0 && !alive(now) {
                crate::sync::spin_loop();
                self.empty(i, p, now);
            }
        }
        #[cfg(not(feature = "fault-swapmap-sub-then-empty"))]
        let mut w = p.state.load(Ordering::Acquire);
        #[cfg(not(feature = "fault-swapmap-sub-then-empty"))]
        loop {
            debug_assert!(uses(w) >= n, "swap map: a use given back that was not held");
            let mut next = w.saturating_sub(n.min(uses(w)));
            let last = uses(next) == 0 && !alive(next);
            if last {
                next &= !PRESENT;
            }
            match p
                .state
                .compare_exchange_weak(w, next, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => {
                    if last {
                        self.empty(i, p, next);
                    }
                    return;
                }
                Err(now) => w = now,
            }
        }
    }

    /// The area at place `i` (state `w`: dead, no use, no longer present, its id still set so no attach takes the place) is gone: its bitmap
    /// freed, the place empty at the next generation.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: the generation wraps within its field (masked)
    fn empty(&self, i: usize, p: &Place, w: u64) {
        self.store.free(i);
        p.used.store(0, Ordering::Relaxed);
        p.scope.store(0, Ordering::Relaxed);
        let gen = (gen_of(w) + 1) & ((1 << (64 - GEN_SHIFT)) - 1);
        p.state.store(gen << GEN_SHIFT, Ordering::Release);
    }

    /// Is the place empty (no area, none being emptied)? Its word is the generation alone.
    const fn vacant(w: u64) -> bool {
        w & ((1 << GEN_SHIFT) - 1) == 0
    }

    /// Attach area `area` with `slots` slots, scoped to `scope` (validated by the caller: `area` in 1..2^20, `slots` in 1..=SWAP_SLOTS_MAX).
    /// Attaches and deaths may run at once (see the module comment: the place is reserved by a compare-and-swap first).
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: `area` is below 2^20 and the generation within its field, so the word's fields do not overlap
    pub fn attach(&self, area: u64, slots: u64, scope: Option<JobId>) -> Attached {
        if self.find(area).is_some() {
            return Attached::Exists;
        }
        // the reservation: a vacant place's word to the area's id, neither present nor alive
        let Some((i, p, w)) = self.places.iter().enumerate().find_map(|(i, p)| {
            let w = p.state.load(Ordering::Acquire);
            let reserved = gen_of(w) << GEN_SHIFT | (area & ID_MASK) << ID_SHIFT;
            (Self::vacant(w)
                && p.state
                    .compare_exchange(w, reserved, Ordering::SeqCst, Ordering::Acquire)
                    .is_ok())
            .then_some((i, p, w))
        }) else {
            return Attached::Exists;
        };
        // (another place of the same number, reserved or present: this attach gives up; of two that race, at least one sees the other)
        let twin = self.places.iter().enumerate().any(|(j, q)| {
            let x = q.state.load(Ordering::SeqCst);
            j != i && !Self::vacant(x) && id_of(x) == area
        });
        if twin {
            p.state.store(w, Ordering::Release);
            return Attached::Exists;
        }
        let words = slots.min(SWAP_SLOTS_MAX).div_ceil(64) as usize;
        if !self.store.make(i, words) {
            p.state.store(w, Ordering::Release);
            return Attached::NoMemory;
        }
        p.total.store(slots, Ordering::Relaxed);
        p.used.store(0, Ordering::Relaxed);
        p.hint.store(0, Ordering::Relaxed);
        p.scope.store(
            scope.map_or(0, |j| u64::from(j.index()) + 1),
            Ordering::Relaxed,
        );
        p.state.store(
            gen_of(w) << GEN_SHIFT | (area & ID_MASK) << ID_SHIFT | PRESENT | ALIVE,
            Ordering::Release,
        );
        Attached::Ok
    }

    /// Area `area` died: no slot is handed out from it any more; with no slot in use it is gone at once. Returns its slot count and scope
    /// (`None`: no live area of that number).
    pub fn kill(&self, area: u64) -> Option<(u64, Option<JobId>)> {
        let (i, p, mut w) = self.find(area)?;
        // (read before the death: the place keeps its scope until it is emptied, so a reader of the live scopes never sees a live area unscoped)
        let n = p.total.load(Ordering::Relaxed);
        let scope = match p.scope.load(Ordering::Relaxed) {
            0 => None,
            #[allow(clippy::arithmetic_side_effects)] // INVARIANT: s >= 1 here
            s => Some(JobId::from_index((s - 1) as u32)),
        };
        // (with no use held, `present` goes in the same compare-and-swap: no use is taken between the death and the bitmap's freeing)
        let next = loop {
            if !alive(w) || !present(w) || id_of(w) != area {
                return None;
            }
            let next = if uses(w) == 0 && cfg!(not(feature = "fault-swapmap-sub-then-empty")) {
                w & !ALIVE & !PRESENT
            } else {
                w & !ALIVE
            };
            match p
                .state
                .compare_exchange_weak(w, next, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => break next,
                Err(now) => w = now,
            }
        };
        self.lost.fetch_add(n, Ordering::Relaxed);
        if !present(next) {
            self.empty(i, p, next);
        }
        // (the negative control: the death clears `alive` alone and empties the place after it: a use taken between the two reads a freed
        // bitmap)
        #[cfg(feature = "fault-swapmap-sub-then-empty")]
        if uses(next) == 0 {
            crate::sync::spin_loop();
            self.empty(i, p, next);
        }
        Some((n, scope))
    }

    /// A free slot of `area` (a global slot number), now in use; `None` when the area is full, dead or unknown. Never allocates.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: the word index is below the bitmap's length, a slot below `total` (the last word's tail bits are never handed out)
    pub fn alloc(&self, area: u64) -> Option<u64> {
        let (i, p, w) = self.find(area)?;
        Self::take_use(p, w, true)?;
        let total = p.total.load(Ordering::Relaxed);
        let words = self.store.words(i);
        let n = words.len();
        let hint = p.hint.load(Ordering::Relaxed) as usize;
        for k in 0..n {
            let wi = (hint + k) % n;
            let Some(word) = words.get(wi) else { continue };
            let mut v = word.load(Ordering::Acquire);
            loop {
                let free = !v;
                if free == 0 {
                    break;
                }
                let bit = u64::from(free.trailing_zeros());
                let local = (wi as u64) * 64 + bit;
                if local >= total {
                    break;
                }
                match word.compare_exchange_weak(
                    v,
                    v | 1 << bit,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => {
                        p.used.fetch_add(1, Ordering::Relaxed);
                        p.hint.store(wi as u64, Ordering::Relaxed);
                        return Some(area << SWAP_AREA_SHIFT | local);
                    }
                    Err(now) => v = now,
                }
            }
        }
        self.drop_uses(i, p, 1);
        None
    }

    /// Give back a slot (a global number) that is in use: its page went, or the write that reserved it was given up. Accepted for a dead
    /// area too. A slot that is not in use is a bug of the caller (`false`; nothing changes).
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: `local % 64` is below 64
    pub fn free(&self, slot: u64) -> bool {
        let (area, local) = (slot >> SWAP_AREA_SHIFT, slot & ((1 << SWAP_AREA_SHIFT) - 1));
        let Some((i, p, w)) = self.find(area) else {
            return false;
        };
        if Self::take_use(p, w, false).is_none() {
            return false;
        }
        let total = p.total.load(Ordering::Relaxed);
        let bit = 1u64 << (local % 64);
        let was = (local < total)
            .then(|| self.store.words(i).get((local / 64) as usize))
            .flatten()
            .map(|word| word.fetch_and(!bit, Ordering::AcqRel) & bit != 0)
            .unwrap_or(false);
        if was {
            p.used.fetch_sub(1, Ordering::Relaxed);
        }
        self.drop_uses(i, p, if was { 2 } else { 1 });
        was
    }

    /// Is `slot` (a global number) in use?
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: `local % 64` is below 64
    pub fn in_use(&self, slot: u64) -> bool {
        let (area, local) = (slot >> SWAP_AREA_SHIFT, slot & ((1 << SWAP_AREA_SHIFT) - 1));
        let Some((i, p, w)) = self.find(area) else {
            return false;
        };
        if Self::take_use(p, w, false).is_none() {
            return false;
        }
        let set = local < p.total.load(Ordering::Relaxed)
            && self
                .store
                .words(i)
                .get((local / 64) as usize)
                .is_some_and(|word| word.load(Ordering::Acquire) >> (local % 64) & 1 != 0);
        self.drop_uses(i, p, 1);
        set
    }

    /// The live areas' places, with their state words.
    fn each(&self) -> impl Iterator<Item = (&Place, u64)> + '_ {
        self.places.iter().filter_map(|p| {
            let w = p.state.load(Ordering::Acquire);
            present(w).then_some((p, w))
        })
    }

    /// The slots in use in all areas, dead ones too.
    pub fn used(&self) -> u64 {
        self.each()
            .map(|(p, _)| p.used.load(Ordering::Relaxed))
            .fold(0, u64::saturating_add)
    }

    /// The free slots of the areas that are alive.
    pub fn free_slots(&self) -> u64 {
        self.each()
            .filter(|&(_, w)| alive(w))
            .map(|(p, _)| {
                p.total
                    .load(Ordering::Relaxed)
                    .saturating_sub(p.used.load(Ordering::Relaxed))
            })
            .fold(0, u64::saturating_add)
    }

    /// The slots of the areas that died, in all.
    pub fn lost(&self) -> u64 {
        self.lost.load(Ordering::Relaxed)
    }

    /// Does the area exist and live?
    pub fn alive(&self, area: u64) -> bool {
        self.find(area).is_some_and(|(_, _, w)| alive(w))
    }

    /// Is `area` a swap area (alive, or dead with pages still on it)?
    pub fn is_area(&self, area: u64) -> bool {
        self.find(area).is_some()
    }

    /// Is any swap area alive?
    pub fn any_alive(&self) -> bool {
        self.each().any(|(_, w)| alive(w))
    }

    /// Does the live area `area` have a free slot?
    pub fn has_room(&self, area: u64) -> bool {
        self.find(area).is_some_and(|(_, p, w)| {
            alive(w) && p.used.load(Ordering::Relaxed) < p.total.load(Ordering::Relaxed)
        })
    }

    /// The live areas, each with its scope (`None`: every job's).
    pub fn live_scopes(&self) -> impl Iterator<Item = (u64, Option<JobId>)> + '_ {
        self.each().filter(|&(_, w)| alive(w)).map(|(p, w)| {
            let scope = match p.scope.load(Ordering::Relaxed) {
                0 => None,
                #[allow(clippy::arithmetic_side_effects)] // INVARIANT: s >= 1 here
                s => Some(JobId::from_index((s - 1) as u32)),
            };
            (id_of(w), scope)
        })
    }

    /// The bits of each area's map agree with its count (the audit, at rest).
    pub fn audit(&self) -> Result<(), alloc::string::String> {
        for (i, p) in self.places.iter().enumerate() {
            let w = p.state.load(Ordering::Acquire);
            if !present(w) || Self::take_use(p, w, false).is_none() {
                continue;
            }
            let set: u64 = self
                .store
                .words(i)
                .iter()
                .map(|x| u64::from(x.load(Ordering::Acquire).count_ones()))
                .sum();
            let (used, total) = (
                p.used.load(Ordering::Relaxed),
                p.total.load(Ordering::Relaxed),
            );
            self.drop_uses(i, p, 1);
            if set != used || used > total {
                return Err(alloc::format!(
                    "swap area {}: {used} slots counted in use, {set} bits set, {total} slots",
                    id_of(w),
                ));
            }
        }
        Ok(())
    }
}
