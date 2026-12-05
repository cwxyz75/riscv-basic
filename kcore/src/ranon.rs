//! `ran_on`: the set of harts that have run an address space (SCHED-SMP-SPEC 3.10, KERNEL-V1-SPEC 5.3, OD158 (1), TLB2).
//!
//! A TLB shootdown for a space need reach only the harts that may cache its translations: those that installed it. Each address space holds a
//! [`RanOn`], an atomic set with one bit per hart index (an [`AtomicHartSet`]: a word per 64 harts, sized at boot, OD279). The protocol has two halves and a fence on each (a store-buffering, Dekker, shape):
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
//! **Words (OD279).** A hart's bit lives in exactly one word of the set, and every step of the protocol is about one hart's bit: the installing hart's `fetch_or` of its
//! own bit and the full fence that follows it, the unmapper's full fence and its read of that bit's word. The store-buffering argument (the bit is visible before the
//! hart's walker can read an entry, or the walker's read comes after the change) is made for that one pair of a word and a fence, so it holds for each hart whatever the other words
//! do; the unmapper reads the words one after the other, and the reading of word `k` after the fence is all that hart `k * 64 + j` needs. No argument looks at two harts' bits
//! as one value. (`ran_on_concurrency` checks it with a set that spans two words.)
//!
//! The set is by hart, not by ASID or page: the flush on each hart it reaches is by the ASIDs the space held and the pages that changed (stage 2, T312).

use crate::harts::{AtomicHartSet, HartSet};
use crate::sync::{fence, AtomicU64, Ordering};

/// The harts that have run one address space, and what the flushes made for it cost (statistics for the tests).
#[derive(Debug)]
pub struct RanOn {
    set: AtomicHartSet,
    /// Harts fenced in all by the shootdowns made for this space (`debug_stat` 272).
    fenced: AtomicU64,
    /// The harts the last such shootdown reached (`debug_stat` 273).
    last: AtomicHartSet,
    /// The flushes made for this space, by what they named: ranges (`debug_stat` 275), whole ASIDs (276), the whole TLB (277), and the pages the
    /// ranges named in all (278). A step of a flush counts once, whatever number of harts it reached (T312).
    ranged: AtomicU64,
    whole_asid: AtomicU64,
    whole_tlb: AtomicU64,
    pages: AtomicU64,
}

impl Default for RanOn {
    /// A set that holds no hart and allocates nothing (what a cell is left with while it is rebuilt: [`RanOn::reset`] gives it its size back).
    fn default() -> Self {
        RanOn::new(0)
    }
}

impl RanOn {
    /// No hart has run the space; the set is for `harts` harts (the machine's count, from the device tree).
    pub fn new(harts: usize) -> RanOn {
        RanOn {
            set: AtomicHartSet::new(harts),
            fenced: AtomicU64::new(0),
            last: AtomicHartSet::new(harts),
            ranged: AtomicU64::new(0),
            whole_asid: AtomicU64::new(0),
            whole_tlb: AtomicU64::new(0),
            pages: AtomicU64::new(0),
        }
    }

    /// The set, empty again and the statistics zero, with the same size and **no allocation** (a pooled address-space cell starts every process this way: making a
    /// process allocates nothing, KT9). Needs the only reference, as a cell's arming does.
    pub fn reset(&mut self) {
        self.set.clear();
        self.last.clear();
        self.fenced.store(0, Ordering::Relaxed);
        for c in [&self.ranged, &self.whole_asid, &self.whole_tlb, &self.pages] {
            c.store(0, Ordering::Relaxed);
        }
    }

    /// How many harts the set was made for.
    pub fn harts(&self) -> usize {
        self.set.harts()
    }

    /// Hart `hart` is about to install the space (call it **before** the `satp` write). Cheap when the bit is already set: only `hart` ever
    /// writes its own bit, so a set bit seen by `hart` was set by it, before an earlier fence.
    pub fn note(&self, hart: usize) {
        if self.set.contains(hart, Ordering::Relaxed) {
            return;
        }
        self.set.insert(hart, Ordering::SeqCst);
        fence(Ordering::SeqCst);
    }

    /// Hart `hart` has flushed its whole TLB and is going offline: it no longer has the space's translations (a hart that comes back starts
    /// with an empty TLB). Only `hart` itself calls it, with no user space installed on it.
    pub fn forget(&self, hart: usize) {
        self.set.remove(hart, Ordering::SeqCst);
    }

    /// The harts that have run the space, read **after** the caller changed the table (a full fence comes first, so the change is visible
    /// before the set is read, a word at a time). The shootdown goes to these (see [`targets`]).
    pub fn targets_after_change(&self) -> HartSet {
        fence(Ordering::SeqCst);
        self.set.snapshot(Ordering::SeqCst)
    }

    /// [`targets_after_change`](Self::targets_after_change) without a set: the full fence is made now and the returned test reads the set a bit at a time
    /// (`SeqCst`, so each read is after the fence). No allocation: the kernel's flush paths run under locks that a heap allocation must not be made under
    /// (the frame lock is held at some of them). Each word is read as it is tested, which is what a snapshot of it would hold: TLB1's argument is per word.
    pub fn after_change(&self) -> impl Fn(usize) -> bool + '_ {
        fence(Ordering::SeqCst);
        move |h| self.set.contains(h, Ordering::SeqCst)
    }

    /// The set with no ordering, for statistics and the tests' reads.
    pub fn peek(&self) -> HartSet {
        self.set.snapshot(Ordering::Relaxed)
    }

    /// Has hart `hart` run the space (no ordering: a hart's own bit, or a statistic)?
    pub fn contains(&self, hart: usize) -> bool {
        self.set.contains(hart, Ordering::Relaxed)
    }

    /// Word `i` of the set, with no ordering (`debug_stat` 271's answer).
    pub fn peek_word(&self, i: usize) -> u64 {
        self.set.word(i, Ordering::Relaxed)
    }

    /// The members, lowest first, with no ordering (no allocation: the install path asks which harts to wait for).
    pub fn peek_iter(&self) -> impl Iterator<Item = usize> + '_ {
        self.set.iter(Ordering::Relaxed)
    }

    /// A shootdown for the space reached the harts in `reached`.
    pub fn record_fence(&self, reached: &HartSet) {
        self.fenced
            .fetch_add(reached.count() as u64, Ordering::Relaxed);
        self.last.store_from(reached, Ordering::Relaxed);
    }

    /// A shootdown for the space reached the harts below `harts` for which `reached` holds (no allocation).
    pub fn record_fence_where(&self, harts: usize, reached: impl Fn(usize) -> bool) {
        self.last.clear();
        let mut n = 0u64;
        for h in (0..harts.min(self.set.harts())).filter(|&h| reached(h)) {
            self.last.insert(h, Ordering::Relaxed);
            n = n.saturating_add(1);
        }
        self.fenced.fetch_add(n, Ordering::Relaxed);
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

    /// Word `i` of the harts the last shootdown for this space reached (`debug_stat` 273's answer).
    pub fn last_reached_word(&self, i: usize) -> u64 {
        self.last.word(i, Ordering::Relaxed)
    }

    /// The harts the last shootdown for this space reached.
    pub fn last_reached(&self) -> HartSet {
        self.last.snapshot(Ordering::Relaxed)
    }
}

/// Is hart `hart` one a shootdown reaches: it ran the space (`in_ran`), it is online, and it is not the caller (`me`, which flushes itself)? The one
/// rule [`targets`] applies to sets and the kernel applies to a hart at a time.
pub fn is_target(in_ran: bool, online: bool, hart: usize, me: usize) -> bool {
    in_ran && online && hart != me
}

/// How many harts of `0..harts` a shootdown asks (SFU3): counted once, as the set is decided, with the rule `in_set` applies to one hart; the count is what the
/// flush reports once a step was issued, and `0` when none was (the set may be non-empty and no step needed): [`reached`].
pub fn count_targets(harts: usize, in_set: impl Fn(usize) -> bool) -> usize {
    (0..harts).filter(|&h| in_set(h)).count()
}

/// The harts a flush reached: the `targets` counted when it decided its set, if a step was issued, else none.
pub const fn reached(issued: bool, targets: usize) -> usize {
    if issued {
        targets
    } else {
        0
    }
}

/// The harts a shootdown reaches: those that ran the space (`ran_on`) and are online, less the caller (`me`, which flushes itself).
pub fn targets(ran_on: &HartSet, online: &HartSet, me: usize) -> HartSet {
    let mut set = ran_on.clone();
    set.intersect(online);
    if me < set.harts() {
        set.remove(me);
    }
    set
}

#[cfg(all(test, not(any(loom, shuttle))))]
mod tests {
    use super::*;

    #[test]
    fn the_count_of_the_set_is_the_harts_it_names_and_reached_needs_a_step() {
        let ran = |h: usize| h.is_multiple_of(3);
        let me = 3;
        let in_set = |h: usize| is_target(ran(h), h != 9, h, me);
        // harts 0, 6, 12 .. 4092: the multiples of three, less 3 (me) and 9 (offline)
        let n = count_targets(4096, in_set);
        assert_eq!(n, 4096usize.div_ceil(3) - 2);
        assert_eq!(count_targets(4096, |_| false), 0);
        assert_eq!(count_targets(0, |_| true), 0);
        assert_eq!(reached(true, n), n);
        assert_eq!(
            reached(false, n),
            0,
            "no step was issued: no hart was reached"
        );
    }
}
