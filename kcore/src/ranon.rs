//! `ran_on`: the set of harts that have run an address space (SCHED-SMP-SPEC 3.10, KERNEL-V1-SPEC 5.3, OD158 (1), TLB2).
//!
//! A TLB shootdown for a space need reach only the harts that may cache its translations: those that installed it. Each address space holds a
//! [`RanOn`], an atomic mask with one bit per hart index. The protocol has two halves and a fence on each (a store-buffering, Dekker, shape):
//!
//! * **The installing hart** calls [`RanOn::note`] **before** it writes `satp` with the space's root. The bit is set with a sequentially
//!   consistent read-modify-write and a full fence follows, so by the time the hart's page-table walker can read an entry of the space, the bit
//!   is visible to everyone.
//! * **The unmapper** (holding the space's `AS` lock) clears or downgrades the entries, and **then** calls [`RanOn::targets_after_change`], which
//!   issues a full fence and reads the mask. A hart whose bit it does not see had not yet set it when the mask was read, so every walk that hart
//!   makes afterwards happens after the change: it cannot cache what the unmapper took away.
//!
//! Bits are sticky: a hart that switches away from the space keeps its bit, because its user entries stay cached under the space's ASID (L18).
//! The only clear is a hart's own, when it goes offline ([`RanOn::forget`], KERNEL-V1-SPEC 5.3: it flushes its TLB first and starts with an empty
//! one when it comes back), which is why a hart's bit is only ever written by that hart.
//!
//! The mask says which harts; **which ASIDs and which pages** a flush on them names is the space's [`crate::asid::AsidSet`] and the changes' [`crate::unmapbatch::UnmapBatch`] (T312).
//!
//! A hart index is below 64 (`MAX_HARTS`), so the mask is one word. The set is by hart, not by ASID or page: the flush on each hart it reaches is by the
//! ASIDs the space held and the pages that changed (stage 2, T312).

use crate::sync::{fence, AtomicU64, Ordering};

/// The harts that have run one address space, and what the flushes made for it cost (statistics for the tests).
#[derive(Debug)]
pub struct RanOn {
    mask: AtomicU64,
    /// Harts fenced in all by the shootdowns made for this space (`debug_stat` 272).
    fenced: AtomicU64,
    /// The harts the last such shootdown reached (`debug_stat` 273).
    last: AtomicU64,
    /// The flushes made for this space, by what they named: ranges (`debug_stat` 275), whole ASIDs (276), the whole TLB (277), and the pages the
    /// ranges named in all (278). A step of a flush counts once, whatever number of harts it reached (T312).
    ranged: AtomicU64,
    whole_asid: AtomicU64,
    whole_tlb: AtomicU64,
    pages: AtomicU64,
}

impl Default for RanOn {
    fn default() -> Self {
        Self::new()
    }
}

impl RanOn {
    /// No hart has run the space.
    pub fn new() -> RanOn {
        RanOn {
            mask: AtomicU64::new(0),
            fenced: AtomicU64::new(0),
            last: AtomicU64::new(0),
            ranged: AtomicU64::new(0),
            whole_asid: AtomicU64::new(0),
            whole_tlb: AtomicU64::new(0),
            pages: AtomicU64::new(0),
        }
    }

    /// Hart `hart` is about to install the space (call it **before** the `satp` write). Cheap when the bit is already set: only `hart` ever
    /// writes its own bit, so a set bit seen by `hart` was set by it, before an earlier fence.
    pub fn note(&self, hart: usize) {
        let Some(bit) = bit_of(hart) else {
            return;
        };
        if self.mask.load(Ordering::Relaxed) & bit != 0 {
            return;
        }
        self.mask.fetch_or(bit, Ordering::SeqCst);
        fence(Ordering::SeqCst);
    }

    /// Hart `hart` has flushed its whole TLB and is going offline: it no longer has the space's translations (a hart that comes back starts
    /// with an empty TLB). Only `hart` itself calls it, with no user space installed on it.
    pub fn forget(&self, hart: usize) {
        if let Some(bit) = bit_of(hart) {
            self.mask.fetch_and(!bit, Ordering::SeqCst);
        }
    }

    /// The harts that have run the space, read **after** the caller changed the table (a full fence comes first, so the change is visible
    /// before the mask is read). The shootdown goes to these (see [`targets`]).
    pub fn targets_after_change(&self) -> u64 {
        fence(Ordering::SeqCst);
        self.mask.load(Ordering::SeqCst)
    }

    /// The mask with no ordering, for statistics and the tests' reads.
    pub fn peek(&self) -> u64 {
        self.mask.load(Ordering::Relaxed)
    }

    /// A shootdown for the space reached the harts in `reached`.
    pub fn record_fence(&self, reached: u64) {
        self.fenced
            .fetch_add(u64::from(reached.count_ones()), Ordering::Relaxed);
        self.last.store(reached, Ordering::Relaxed);
    }

    /// A flush step made for this space (see the fields).
    pub fn record_step(&self, step: &crate::unmapbatch::Step) {
        use crate::unmapbatch::Step;
        match step {
            Step::Range { range, .. } => {
                self.ranged.fetch_add(1, Ordering::Relaxed);
                self.pages.fetch_add(range.pages, Ordering::Relaxed);
            }
            Step::Asid(_) => {
                self.whole_asid.fetch_add(1, Ordering::Relaxed);
            }
            Step::WholeTlb => {
                self.whole_tlb.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    /// Flush steps made for this space: ranges, whole ASIDs, whole TLBs, pages named.
    pub fn steps(&self) -> (u64, u64, u64, u64) {
        (
            self.ranged.load(Ordering::Relaxed),
            self.whole_asid.load(Ordering::Relaxed),
            self.whole_tlb.load(Ordering::Relaxed),
            self.pages.load(Ordering::Relaxed),
        )
    }

    /// Harts fenced in all for this space.
    pub fn fenced(&self) -> u64 {
        self.fenced.load(Ordering::Relaxed)
    }

    /// The harts the last shootdown for this space reached.
    pub fn last_reached(&self) -> u64 {
        self.last.load(Ordering::Relaxed)
    }
}

/// The bit of hart index `hart`, or `None` if the index does not fit a word.
fn bit_of(hart: usize) -> Option<u64> {
    u32::try_from(hart).ok().and_then(|h| 1u64.checked_shl(h))
}

/// The harts a shootdown reaches: those that ran the space (`ran_on`) and are online, less the caller (`me`, which flushes itself).
pub fn targets(ran_on: u64, online: u64, me: usize) -> u64 {
    let own = bit_of(me).unwrap_or(0);
    ran_on & online & !own
}
