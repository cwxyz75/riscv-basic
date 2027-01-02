//! A fault on the bytes of a **frozen image** takes no family lock (DL10; INVARIANTS M3).
//!
//! One family is reached by every program: the boot image's, whose text every program maps. Its root is sealed by the kernel against every change for
//! the rest of its life (`vmofam::seal_for_good`), so the frame of each of its pages can be told once and for all: [`FrozenImage`], made in the
//! section that seals. A region of the root, or of a read-only child that only shows it (`Vmos::shown_root`), is told at `process_map`, under the
//! family's lock, where it lies in the image and how far a fault may go ([`FrozenView`]). A fault on such a region then needs the space's lock alone: it
//! reads the frames from the image, takes their references and writes the entries (`AddressSpace::fault_frozen`). Everything else falls back to the
//! family's section, which answers the same.
//!
//! **Why the image stays true, and stays there.** Its root is a plain VMO with no parent when it is sealed, against writes, shrinking and growth: no
//! write, commit, decommit, resize or supply changes which frame holds a page, and no File over it changes length (`content_seal_check`; a child that
//! shows it is read-only, which `file_check` refuses). Each frame is **pinned** while the image is there (PIN1), so no write-out takes it, whatever node
//! of the family a later SNAPSHOT moves it to, and the ledger counts it as ever. The image goes only with its root VMO (`release_last`), and a region
//! with a view holds a reference on its VMO, which keeps the root (a child keeps its parent): a fault that found such a region under the space's lock
//! reads an image that is there.

use super::*;

/// What a fault keeps of its region while it reaches the image.
#[derive(Clone, Copy)]
struct FrozenAt {
    start: u64,
    view: FrozenView,
    vmo_page: u64,
    fam: u64,
}

/// The frames of a frozen root, page by page. In a box of its own: its address is what a reader with no lock is given (the kernel's family cell).
pub struct FrozenImage {
    root: u64,
    pfns: alloc::vec::Vec<Pfn>,
}

/// Where a region of a frozen image lies in it, and how far its fault may go without the family's lock: a page `p` of the region's VMO below `end` is
/// the image's page `p + offset`. `end` 0: no view (the fault takes the family's section).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct FrozenView {
    offset: u32,
    end: u32,
}

impl FrozenView {
    pub const NONE: FrozenView = FrozenView { offset: 0, end: 0 };

    pub fn is_some(self) -> bool {
        self.end != 0
    }

    /// The image's page for page `page` of the region's VMO, when the view reaches it.
    pub fn image_page(self, page: u64) -> Option<usize> {
        if page >= u64::from(self.end) {
            return None;
        }
        usize::try_from(page.checked_add(u64::from(self.offset))?).ok()
    }

    /// The view of two regions of one VMO merged: the nearer end (a File made between their mappings may have cut the later one shorter).
    pub fn joined(self, other: FrozenView) -> FrozenView {
        FrozenView {
            offset: self.offset,
            end: self.end.min(other.end),
        }
    }
}

impl FrozenImage {
    /// The frames, page by page.
    pub fn frames(&self) -> &[Pfn] {
        &self.pfns
    }
}

impl Vmos {
    /// The frames of the store's frozen image, page by page (`None`: it has none).
    pub fn frozen_image(&self) -> Option<&[Pfn]> {
        self.image.as_deref().map(FrozenImage::frames)
    }

    /// The store's frozen image itself, at the address it keeps while it is there.
    pub fn frozen_record(&self) -> Option<&FrozenImage> {
        self.image.as_deref()
    }

    /// Make VMO `id` the store's frozen image: a plain root sealed against writes, shrinking and growth, every page resident. Each frame is pinned.
    /// `BadState`-like refusals are `NotCopyable`; `NoMemory` when the list cannot be had. Nothing changes on a refusal; a store holds one image.
    pub fn freeze_image<M: PhysMem>(&mut self, mm: &mut Mm<M>, id: u64) -> Result<(), VmoError> {
        use abi::vmo_seals::{GROW, SHRINK, WRITE};
        let fixed = WRITE | SHRINK | GROW;
        let v = self.vmo(id).ok_or(VmoError::Gone)?;
        if self.image.is_some()
            || v.kind != VmoKind::Plain
            || v.parent.is_some()
            || v.pager.is_some()
            || v.large
            || v.seals() & fixed != fixed
        {
            return Err(VmoError::NotCopyable);
        }
        let pages = u32::try_from(v.pages).map_err(|_| VmoError::NotCopyable)?;
        let mut pfns = alloc::vec::Vec::new();
        pfns.try_reserve_exact(pages as usize)
            .map_err(|_| VmoError::NoMemory)?;
        for page in 0..u64::from(pages) {
            let pfn = v.committed.get(page).filter(|&p| mm.db.is_managed(p));
            let Some(pfn) = pfn else {
                return Err(VmoError::NotCopyable);
            };
            pfns.push(pfn);
        }
        // (the box before the pins, so that a refusal has only pins to give back)
        self.image = Some(Self::pinned(mm, id, pfns)?);
        Ok(())
    }

    /// The image of root `root` over `pfns`, each pinned. A frame of its own (KT13).
    #[inline(never)]
    fn pinned<M: PhysMem>(
        mm: &mut Mm<M>,
        root: u64,
        pfns: alloc::vec::Vec<Pfn>,
    ) -> Result<crate::fbox::FBox<FrozenImage>, VmoError> {
        let image = crate::fbox::FBox::try_new(FrozenImage { root, pfns })
            .map_err(|_| VmoError::NoMemory)?;
        for (n, &pfn) in image.pfns.iter().enumerate() {
            if mm.db.pin(pfn).is_err() {
                Self::unpin_all(mm, image.pfns.get(..n).unwrap_or_default());
                return Err(VmoError::NoMemory);
            }
        }
        Ok(image)
    }

    fn unpin_all<M: PhysMem>(mm: &mut Mm<M>, pfns: &[Pfn]) {
        for &pfn in pfns {
            let dropped = mm.db.unpin(pfn);
            debug_assert!(dropped.is_ok(), "a pin of the image's is there to drop");
        }
    }

    /// Is `id` the image's root or a node above it? The image's frames are there and nowhere else (a SNAPSHOT of the root moves them to a hidden
    /// parent, and a merge moves them back down the same chain): all pinned, so the swap-out sweep has nothing to take of these, and naming them
    /// round after round would age every program's mappings of them for nothing.
    pub(super) fn holds_image(&self, id: u64) -> bool {
        let mut at = self.image.as_ref().map(|i| i.root);
        while let Some(node) = at {
            if node == id {
                return true;
            }
            at = self.vmo(node).and_then(|v| v.parent.map(|l| l.id.get()));
        }
        false
    }

    /// VMO `id` is going (`release_last`): the image goes with its root, its pins before the VMO's own references.
    pub(super) fn image_released<M: PhysMem>(&mut self, mm: &mut Mm<M>, id: u64) {
        if self.image.as_ref().is_some_and(|i| i.root == id) {
            if let Some(image) = self.image.take() {
                Self::unpin_all(mm, &image.pfns);
            }
        }
    }

    /// What a region of VMO `id` made now may fault without the family's lock: the image's own pages (to the end of the file, if a File was made from
    /// it), or those a read-only child that only shows the image inherits (`shown_end`).
    #[inline(never)]
    pub fn frozen_view(&self, id: u64) -> FrozenView {
        let Some(image) = self.image.as_ref() else {
            return FrozenView::NONE;
        };
        let Some(v) = self.vmo(id) else {
            return FrozenView::NONE;
        };
        let (offset, end) = if id == image.root {
            let end = if v.fbits & FB_FILED != 0 {
                v.pages.min(v.file_end())
            } else {
                v.pages
            };
            (0, end)
        } else {
            let Some((p, offset)) = self.shown_root(v) else {
                return FrozenView::NONE;
            };
            if v.parent.map(|l| l.id.get()) != Some(image.root) {
                return FrozenView::NONE;
            }
            let clip = Self::shown_clip(v, p, offset);
            let room = clip.min(v.inherit).min(v.pages);
            let held = (image.pfns.len() as u64).saturating_sub(offset);
            (offset, room.min(held))
        };
        match (u32::try_from(offset), u32::try_from(end)) {
            (Ok(offset), Ok(end)) => FrozenView { offset, end },
            _ => FrozenView::NONE,
        }
    }
}

impl<F: PageTableFormat> AddressSpace<F> {
    /// A fault that needs no family lock: a read or a fetch in a region with a [`FrozenView`] that cannot be written. The neighbours with no
    /// translation in the window are mapped with the page, as the locked path maps them. `None`: nothing was changed, and the fault takes the
    /// family's section, which decides (an address with no region, a refusal, a page past the view, a mapping already there that is wrong or
    /// aged).
    #[inline(never)]
    pub(super) fn fault_frozen<M: PhysMem>(
        &mut self,
        mem: &mut dyn crate::vmofam::MemAccess<M>,
        va: u64,
        access: Access,
        around: &mut Around,
    ) -> Option<Result<MappedPages, FaultError>> {
        if access == Access::Write {
            return None;
        }
        let page_va = va & !(PAGE_SIZE - 1);
        let (&start, region) = self.regions.range(..=page_va).next_back()?;
        if !region.frozen.is_some() || region.perms.get().write {
            return None;
        }
        let at = FrozenAt {
            start,
            view: region.frozen,
            vmo_page: region.vmo_page,
            fam: region.fam,
        };
        around.perms = region.perms.get();
        if let Some(mapped) = self.look_frozen(mem.view_alone(), va, access, start) {
            return mapped.map(Ok);
        }
        self.look_around(mem.view_alone(), page_va, around);
        let owed = Self::frozen_owed(mem, at, page_va, around)?;
        // (a process's tables were built and charged with its regions; an unmetered space may build one here, under the ledger's gate, as
        // `map_after_lock`)
        let mm = if self.meter.is_some() {
            mem.view_alone()
        } else {
            mem.mm()
        };
        Some(self.map_frozen(mm, page_va, owed, around))
    }

    /// What the space alone says of the fault: `None`, a page of the region starting at `start` is to be mapped; `Some(None)`, the fault is the
    /// locked path's; `Some(Some)`, it is answered already (another fault's neighbours: a spurious fault needs no section either).
    #[inline(never)]
    fn look_frozen<M: PhysMem>(
        &mut self,
        mm: &Mm<M>,
        va: u64,
        access: Access,
        start: u64,
    ) -> Option<Option<MappedPages>> {
        match self.fault_lookup(mm, va, access) {
            Ok(Lookup::Plan(plan)) if !plan.cow && !plan.aged && plan.start == start => None,
            Ok(Lookup::Mapped(m)) => Some(Some(m)),
            _ => Some(None),
        }
    }

    /// The pages of the window the image answers, their frames in `around.pfns`; `None` unless the faulting page is one.
    #[inline(never)]
    fn frozen_owed<M: PhysMem>(
        mem: &mut dyn crate::vmofam::MemAccess<M>,
        at: FrozenAt,
        page_va: u64,
        around: &mut Around,
    ) -> Option<u64> {
        let lo = around.lo;
        let faulting = page_va.checked_sub(lo)? / PAGE_SIZE;
        let first = at
            .vmo_page
            .checked_add(lo.checked_sub(at.start)? / PAGE_SIZE)?;
        let image = mem.frozen_image(at.fam)?;
        let mut owed = 0u64;
        let mut left = around.absent;
        while left != 0 {
            let i = left.trailing_zeros();
            left &= !(1u64 << i);
            let page = first.checked_add(u64::from(i))?;
            let frame = at.view.image_page(page).and_then(|p| image.get(p));
            if let (Some(&pfn), Some(slot)) = (frame, around.pfns.get_mut(i as usize)) {
                *slot = pfn;
                owed |= 1 << i;
            }
        }
        (owed & 1u64.checked_shl(u32::try_from(faulting).ok()?)? != 0).then_some(owed)
    }

    /// `fault_frozen`'s references and entries: one reference for each page of `owed`, the faulting page's first, then `map_owed`. A neighbour that
    /// gets no reference is left out. A frame of its own (KT13).
    #[inline(never)]
    fn map_frozen<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        page_va: u64,
        mut owed: u64,
        around: &mut Around,
    ) -> Result<MappedPages, FaultError> {
        let lo = around.lo;
        let at = page_va.saturating_sub(lo) / PAGE_SIZE;
        let faulting = around.pfns.get(at as usize).copied().unwrap_or_default();
        mm.db.inc(faulting).map_err(|_| FaultError::NoMemory)?;
        let perms = around.perms;
        let mut out = MappedPages {
            first: page_va,
            last: page_va,
            replaced: 0,
            exec: u64::from(perms.exec),
        };
        let mut want = owed & !(1 << at);
        while want != 0 {
            let i = want.trailing_zeros();
            want &= !(1u64 << i);
            let pfn = around.pfns.get(i as usize).copied().unwrap_or_default();
            if mm.db.inc(pfn).is_err() {
                owed &= !(1 << i);
                continue;
            }
            let va = lo.saturating_add(u64::from(i).saturating_mul(PAGE_SIZE));
            out.first = out.first.min(va);
            out.last = out.last.max(va);
            out.exec = out.exec.saturating_add(u64::from(perms.exec));
        }
        around.owed = owed;
        self.map_owed(mm, page_va, around)?;
        Ok(out)
    }
}
