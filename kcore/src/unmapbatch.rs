//! The unmap batch: the pages of one address space whose translations changed, and what a flush of them takes (SCHED-SMP-SPEC 3.10, OD158 (1), TLB2).
//!
//! Every path that takes a translation away from a space (an unmap, a protect that takes a permission off or to none, a decommit, a shrink, a
//! copy-on-write write-protect, the replace step that clears a range, a pager supply, a teardown chunk) says so here, page by page, as it writes the
//! entry (`AddressSpace` notes each one). The batch holds up to [`BATCH_PAGES`] pages as at most [`BATCH_RANGES`] contiguous ranges, merged as they
//! arrive; a change that does not fit (more pages, more ranges, or a page-table frame freed, whose cached walk a ranged flush need not drop) turns it
//! into "the whole ASID". It also carries the kind of change, a [`Change::Removal`] or only a [`Change::Downgrade`]: a later aging pass (M5) clears
//! Accessed bits as a downgrade and reuses the batch; nothing of aging is built here.
//!
//! The flush is [`UnmapBatch::plan`]: the steps (a range of one ASID, or the whole of one, or the whole TLB) for the ASIDs the space ran under
//! ([`crate::asid::AsidSnapshot`]), run by the kernel on the harts that ran the space and by the host models on theirs. **The frames of what the batch
//! names are dropped only after the flush has been made on every hart** (TLB2): [`UnmapBatch::commit`] is the one shape that makes it so.

use crate::asid::AsidSnapshot;

/// The page size the batch counts in (4 KiB: user mappings are never larger).
pub const PAGE: u64 = 4096;
/// The most pages a batch names; above it a flush is by ASID, not by range (SCHED-SMP-SPEC 3.10).
pub const BATCH_PAGES: u64 = 64;
/// The most separate ranges a batch holds; more of them is a flush by ASID too (a firmware call per range costs more than the flush it saves).
pub const BATCH_RANGES: usize = 4;
/// The most firmware calls (and local flushes) one plan makes; a plan that would make more is a flush of each ASID whole instead.
pub const MAX_STEPS: usize = 8;

/// What was done to the translations.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Change {
    /// A permission was taken away (a write-protect, a protect to less): the entry stays, with fewer rights. An aging pass is this.
    Downgrade,
    /// The entry was cleared.
    Removal,
}

/// A run of pages: `pages` of them from virtual address `start`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PageRange {
    pub start: u64,
    pub pages: u64,
}

impl PageRange {
    const EMPTY: PageRange = PageRange { start: 0, pages: 0 };

    /// The first address after the run.
    pub fn end(&self) -> u64 {
        self.start.saturating_add(self.pages.saturating_mul(PAGE))
    }

    /// The run in bytes (what the firmware takes: a length, not a page count).
    pub fn bytes(&self) -> u64 {
        self.pages.saturating_mul(PAGE)
    }
}

/// One thing a flush does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// Every translation of every ASID (the space's ASIDs are more than a snapshot holds: see [`crate::asid::AsidSet`]).
    WholeTlb,
    /// Every translation of one ASID.
    Asid(u16),
    /// The translations of a run of pages under one ASID.
    Range { asid: u16, range: PageRange },
}

/// The pages of one address space whose translations changed since the last flush.
#[derive(Clone, Debug)]
pub struct UnmapBatch {
    ranges: [PageRange; BATCH_RANGES],
    n: u8,
    pages: u64,
    whole: bool,
    kind: Option<Change>,
}

impl Default for UnmapBatch {
    fn default() -> Self {
        Self::new()
    }
}

impl UnmapBatch {
    /// Nothing changed.
    pub const fn new() -> UnmapBatch {
        UnmapBatch {
            ranges: [PageRange::EMPTY; BATCH_RANGES],
            n: 0,
            pages: 0,
            whole: false,
            kind: None,
        }
    }

    /// Did nothing change (so there is nothing to flush)?
    pub fn is_empty(&self) -> bool {
        self.kind.is_none()
    }

    /// Is the flush of the whole ASID, not of ranges?
    pub fn is_whole(&self) -> bool {
        self.whole
    }

    /// What was done: a removal if any page was removed, else a downgrade, else nothing.
    pub fn kind(&self) -> Option<Change> {
        self.kind
    }

    /// The ranges, ascending and apart (empty once the batch is whole).
    pub fn ranges(&self) -> &[PageRange] {
        self.ranges.get(..usize::from(self.n)).unwrap_or(&[])
    }

    /// The pages the ranges name (0 once the batch is whole).
    pub fn pages(&self) -> u64 {
        self.pages
    }

    fn kind_add(&mut self, kind: Change) {
        self.kind = Some(self.kind.map_or(kind, |k| k.max(kind)));
    }

    /// Turn the batch into the whole ASID.
    fn make_whole(&mut self) {
        self.whole = true;
        self.n = 0;
        self.pages = 0;
    }

    /// A page-table frame was freed (a table pruned, a space's tables destroyed): a flush by range need not drop the walks cached through it, so the
    /// flush is by ASID.
    pub fn note_tables(&mut self) {
        self.kind_add(Change::Removal);
        self.make_whole();
    }

    /// One page at `va` (page-aligned or not: its page) changed.
    pub fn note_page(&mut self, va: u64, kind: Change) {
        self.note_range(va, 1, kind);
    }

    /// The ranges that touch or overlap `[lo, hi)` merge into it, and the others close up in place at the front: returns the merged span and how many ranges
    /// were kept.
    fn close_up(&mut self, mut lo: u64, mut hi: u64) -> (u64, u64, usize) {
        let mut kept = 0usize;
        for i in 0..usize::from(self.n) {
            let Some(&r) = self.ranges.get(i) else {
                break;
            };
            if r.end() < lo || r.start > hi {
                if let Some(slot) = self.ranges.get_mut(kept) {
                    *slot = r;
                }
                kept = kept.saturating_add(1);
            } else {
                lo = lo.min(r.start);
                hi = hi.max(r.end());
            }
        }
        (lo, hi, kept)
    }

    /// Put the span `[lo, hi)` among the first `kept` ranges, ascending (the ones above it move up one; there is room: `kept < BATCH_RANGES`).
    fn insert(&mut self, kept: usize, lo: u64, hi: u64) {
        let at = self
            .ranges
            .get(..kept)
            .unwrap_or(&[])
            .iter()
            .position(|r| r.start > lo)
            .unwrap_or(kept);
        if let Some(tail) = self.ranges.get_mut(at..) {
            let n = kept.saturating_sub(at);
            if n > 0 && n < tail.len() {
                tail.copy_within(..n, 1);
            }
        }
        if let Some(slot) = self.ranges.get_mut(at) {
            *slot = PageRange {
                start: lo,
                pages: hi.saturating_sub(lo) / PAGE,
            };
        }
        self.n = u8::try_from(kept.saturating_add(1)).unwrap_or(u8::MAX);
    }

    /// `pages` pages from `va` changed. Merged with the ranges it touches; if the batch then names more than [`BATCH_PAGES`] pages, or holds more than
    /// [`BATCH_RANGES`] ranges, it is whole.
    pub fn note_range(&mut self, va: u64, pages: u64, kind: Change) {
        if pages == 0 {
            return;
        }
        self.kind_add(kind);
        if self.whole {
            return;
        }
        let start = va & !(PAGE - 1);
        let end = start.saturating_add(pages.saturating_mul(PAGE));
        if end <= start
            || end.saturating_sub(start) < pages.saturating_mul(PAGE)
            || pages > BATCH_PAGES
        {
            self.make_whole();
            return;
        }
        let (lo, hi, kept) = self.close_up(start, end);
        if kept >= BATCH_RANGES {
            self.make_whole();
            return;
        }
        self.insert(kept, lo, hi);
        let total = self
            .ranges()
            .iter()
            .fold(0u64, |a, r| a.saturating_add(r.pages));
        if total > BATCH_PAGES {
            self.make_whole();
            return;
        }
        self.pages = total;
    }

    /// Fold `other` into this batch (a second space's changes never go here: one batch is one space's).
    pub fn absorb(&mut self, other: &UnmapBatch) {
        let Some(kind) = other.kind else {
            return;
        };
        self.kind_add(kind);
        if other.whole {
            self.make_whole();
            return;
        }
        for r in other.ranges() {
            self.note_range(r.start, r.pages, kind);
        }
    }

    /// The steps a flush of this batch takes for the ASIDs in `asids`, one call of `f` each (none for an empty batch or a space no hart has run):
    ///
    /// * more ASIDs than the set holds (`overflow`): the whole TLB;
    /// * a whole batch, or ranges and ASIDs that would make more than [`MAX_STEPS`] steps: each ASID whole;
    /// * otherwise each range under each ASID.
    pub fn plan(&self, asids: &AsidSnapshot, mut f: impl FnMut(Step)) {
        if self.is_empty() {
            return;
        }
        if asids.overflow() {
            f(Step::WholeTlb);
            return;
        }
        let n_asids = asids.asids().len();
        let ranged = !self.whole && self.ranges().len().saturating_mul(n_asids) <= MAX_STEPS;
        for &asid in asids.asids() {
            if ranged {
                for &range in self.ranges() {
                    f(Step::Range { asid, range });
                }
            } else {
                f(Step::Asid(asid));
            }
        }
    }

    /// Flush, then release: `flush` runs first, with the batch's plan to carry out on every hart that may cache the translations; only when it has
    /// returned does `release` run, which drops the references on the frames the changes freed (TLB2: a frame is never reused while a hart caches a
    /// translation to it). Returns what `release` returns.
    pub fn commit<R>(self, flush: impl FnOnce(&UnmapBatch), release: impl FnOnce() -> R) -> R {
        flush(&self);
        release()
    }
}
