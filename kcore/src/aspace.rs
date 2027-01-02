//! VMOs (memory objects), address spaces (regions of VMOs mapped at virtual
//! addresses) and the page-fault path that ties them together.
//!
//! Rule (OS-ARCHITECTURE.md, section 6): every memory operation goes through the
//! VMO interface. A fault asks one question, "VMO, give me a page for this
//! offset", and lazy commit is the first answer; copy-on-write and pagers plug in
//! behind the same question later.
//!
//! Reference counts (see `frame`): a VMO holds one reference to each page it has
//! committed, and each mapping of a page holds one more. So a mapping keeps its
//! frame alive after the VMO is destroyed, and a frame returns to the free list
//! exactly when the last holder lets go.

use crate::frame::{Pfn, PAGE_SIZE};
use crate::job::{JobId, JobsAt, Resource};
pub use crate::pagemap::PageState;
use crate::pagemap::{Entry, PageMap};
use crate::pagetable::{MapError, PageTable, PageTableFormat, Perms, PermsCheck, PhysMem, Sv39};
use crate::vmofam::Sec;
use crate::Mm;
use falloc::Reserved;

mod frozen;
pub use frozen::{FrozenImage, FrozenView};
mod file;
mod payer;
pub use file::{FileAt, FileRec, Hold, Look, Put, StreamRemoved};
pub use payer::REPAY_PAGES;

/// Pages in a large page (a level-1 leaf of Sv39) and the block of a LARGE VMO (T318, KERNEL-V1-SPEC 4.3 as amended 2026-12-01).
pub const BLOCK_PAGES: u64 = 512;
/// Bytes in a large page.
pub const BLOCK_BYTES: u64 = BLOCK_PAGES * PAGE_SIZE;

/// Where a mapping of a LARGE VMO uses block leaves (T318): the 2 MiB slots that lie whole inside the mapping, when its address and its offset in the VMO
/// agree modulo a block (so that a slot's frames are one of the VMO's blocks, aligned as a leaf needs). Any other slot, and every slot of a mapping
/// whose address and offset do not agree, is mapped by 4 KiB leaves over the same frames. The answer depends on nothing that changes while the mapping
/// is split, trimmed or merged at block boundaries (`va - 4096 * vmo_page` stays), so a slot is mapped the same way for as long as it is mapped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LargeGeo {
    /// The mapping's first address and its length in pages (a user mapping is under 2^27 pages).
    start: u64,
    pages: u32,
    /// Do the mapping's address and its first page in the VMO agree modulo 2 MiB?
    agrees: bool,
}

impl LargeGeo {
    /// The geometry of a mapping at `start`, `pages` long, from page `vmo_page` of its VMO.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: modulo of a constant, and a division by one
    pub fn new(start: u64, pages: u64, vmo_page: u64) -> LargeGeo {
        LargeGeo {
            start,
            pages: u32::try_from(pages).unwrap_or(u32::MAX),
            agrees: (start / PAGE_SIZE) % BLOCK_PAGES == vmo_page % BLOCK_PAGES,
        }
    }

    /// Is the 2 MiB slot at `base` (an address aligned to a block) mapped by one leaf?
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: the mapping's range was checked against the user limit; base is aligned down from an address of the user half
    pub fn slot(&self, base: u64) -> bool {
        self.agrees
            && base.is_multiple_of(BLOCK_BYTES)
            && base >= self.start
            && base + BLOCK_BYTES <= self.start + u64::from(self.pages) * PAGE_SIZE
    }
}

/// The kind of access that faulted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    Read,
    Write,
    Exec,
}

impl FaultError {
    /// The error for a refused charge or allocation: QUOTA stays QUOTA, anything else is NO_MEMORY.
    pub fn from_status(s: abi::status::Status) -> FaultError {
        if s == abi::status::Status::Quota {
            FaultError::Quota
        } else {
            FaultError::NoMemory
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FaultError {
    /// The address is in no region.
    NoRegion,
    /// The region does not allow this kind of access.
    Denied,
    /// The region's VMO has been destroyed and the page was never mapped.
    VmoGone,
    /// No frame, no page-table frame or no room for the bookkeeping: the machine has no memory to give (NO_MEMORY).
    NoMemory,
    /// The job of the VMO, or one above it, is at a limit (pages or kernel bytes): QUOTA (OD188).
    Quota,
    /// The page table refused the mapping for a reason other than memory (for
    /// example something is already mapped there with other permissions).
    MapFailed(MapError),
    /// The page is absent and its VMO is backed by a pager (MM9): the caller asks the pager and waits.
    NeedPager(PagerNeed),
    /// The page is of a RESERVE VMO and has not been committed (`vmo_commit`): a program bug, not an exhausted machine (OD192 point 3). Ends the process.
    Uncommitted,
    /// A fault on an uncommitted page of a grow-down mapping (`abi::map_flags::GROWSDOWN`) could not commit its batch: the VMO's job, or one above it, is at
    /// its page limit (KLIM4, OD407 (4)). Final at once: no reclaim, no wait; the process ends with `arch::fault::STACK_OVERFLOW`.
    StackQuota,
    /// As `StackQuota`, for want of a frame (or of room for the commit's bookkeeping).
    StackNoMemory,
    /// A walk over the VMO's mappings holds the access off for its length (T335 slice C): a **write** to a page the VMO does not own while a SNAPSHOT
    /// of it is under way (the fence: no copy is made until every mapper of the source has lost its write permission), or any access to the source of
    /// a `pager_supply` under way (its frames are leaving it). Nothing was changed: a user fault returns to the instruction (after a switch point),
    /// a kernel copy and a call on the VMO wait for the walk's end, lending the walker their priority, and are made again (OD284). Also the access to a page of a
    /// range a REPLACE holds (NR6): the need is the REPLACE's operation (`PagerNeed::space_op`), and the thread waits for its end the same way.
    Fenced,
    /// The page is at or past the end of the last page that holds content of a pager's VMO (STR3): a touch there fails at once, and the pager is asked for
    /// nothing. A fault is an exception of kind PAGER; a kernel copy answers INVALID_ARGS.
    PastEnd,
}

/// A VMO named by what a holder keeps: its `id` (the place: the family's tag and the slot in it, which VID2 reuses) and its `uid` (never reused: CNT1,
/// OD415). Every holder outside `Vmos` holds this and not a bare id, and `MemAccess::fam` resolves it only after comparing the uid with the one the
/// place holds now, so a holder that outlives its VMO finds it gone and never another VMO. Equality compares both: a later VMO in the same place
/// is not equal to one that was.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct VmoRef {
    pub id: u64,
    pub uid: u64,
}

impl VmoRef {
    /// No VMO (uids start at 1, so no VMO has this).
    pub const NONE: VmoRef = VmoRef { id: 0, uid: 0 };
}

/// A page of a pager's VMO that nobody has supplied (MM9): which pager to ask, the VMO it made (the root of the family the access went through)
/// and the page in it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PagerNeed {
    /// The pager's number (a swap area's is below `1 << 20`; a pager's is below `SPACE_OP_PAGER`, `next_pager` refuses the rest), or one of the five sentinels below. A `u32`, so that the run `pages` fits the
    /// record's size: the need is in the frames of every walk of a page (KT13).
    pub pager: u32,
    pub vmo: VmoRef,
    pub page: u64,
    /// The run of pages the call that posted it needs from `page` on, 1 or more (NR1: a `vmo_write`, `vmo_commit` or `vmo_read` over absent pages asks the pager
    /// for the whole run in one request, as far as the call's range goes; the wait is for `page`, the first). 1 for a fault, a fence and a look, and for a swap's need but a supply's (T389: the run the supply has left, which the swap area reads ahead).
    pub pages: u32,
}

/// What a posted need is, by its `pager`: the kernel's remake loop is keyed on it (NR5, NR9), for a reply that is the refusal carrier `crate::refuse`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NeedKind {
    /// A page of a pager's VMO (or of a swap area) that nobody has supplied.
    Page,
    /// A hold's fence (`FENCE_PAGER`): wait for the VMO's end counter to move.
    Fence,
    /// A bounded look's budget ended (`LOOK_PAGER`): make the call again after a preemption point.
    Look,
    /// A call held off by the call of operation `token` on process `pid`'s address space (`SPACE_OP_PAGER`, NR5): wait for it to end, lending it the priority.
    SpaceOp { pid: u64, token: u32 },
    /// A call whose step found a word it works on changing under every try (a PI futex's lock word, `SETTLE_PAGER`, NR7, NR9): pass a preemption point, then make the call
    /// again; a kill ends the thread, `thread_interrupt` answers INTERRUPTED, and `deadline` (a time in ns, `u64::MAX`: none) ends it with TIMED_OUT.
    Settle { deadline: u64 },
    /// The tables a large call built were found stale in its final section (`STALE_PAGER`, T372, NR9): no remake of the trap's; the call's own rounds take it (`Machine::take_tables_stale`) and build what is missing.
    Stale,
}

impl PagerNeed {
    /// The need of a call that process `pid`'s address space refused for the range that operation `token` holds (NR5): `vmo.id` is the process, `page` the token.
    pub const fn space_op(pid: u64, token: u32) -> PagerNeed {
        PagerNeed {
            pager: SPACE_OP_PAGER,
            vmo: VmoRef { id: pid, uid: 0 },
            page: token as u64,
            pages: 1,
        }
    }

    /// The need of a call whose step met a word that other threads keep storing to (NR9): the kernel passes a preemption point and makes the call again, until
    /// the word settles, a kill or an interrupt ends the thread's call, or `deadline` (a time in ns; `u64::MAX`: none) passes.
    pub const fn settle(deadline: u64) -> PagerNeed {
        PagerNeed {
            pager: SETTLE_PAGER,
            vmo: VmoRef { id: 0, uid: 0 },
            page: deadline,
            pages: 1,
        }
    }

    /// The mark of a large call whose final section found its prebuilt tables stale (NR9): not a wait, a signal to the call's own rounds, which take it before the call returns.
    pub const fn stale() -> PagerNeed {
        PagerNeed {
            pager: STALE_PAGER,
            vmo: VmoRef { id: 0, uid: 0 },
            page: 0,
            pages: 1,
        }
    }

    /// What kind of need this is.
    pub fn kind(&self) -> NeedKind {
        match self.pager {
            FENCE_PAGER => NeedKind::Fence,
            LOOK_PAGER => NeedKind::Look,
            SPACE_OP_PAGER => NeedKind::SpaceOp {
                pid: self.vmo.id,
                token: self.page as u32,
            },
            STALE_PAGER => NeedKind::Stale,
            SETTLE_PAGER => NeedKind::Settle {
                deadline: self.page,
            },
            _ => NeedKind::Page,
        }
    }
}

/// A pager VMO's pager (MM9; OMM1): its number, the key its requests carry and its object, packed so that the VMO's record keeps its size (KT13). A
/// pager's number is below 2^32 (`pager_create` refuses past it).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PagerTag {
    key: u64,
    gen: u64,
    index: u32,
    pager: core::num::NonZeroU32,
}

impl PagerTag {
    /// The tag of pager `pager` (none for a number that does not fit: such a VMO is never made), whose object is `obj`.
    fn new(pager: u64, key: u64, obj: Option<crate::object::ObjId>) -> Option<PagerTag> {
        let [index, gen] = obj.unwrap_or(crate::object::ObjId::NONE).to_words();
        Some(PagerTag {
            key,
            gen,
            index: u32::try_from(index).ok()?,
            pager: core::num::NonZeroU32::new(u32::try_from(pager).ok()?)?,
        })
    }

    fn pager(self) -> u64 {
        u64::from(self.pager.get())
    }

    fn obj(self) -> Option<crate::object::ObjId> {
        let o = crate::object::ObjId::from_words([u64::from(self.index), self.gen])?;
        (o != crate::object::ObjId::NONE).then_some(o)
    }
}

/// What a fault's first step found (`AddressSpace::fault_lookup`).
#[derive(Debug, PartialEq, Eq)]
pub enum Lookup {
    /// The page is already mapped and allows the access: nothing to do.
    Mapped(MappedPages),
    /// The page to fetch from the VMO and map.
    Plan(FaultPlan),
    /// The page is of a region a live REPLACE holds (NR6): the fault maps nothing and waits for the REPLACE's end; the token is the REPLACE's operation.
    Held(u32),
}

/// A fault's window of neighbours, and what it maps once the family's lock is let go. Kept in the fault's own frame, under the space's lock.
#[derive(Clone, Copy, Debug)]
struct Around {
    /// The first page of the window (an address), `u64::MAX` before it was looked at.
    lo: u64,
    /// The pages of the window (bit `i` is `lo + i` pages) with no translation, asked before the family's lock.
    absent: u64,
    /// The pages of `absent`, and the faulting page, that have a reference taken and no entry yet.
    owed: u64,
    perms: Perms,
    pfns: [Pfn; FAULT_AROUND_WINDOW_PAGES as usize],
}

impl Around {
    const NONE: Around = Around {
        lo: u64::MAX,
        absent: 0,
        owed: 0,
        perms: Perms {
            read: false,
            write: false,
            exec: false,
            user: false,
        },
        pfns: [0; FAULT_AROUND_WINDOW_PAGES as usize],
    };
}

/// The region and page a fault is about, with the region's generation: enough to fetch the page without holding the address space and to
/// notice afterwards that the region went away.
#[derive(Clone, PartialEq, Eq)]
pub struct FaultPlan {
    start: u64,
    page: u64,
    page_va: u64,
    vmo: VmoRef,
    vmo_page: u64,
    perms: Perms,
    pages: u64,
    gen: u64,
    /// The access is a write: a page the VMO only inherits is copied into it first (MM8).
    write: bool,
    /// The page is mapped read-only and the region allows writes: this fault replaces the mapping by one of the VMO's own page.
    cow: bool,
    /// The page is mapped and allows the access, but the aging pass took its accessed flag away (T321, Svade): the access faulted so that the use is seen,
    /// and the fault sets the flag again (`fault_aged`) with nothing to fetch or map.
    aged: bool,
    /// The region is a grow-down one (`Region::growsdown`): a page of its RESERVE VMO that is not committed is committed, a batch at a time, by the fault.
    grows: bool,
    /// The region was made through a File (`Shape::viewed`, STR7): a touch past the end of the file it shows is a fault (`found_past_end`, STR24).
    viewed: bool,
}

// (by hand, not derived: the derived `fmt` builds arrays of every field's name and value, over KT13's 1 KiB frame in an unoptimised build)
impl core::fmt::Debug for FaultPlan {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let mut d = f.debug_struct("FaultPlan");
        debug_faultplan_0(self, &mut d);
        debug_faultplan_1(self, &mut d);
        d.finish()
    }
}

/// Fields of `FaultPlan`'s `Debug`, a few per frame (KT13).
#[inline(never)]
fn debug_faultplan_0(s: &FaultPlan, d: &mut core::fmt::DebugStruct<'_, '_>) {
    d.field("start", &s.start);
    d.field("page", &s.page);
    d.field("page_va", &s.page_va);
    d.field("vmo", &s.vmo);
    d.field("vmo_page", &s.vmo_page);
    d.field("perms", &s.perms);
}

/// Fields of `FaultPlan`'s `Debug`, a few per frame (KT13).
#[inline(never)]
fn debug_faultplan_1(s: &FaultPlan, d: &mut core::fmt::DebugStruct<'_, '_>) {
    d.field("pages", &s.pages);
    d.field("gen", &s.gen);
    d.field("write", &s.write);
    d.field("cow", &s.cow);
}

impl FaultPlan {
    /// The VMO and the page in it the fault needs.
    pub fn vmo_page(&self) -> (VmoRef, u64) {
        (self.vmo, self.vmo_page.saturating_add(self.page))
    }
}

/// Why `AddressSpace::fault_map` did not map.
#[derive(Debug, PartialEq, Eq)]
pub enum FaultMapError {
    /// The region was unmapped (or replaced) since the lookup: look the fault up again.
    Stale,
    Fault(FaultError),
}

/// What a protect changed (MM7): the caller owes the other harts a shootdown after a downgrade and an instruction-cache sync for new code.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ProtectStats {
    /// Some page lost a permission it had (a downgrade): every hart must drop its translations of the range.
    pub downgraded: bool,
    /// Pages that became executable (PL7).
    pub exec_pages: u64,
}

/// Why `protect_range` refused (nothing changed).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProtectError {
    /// Not page aligned, empty, or outside the address space.
    BadRange,
    /// Part of the range is not mapped.
    NotMapped,
    /// A permission asked for is beyond what the mapping may be raised to, or write and execute together.
    Denied,
    /// Splitting at the edges would pass `MAX_REGIONS`, or the kernel has no memory for the entry (NO_MEMORY).
    TooMany,
    /// Splitting at the edges would pass the job's limit on regions (`set_region_limit`): QUOTA.
    Quota,
    /// Part of the range is held by a call under way (a replacement, NR5): nothing changed; the caller waits for its end (the operation `AddressSpace::refused_by` names) and
    /// makes the call again. (The token is not in the variant: an error of eight bytes instead of one made every function over it a frame larger, KT13.)
    Held,
    /// The range cuts a mapping of a LARGE VMO inside one of its 2 MiB blocks (T318): INVALID_ARGS, nothing changed.
    Block,
}

/// The mapping a futex word lies in (`AddressSpace::futex_region`, OF4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FutexMap {
    pub vmo: VmoRef,
    /// The key of the VMO's family (`Region::fam`): the section that holds the VMO is found by it.
    pub fam: u64,
    pub vmo_page: u64,
    pub start: u64,
    pub perms: Perms,
}

/// A region as `process_map_info` reports it.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct RegionInfo {
    pub start: u64,
    pub pages: u64,
    pub vmo: VmoRef,
    /// The koid of the VMO's object (`Region::koid`): 0 for a mapping the kernel made from a VMO that has no object.
    pub koid: u64,
    pub vmo_page: u64,
    pub perms: Perms,
    pub max_perms: Perms,
    /// The mapping grows down by the fault (`GROWSDOWN`, KLIM4).
    pub grows: bool,
    /// The mapping has been writable at some time (DL3: a clone of it keeps the fact, and a job under the code-creation policy cannot raise it to execute).
    pub written: bool,
    /// The mapping was made from a File of its VMO (STR7): a clone of it that shares the VMO is counted as outside the file's maker too.
    pub viewed: bool,
}

impl core::fmt::Debug for RegionInfo {
    // (by hand: the derive's frame with the STR7 word met KT13's 1,024 bytes)
    #[inline(never)]
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let mut d = f.debug_struct("RegionInfo");
        d.field("start", &self.start).field("pages", &self.pages);
        d.field("vmo", &self.vmo).field("koid", &self.koid);
        d.field("vmo_page", &self.vmo_page);
        d.field("perms", &self.perms)
            .field("max_perms", &self.max_perms);
        d.field("flags", &(self.grows, self.written, self.viewed));
        d.finish()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegionError {
    Misaligned,
    NonCanonical,
    /// Zero pages, or a range that wraps or leaves the address space.
    BadRange,
    BadPerms(MapError),
    Overlap,
    NoSuchVmo,
    /// The pages asked for are not all inside the VMO.
    OutsideVmo,
    NoRegion,
    /// The address space already has `MAX_REGIONS` regions, or the kernel has no memory for the entry (NO_MEMORY).
    TooMany,
    /// The address space already has as many regions as its job's limit allows (`set_region_limit`): QUOTA.
    Quota,
    /// Part of the range is held by a call under way (NR5): nothing changed; the caller waits for that call's end (the operation `AddressSpace::refused_by` names) and
    /// makes the call again. The one conflict that waits.
    Held,
    /// The range cuts a mapping of a LARGE VMO inside one of its 2 MiB blocks (T318): INVALID_ARGS, nothing changed.
    Block,
    /// A replacement's new region could write, and its VMO is sealed against writes (or is read-only) in the section that swaps it in (DSC4): ACCESS_DENIED. The old regions are gone, as for `TooMany`.
    Sealed,
    /// A replacement would take more than `REPLACE_MAX_OLD` regions away in its one swapping section (T306, X4): TOO_BIG, nothing changed.
    Wide,
}

/// The most regions one `process_map` with REPLACE takes away (T306): its swap removes them in one section under every address-space lock, so their
/// number is bounded (X4) as an unmap step's is; a range over more is TOO_BIG (the C library replaces it in parts).
pub const REPLACE_MAX_OLD: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VmoGone;

/// Why `Vmos::retain_for_io` took no hold (IOMMU-SPEC 4.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IoHoldError {
    /// The id is not a live VMO.
    Gone,
    /// Not a DMA VMO: plain, device, pager-backed and copy-on-write VMOs are never mapped for a device (WRONG_TYPE).
    NotDma,
    /// No pages, or a range that is not inside the VMO (INVALID_ARGS).
    OutOfRange,
    /// The frame list could not be allocated.
    NoMemory,
}

/// A DMA VMO being made (`Vmos::dma_begin`): its frames are taken and zeroed a step at a time, under `FRAME` only, while no handle
/// names it; `Vmos::dma_finish` makes it a VMO, `Vmos::dma_abort` undoes it.
#[must_use = "a DMA build holds its frames and its charge: finish or abort it"]
pub struct DmaBuild {
    /// The tag of the family whose store began it (`Vmos::family_tag`, T305 B): it is finished or undone there.
    fam: u32,
    /// The uid the VMO will have (taken by the caller before the build began).
    uid: u64,
    job: JobId,
    pages: u64,
    leaf_bytes: u64,
    committed: PageMap,
    done: u64,
}

impl DmaBuild {
    /// An id of the family the build was begun in (its tag in the high half: `MemAccess::fam` of it is that family's section; 0 in a store of
    /// every VMO, whose sections are all the one store).
    pub fn family_id(&self) -> u64 {
        u64::from(self.fam) << 32
    }

    /// Take and zero the next `RANGE_STEP` frames (under `FRAME`; the index's leaves come from the heap). `Ok(true)` when every frame is
    /// taken; `NoMemory` if a frame or a leaf cannot be had (then `Vmos::dma_abort`).
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: done <= pages
    pub fn step<M: PhysMem>(&mut self, mm: &mut Mm<M>) -> Result<bool, VmoError> {
        self.step_with(&mut mm.db, &mut mm.mem)
    }

    /// `step` over the frame database and its memory borrowed apart.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: done <= pages
    pub fn step_with<M: PhysMem>(
        &mut self,
        db: &mut crate::frame::FrameDb,
        mem: &mut M,
    ) -> Result<bool, VmoError> {
        let end = self.pages.min(self.done + RANGE_STEP as u64);
        while self.done < end {
            let pfn = db.alloc().ok_or(VmoError::NoMemory)?;
            mem.zero_frame(pfn);
            if self.committed.insert(self.done, pfn).is_err() {
                let _ = db.dec(pfn);
                return Err(VmoError::NoMemory);
            }
            self.done += 1;
        }
        Ok(self.done == self.pages)
    }

    pub fn pages(&self) -> u64 {
        self.pages
    }
}

impl VmoError {
    /// The error for a refused charge or allocation: QUOTA stays QUOTA, anything else is NO_MEMORY.
    pub fn from_status(s: abi::status::Status) -> VmoError {
        if s == abi::status::Status::Quota {
            VmoError::Quota
        } else {
            VmoError::NoMemory
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VmoError {
    Gone,
    OutOfRange,
    /// No frame, or no room for the bookkeeping, or the system-wide backstop is spent: NO_MEMORY.
    NoMemory,
    /// The VMO's job, or one above it, is at a limit (pages or kernel bytes): QUOTA (OD188).
    Quota,
    /// Device memory is never read or written through the kernel.
    Device,
    /// The VMO's memory is fixed (DMA frames are committed for good).
    Fixed,
    /// The VMO was not made resizable.
    NotResizable,
    /// A SNAPSHOT child must be charged to the source's job (the pages never change payer).
    JobMismatch,
    /// A VMO with children cannot change size (KERNEL-V1-SPEC 3.5).
    HasChildren,
    /// The access needs a page of a pager's VMO that has not been supplied (MM9; `Vmos::take_need` says which).
    NeedPager,
    /// Not a pager VMO, or the pages are not the source's own to give.
    NotSuppliable,
    /// Make the child of a device or DMA VMO: their frames are fixed.
    NotCopyable,
    /// A chunked decommit or shrink of the VMO is under way (T207 PR 3a): try again.
    Busy,
    /// The page is of a RESERVE VMO and has not been committed (`vmo_commit`).
    NotCommitted,
    /// The VMO is a read-only child (made from a handle without WRITE, OD213 (9)): nothing may write or commit it, or take its pages away.
    ReadOnly,
    /// A decommit of a pager's VMO kept pages that are dirty or in transit (T317); the clean ones went: BAD_STATE.
    Unclean,
    /// The VMO has no content size (a stream is made over a VMO that has one), or is not one that can have one (a pager's, a DMA, a LARGE VMO): STR1.
    NotFile,
    /// A stream write needs the file's pager to allow growth past its limit (STR2): the range is in the call's `FileAt` (`FileAt::grant_need`), and the call waits for the pager.
    NeedGrant,
    /// The VMO already names a pager for its growth (`pager_attach_grants`), or names another one than the caller (STR2).
    Granted,
    /// A seal of the VMO (DSC4) refuses the call: ACCESS_DENIED. Also a `vmo_seal` once `SEAL` is set.
    Sealed,
    /// `vmo_seal` with WRITE while a writable mapping of the VMO lives (Linux's EBUSY): BAD_STATE.
    Mapped,
    /// `vmo_seal` with WRITE of a PRIVATE child whose parent can still be written (it is not sealed against writes itself): BAD_STATE.
    ParentOpen,
}

/// What a walk through a family found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Hit {
    /// A frame, and whether the VMO the walk began at owns it.
    Frame(Pfn, bool),
    /// An explicit hole: the page reads as zeros.
    Zero,
    /// The page is out on swap (T323): it exists, has no frame, and is not zero.
    Swapped,
}

/// Where a climb up a chain of copy-on-write links is (VID4, OD418 (2)): the node it is at, the page in it, whether the climb began at a node that owns what it finds (a
/// read-only child owns nothing), the window the first node inherits when a shrink has cut it (`first_inherit`: only while `own`), and the first node with a pager the
/// climb passed (and the page in it), which is the pager a page nobody has is asked of (MM9). **Three words and the flags**, whatever the depth: a cursor does not
/// remember the links it climbed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChainAt {
    node: u64,
    page: u64,
    /// The window the first node inherits when a shrink has cut it (`NO_WINDOW`: none).
    first_inherit: u64,
    /// The first node with a pager passed and the page in it (node 0: none).
    pager: (u64, u64),
    /// For `ChainGoal::Prefix`: the pages the walk still looks at (the window the links pass on, in the start's pages) and the first page found with something behind it.
    limit: u64,
    first: u64,
    own: bool,
}

/// `ChainAt::first_inherit` when no shrink has cut the first node's window.
const NO_WINDOW: u64 = u64::MAX;

/// What a climb looks for (`Vmos::chain_find`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ChainGoal {
    /// The first node that has an entry for the page (a frame, a hole or a swap slot), or where the chain ends (its root, or the end of what a node inherits).
    Entry,
    /// The node `root`: the page of the cursor is then the sum of the links' offsets, the base of the start under `root` (the stranger look's).
    Node(u64),
    /// The first page of `from .. end` (pages of the start) that has an entry in the start or in any ancestor it inherits it from: `Found::page` is that page less `from`
    /// (`end - from` when none has). The pages at the start of a window with nothing behind them (a `fork`'s grow-down stack, KLIM4): one entry search a node, never a
    /// look at each page.
    Prefix { from: u64, end: u64 },
}

/// What one slice of a climb found (`Vmos::chain_find`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ChainStep {
    /// The climb ended: at the node and page that hold the answer (`entry`), or at the node where the chain ended with `Entry::None` (past what the node inherits, or its
    /// root), or, for `ChainGoal::Node`, at the node reached. `own`: the climb never left the node it began at. `pager`: the first node with a pager passed, and the page in it.
    Found {
        node: u64,
        page: u64,
        entry: Entry,
        own: bool,
        /// The first node with a pager passed and the page in it (node 0: none).
        pager: (u64, u64),
    },
    /// The budget ran out before the climb ended: the cursor (`chain_find`'s `at`) is where to go on from.
    More,
    /// The node the climb began at, or one on the way, is not there.
    Gone,
}

/// What a sliced walk keeps from one section of a family to the next (VID4, OD418 (3)), in the caller's frame: where it was (`at`, a climb's cursor, or `scan`, the seat a
/// scan of a hidden node's children goes on from, and `found`, the climb that came before such a scan), the family's shape counter as the slice left it, and how many times
/// the walk began again because the shape had moved. **A walk that resumes with the shape unchanged goes on from its cursor; one that finds it moved starts again from its
/// start, and after `RESTARTS_BEFORE_ONE_HOLD` restarts it finishes in one hold of the family's lock** (`Vmos::climb`), bounded by the family's nodes, which KW1 accepts as a bound
/// (the live-objects backstop). Nothing returns RETRY, nothing waits, and no change to the family is held off.
#[derive(Clone, Copy, Debug)]
pub struct Resume {
    at: Option<ChainAt>,
    scan: Option<u64>,
    found: Option<(u64, u64, Pfn)>,
    shape: u64,
    restarts: u8,
}

impl Resume {
    /// A walk that has not begun.
    pub const NEW: Resume = Resume {
        at: None,
        scan: None,
        found: None,
        shape: 0,
        restarts: 0,
    };

    /// A walk that finishes in one hold at once: the caller cannot end its section (the form of the unsliced callers, and of a walk that is not to be sliced).
    pub const fn one_hold() -> Resume {
        Resume {
            restarts: ONE_HOLD_FORM,
            ..Resume::NEW
        }
    }

    /// Does the walk go on in one hold of the family's lock?
    fn holds(&self) -> bool {
        self.restarts >= RESTARTS_BEFORE_ONE_HOLD
    }

    /// The restarts so far.
    pub fn restarts(&self) -> u8 {
        self.restarts
    }

    /// Is a slice of this walk waiting to be resumed?
    pub fn pending(&self) -> bool {
        self.at.is_some() || self.scan.is_some() || self.found.is_some()
    }

    /// The family's shape is `now`: a walk waiting to be resumed that left it as another begins again (counted: after two restarts it holds). Whether it goes on from its cursor.
    fn sync(&mut self, now: u64) -> bool {
        if !self.pending() {
            return false;
        }
        if self.shape == now {
            return true;
        }
        self.at = None;
        self.scan = None;
        self.found = None;
        self.restarts = self.restarts.saturating_add(1);
        false
    }
}

/// What a VMO shows at a page (`Vmos::shows`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shows {
    /// A frame, and whether the VMO owns it.
    Frame(Pfn, bool),
    /// An explicit hole: zeros.
    Hole,
    /// Out on swap.
    Swapped,
    /// Nothing in the chain.
    Nothing,
    /// The VMO is gone.
    Gone,
}

/// Where the bytes of a read of a VMO go (`Vmos::read_step_into`): a plain slice (`vmo_read`'s buffer), or a read request's own buffer, which the stepper fills straight from
/// the frames with no staging copy (AVR2, the launch-rate fix). `at` is the byte's offset in the read's range.
pub trait ReadDest {
    /// `n` bytes from physical address `pa` to offset `at`.
    fn put_frame<M: PhysMem>(&mut self, mem: &M, at: usize, pa: u64, n: usize);
    /// `n` zero bytes at offset `at` (a page nobody has).
    fn put_zero(&mut self, at: usize, n: usize);
}

impl ReadDest for [u8] {
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: `at + n` is inside the slice (the read's range was checked against its length)
    fn put_frame<M: PhysMem>(&mut self, mem: &M, at: usize, pa: u64, n: usize) {
        if let Some(dest) = self.get_mut(at..at + n) {
            mem.read_bytes(pa, dest);
        }
    }
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: as `put_frame`
    fn put_zero(&mut self, at: usize, n: usize) {
        if let Some(dest) = self.get_mut(at..at + n) {
            dest.fill(0);
        }
    }
}

/// Where a sliced read of a VMO has got to (`Vmos::read_step`): the bytes done, and the state of the climb in the page it is at.
#[derive(Clone, Copy, Debug)]
pub struct ReadAt {
    done: usize,
    rs: Resume,
    /// Begun as a one-hold read (`one_hold`): the restart count is not reset between pages.
    one: bool,
}

impl ReadAt {
    /// A read that has not begun.
    pub const NEW: ReadAt = ReadAt {
        done: 0,
        rs: Resume::NEW,
        one: false,
    };

    /// The bytes read so far (a step that met a page it must wait for keeps the bytes before it, AVR2).
    pub const fn done(&self) -> usize {
        self.done
    }

    /// A read that is done in one hold (the walk's budget is the family's nodes).
    pub const fn one_hold() -> ReadAt {
        ReadAt {
            done: 0,
            rs: Resume::one_hold(),
            one: true,
        }
    }
}

/// What the plan of a write or commit decided for one page (VID4, OD418 (3), the plan/apply split): the apply does this and nothing else, and climbs nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Planned {
    /// The VMO has a frame of its own there already (a write needs nothing, a commit skips it).
    Own,
    /// An inherited frame no other node sees: the node and page that hold it, and the frame, which moves to the VMO.
    Take { node: u64, page: u64, pfn: Pfn },
    /// A new frame of the VMO's own: what the family showed there (a frame to copy, a hole, or nothing: `page_make`).
    Make(Option<Hit>),
}

/// What a plan is for (`Vmos::plan_range`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PlanFor {
    /// A write: a RESERVE page nobody committed is refused (`NotCommitted`).
    Write,
    /// A commit: pages that hold a frame are left alone, and with `skip_swapped` a page out on swap that is the VMO's own is too (a grow-down stack's batch).
    Commit { skip_swapped: bool },
}

/// What a sliced write or commit keeps from one section of the family to the next (VID4, the plan/apply split): the pages planned so far, the climb under way in the next
/// one, the family's shape as the last slice left it, and how many times the plan began again. **The plan changes nothing**: a slice that finds the shape moved throws the
/// plan away and begins again at the first page (counted: `RESTARTS_BEFORE_ONE_HOLD` restarts, and the plan and its apply are one hold, bounded by the family's nodes:
/// OD418's backstop), and a plan whose last slice left the shape as it is is applied at once, in the section where it ended, by `Vmos::write_step` or `commit_step`, which
/// climb nothing and cost a constant for each page. The caller owns this, in its frame: no field of the store.
#[derive(Debug)]
pub struct PlanAt {
    rs: Resume,
    shape: u64,
    pages: alloc::vec::Vec<Planned>,
    /// The write goes through a File (STR4): it may dirty a page of a pager's VMO only if the page is dirty already or granted (checked in the section that applies it).
    trap: bool,
    /// The job whose write this is, as an index plus one (0: none, STR5): it pays for the pages of a pager's VMO that the write makes dirty or makes, and nobody does when there is none.
    actor: u32,
}

impl PlanAt {
    /// A plan that has not begun.
    pub const NEW: PlanAt = PlanAt {
        rs: Resume::NEW,
        shape: 0,
        pages: alloc::vec::Vec::new(),
        trap: false,
        actor: 0,
    };

    /// A plan done in one hold with its apply: the callers that cannot end their section (the host tests' and the kernel's own).
    pub const fn one_hold() -> PlanAt {
        PlanAt {
            rs: Resume::one_hold(),
            shape: 0,
            pages: alloc::vec::Vec::new(),
            trap: false,
            actor: 0,
        }
    }

    /// The write is made by a process of `job` (STR5): it pays for the pages of a pager's VMO that it dirties or makes (the first writer of a page pays, a second pays nothing).
    pub fn set_actor(&mut self, job: JobId) {
        self.actor = job.index().saturating_add(1);
    }

    /// The job that makes the write, if the caller said (`set_actor`).
    fn actor(&self) -> Option<JobId> {
        self.actor.checked_sub(1).map(JobId::from_index)
    }

    /// The write goes through a File of the VMO (STR4): a page of a pager's VMO must be granted for it to go dirty. A write through the server's own object is not trapped.
    pub fn set_trap(&mut self, trap: bool) {
        self.trap = trap;
    }

    /// The times the plan has begun again (a shape that moved).
    pub fn restarts(&self) -> u8 {
        self.rs.restarts()
    }

    /// Does the plan go on in one hold?
    fn holds(&self) -> bool {
        self.rs.holds()
    }

    /// The family's shape is `now`: a plan that left it as another is thrown away (counted). Nothing was changed, so nothing is undone.
    fn sync(&mut self, now: u64) {
        let begun = !self.pages.is_empty() || self.rs.pending();
        if begun && self.shape != now {
            self.pages.clear();
            self.rs = Resume {
                restarts: self.rs.restarts.saturating_add(1),
                ..Resume::NEW
            };
        }
    }
}

/// How many words the bits of a step's plan take: one bit for each page of `RANGE_SPAN`.
const ANC_WORDS: usize = RANGE_SPAN as usize / 64;

/// What the plan of one step of a decommit or shrink of a RESERVE VMO that inherits keeps (VID4, the plan/apply split, `Vmos::range_plan`): the pages the step's charge needs
/// the family's answer for, found a slice at a time, so that the apply (`range_step_planned`) climbs nothing. **One of two sets of bits**, by what the step is: the pages of the
/// window the VMO inherits that show a frame (their own or an ancestor's: `shown`, at most 64), or the pages of the window a shrink has cut (`restore`) that an ancestor shows a
/// frame for (`anc`, at most `RANGE_SPAN`). The caller owns it, in the step's batch, and `clear`s it for the next step.
#[derive(Debug)]
pub struct StepPlan {
    rs: Resume,
    shape: u64,
    /// The cursor the plan is for (`Vmo::busy`'s start): a plan for another cursor is not this step's.
    lo: u64,
    /// The next page to look at, once the plan has begun.
    next: u64,
    began: bool,
    complete: bool,
    shown: u64,
    anc: [u64; ANC_WORDS],
}

/// The plan of a step that needs none (`Vmos::range_needs_plan`).
static NO_PLAN: StepPlan = StepPlan::EMPTY;

/// What a grow-down batch is: the VMO (slot and uid), its first page and its pages.
type GrowKey = (u64, u64, u64, u64);

impl StepPlan {
    /// A plan that has not begun.
    pub const EMPTY: StepPlan = StepPlan {
        rs: Resume::NEW,
        shape: 0,
        lo: 0,
        next: 0,
        began: false,
        complete: false,
        shown: 0,
        anc: [0; ANC_WORDS],
    };

    /// A plan done in one hold at once (the host tests': nothing runs between the slices).
    pub const fn one_hold() -> StepPlan {
        StepPlan {
            rs: Resume::one_hold(),
            ..StepPlan::EMPTY
        }
    }

    /// The plan, empty, for the next step (the restarts too).
    pub fn clear(&mut self) {
        *self = StepPlan::EMPTY;
    }

    /// The times the plan began again (a shape that moved).
    pub fn restarts(&self) -> u8 {
        self.rs.restarts()
    }

    /// Is the plan done?
    pub fn is_complete(&self) -> bool {
        self.complete
    }

    /// How many of the pages `lo .. stop` an ancestor shows a frame for.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: `rest` is below 64, so the mask is at least 1 bit; the count is at most the pages of a span
    fn anc_count(&self, lo: u64, stop: u64) -> u64 {
        let n = stop.saturating_sub(lo).min(RANGE_SPAN);
        let (words, rest) = ((n / 64) as usize, n % 64);
        let mut c: u64 = self
            .anc
            .iter()
            .take(words)
            .map(|w| u64::from(w.count_ones()))
            .sum();
        if rest > 0 {
            let mask = 1u64.checked_shl(rest as u32).map_or(u64::MAX, |b| b - 1);
            c += u64::from((self.anc.get(words).copied().unwrap_or(0) & mask).count_ones());
        }
        c
    }

    /// Does an ancestor show a frame at page `lo + k`?
    fn anc_bit(&self, k: u64) -> bool {
        self.anc
            .get((k / 64) as usize)
            .is_some_and(|w| w >> (k % 64) & 1 == 1)
    }

    fn set(&mut self, windowed: bool, k: u64) {
        if windowed {
            self.shown |= 1u64.checked_shl(k as u32).unwrap_or(0);
        } else if let Some(w) = self.anc.get_mut((k / 64) as usize) {
            *w |= 1u64 << (k % 64);
        }
    }

    /// The family's shape is `now` and the cursor `lo`: a plan begun under another shape, or for another cursor, is thrown away (counted when it was the shape).
    fn sync(&mut self, now: u64, lo: u64) {
        // (a plan under way, or done, for this cursor under this shape goes on)
        if (self.began || self.complete) && self.lo == lo && self.shape == now {
            return;
        }
        let moved = self.began && self.shape != now && self.lo == lo;
        let restarts = self.rs.restarts;
        *self = StepPlan::EMPTY;
        self.lo = lo;
        self.rs.restarts = if moved {
            restarts.saturating_add(1)
        } else {
            restarts
        };
    }
}

/// The units of work the family's climbs and scans have done, in every form (a link climbed, a child of a hidden node looked at; VID4): `chain_all`, `climb_within` (sliced
/// or holding), `climb_base` and the takeover scan; not the debug oracle's own recomputation. What one section costs the family's lock is the difference between this at the
/// section's open and its end (`kcore::vmofam::Gapped::most_in_a_section`, which `kcore/tests/chain_hold_units.rs` pins). Debug builds only (the host tests and the test kernel).
#[cfg(debug_assertions)]
pub static HOLD_UNITS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// Count `n` units of a one-hold climb or scan (a no-op in a release build).
#[inline]
fn hold_units(n: usize) {
    #[cfg(debug_assertions)]
    HOLD_UNITS.fetch_add(n as u64, core::sync::atomic::Ordering::Relaxed);
    #[cfg(not(debug_assertions))]
    let _ = n;
}

/// The walks that finished in one hold of the family's lock after two restarts (VID4, OD418 (3)): `debug_stat` 395. A run that leans on them shows up here.
pub static CHAIN_ONE_HOLDS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// How a child sees its source (`Vmos::child_prepare`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChildMode {
    /// The source and the child each see the source's contents as they were, and each one's later writes are private to it.
    Snapshot,
    /// The child sees the source's pages, including later changes to those it has not written; its writes are private to it.
    Private,
}

/// A region of a space of job `meter` that could write VMO `id` goes away or stops being writable (T384, the code-creation policy): when the job is under
/// `abi::deny::MAKE_EXEC` now, the VMO is marked written, as a mapping made writable under the policy marks it. The mapping may have been made before the bit was set, so
/// the mark was not made at the map. An unmetered space has no job and no policy. A frame of its own (KT13).
#[inline(never)]
fn note_writable_gone(
    (meter, was_writable): (Option<JobId>, bool),
    vmos: &mut Vmos,
    jobs: &mut dyn JobsAt,
    id: u64,
) {
    if was_writable && meter.is_some_and(|job| !jobs.at(|j| j.may_make_exec(job))) {
        vmos.mark_code_written(id);
    }
}

/// A VMO's parent: the node it inherits unwritten pages from, and where its page 0 sits in it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Link {
    /// The parent's id: never 0 (an id's low bits are its slot + 1), so that `Option<Link>` has a niche and a VMO's slot keeps its size (KT13; held by the size assertion on `Vmo` below the region's).
    id: core::num::NonZeroU64,
    offset: u64,
}

impl Link {
    /// The link to node `id`, page 0 of this node at `offset` in it. `None` for id 0, which no node has (an id's low bits are its slot + 1).
    fn new(id: u64, offset: u64) -> Option<Link> {
        Some(Link {
            id: core::num::NonZeroU64::new(id)?,
            offset,
        })
    }
}

/// A VMO borrowed for change (`Vmos::vmo_in`): it derefs to the record, and when it is dropped it bumps the family's shape counter (`SlotTable::shape`) if the
/// node's entries changed (`PageMap::take_changed`), its `parent` (link and offset) or its `inherit` did (VID4, OD418 (3)): everything about a node that a climb up
/// a chain reads and a mutation can change goes through here.
struct VmoMut<'a> {
    v: &'a mut Vmo,
    shape: &'a mut u64,
}

impl Vmo {
    /// Set the node's link (`parent`): **every write to `parent` and `inherit` goes through `set_parent` and `set_inherit`**, which say so (through the node's `PageMap::changed` flag, the one word
    /// the guard looks at), so that the guard (`VmoMut`) counts it when it ends: a climb that passed the node reads both (`child_attach`, `hang_under`, `place_hidden`, a merge, a
    /// shrink and its undo).
    fn set_parent(&mut self, parent: Option<Link>) {
        self.parent = parent;
        self.committed.note_changed();
    }

    /// Set the node's window (`inherit`): see `set_parent`.
    fn set_inherit(&mut self, inherit: u64) {
        self.inherit = inherit;
        self.committed.note_changed();
    }
}

impl core::ops::Deref for VmoMut<'_> {
    type Target = Vmo;
    fn deref(&self) -> &Vmo {
        self.v
    }
}

impl core::ops::DerefMut for VmoMut<'_> {
    fn deref_mut(&mut self) -> &mut Vmo {
        self.v
    }
}

impl Drop for VmoMut<'_> {
    fn drop(&mut self) {
        if self.v.committed.take_changed() {
            *self.shape = self.shape.saturating_add(1);
        }
    }
}

/// Whether a VMO has had a parent, and whether it was made as a child (`Vmo::had_parent`): never goes back to `Root`, and `Child` is never changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lineage {
    /// Never had one.
    Root,
    /// Has had one, and was not made as a child: the source of a SNAPSHOT hangs under the hidden node, and a hidden node under its source's old parent.
    Hung,
    /// Made by `vmo_create_child`, `file_copy` or a clone of a region.
    Child,
}

impl Lineage {
    fn any(self) -> bool {
        self != Lineage::Root
    }
}

/// What backs a VMO.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VmoKind {
    /// Lazily committed anonymous memory.
    Plain,
    /// Device memory (MMIO): fixed frames the frame database does not manage; never freed, never
    /// read or written through the kernel, never charged as pages.
    Device,
    /// RAM committed, zeroed and pinned at creation, whose frames never change for the VMO's life (no decommit, resize, child or pager):
    /// what a device may be given. Made from the ordinary allocator by `create_dma_in` (IOMMU-SPEC 4.7: not promised contiguous, a
    /// device sees it through its domain; the contiguous kind of the old two-argument call went with IOMMU12). Only this kind is ever
    /// mapped for a device (`retain_for_io`, IO4), and no call tells its physical address (IOMMU-SPEC 4.8, D2).
    Dma,
}

/// The most VMO references one unmap step or teardown chunk holds back for its caller (`Gone`).
pub const GONE_MAX: usize = 16;

/// The VMO references of regions an unmap step or a teardown chunk removed, held back until the caller has shot down every hart's
/// translations (T305 B, TLB2): a VMO's last reference frees its frames, and with a lock per family the frame database's lock is let go as a
/// step moves between families, so a release in the step could free a frame another hart still caches a translation to, and have it handed
/// out. Each reference is still held, so its VMO, and so its family, is alive until `release` (a region's key stays a valid key meanwhile).
pub struct Gone {
    items: [(VmoRef, u64); GONE_MAX],
    n: usize,
}

impl Default for Gone {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for Gone {
    /// A `Gone` dropped with references in it would leak them (their VMOs never go): every caller releases it.
    fn drop(&mut self) {
        debug_assert!(self.n == 0, "a Gone dropped with references held back");
    }
}

impl Gone {
    pub const fn new() -> Gone {
        Gone {
            items: [(VmoRef::NONE, 0); GONE_MAX],
            n: 0,
        }
    }

    /// Whether no reference is held back.
    pub fn is_empty(&self) -> bool {
        self.n == 0
    }

    /// Whether another region's reference has no room (a step stops before it).
    pub fn is_full(&self) -> bool {
        self.n >= GONE_MAX
    }

    /// Hold back the reference of a region on `vmo` (its family's key `fam`). The step checked `is_full` before the region it removed.
    fn push(&mut self, vmo: VmoRef, fam: u64) {
        if let Some(slot) = self.items.get_mut(self.n) {
            *slot = (vmo, fam);
            self.n = self.n.saturating_add(1);
        } else {
            debug_assert!(false, "a step stops before Gone is full");
        }
    }

    /// Give every reference held back to its VMO, each in its family's section: **after** the shootdown of the step that removed them.
    pub fn release<M: PhysMem>(&mut self, mem: &mut dyn crate::vmofam::MemAccess<M>) {
        while self.release_one(mem) {}
    }

    /// Give one of them back (`false`: none is left), for a caller that takes each in a section of its own (B1: a VMO's last reference frees its
    /// pages there, `RANGE_STEP` of them at most, and a step holds `GONE_MAX` VMOs).
    pub fn release_one<M: PhysMem>(&mut self, mem: &mut dyn crate::vmofam::MemAccess<M>) -> bool {
        let Some(last) = self.n.checked_sub(1) else {
            return false;
        };
        if let Some(&(vmo, fam)) = self.items.get(last) {
            let s = mem.fam_keyed(vmo, fam);
            let _ = s.vmos.release(s.mm, s.jobs, vmo.id);
        }
        self.n = last;
        true
    }
}

/// Page-table entries a step may look at for each mapping it may clear (T207 PR 3b): a present but empty leaf table costs 512 reads.
pub const SCAN_PER_PTE: u64 = 32;

/// The pages one step of a chunked decommit takes at most.
/// The most pages one step of a chunked decommit or shrink covers, whatever the index holds (2,048 page-table scans and clears at most in part B).
pub const RANGE_SPAN: u64 = 2048;
pub const RANGE_STEP: usize = 64;

/// What one `range_step` did: it took the pages `lo .. next` (`n` frames, in the caller's batch), and `done` when nothing is left.
#[derive(Debug, Clone, Copy)]
pub struct RangeStep {
    pub lo: u64,
    pub next: u64,
    pub n: usize,
    pub done: bool,
    pub err: Option<VmoError>,
}

/// A count of leaves or pages of one VMO, below 2^32 (a VMO has at most 2^26 pages): four bytes instead of eight, so that the VMO's slot, which the table builds in a
/// frame of its own (KT13), stays the size it was when STR18 gave every VMO a content size.
#[derive(Clone, Copy, Default)]
struct Cnt(u32);

impl Cnt {
    fn new(n: u64) -> Cnt {
        // (a count past the field is not reached: a VMO has at most 2^26 pages; saturating, so that the worst a bug could do is a wrong charge, which the ledger's audit shows)
        Cnt(u32::try_from(n).unwrap_or(u32::MAX))
    }
    fn get(self) -> u64 {
        u64::from(self.0)
    }
    fn take(&mut self) -> u64 {
        u64::from(core::mem::take(&mut self.0))
    }
}

/// `Vmo::restore`: a shrink under way's size and `inherit` to go back to, packed in two 32-bit words (`pages` `u32::MAX` for none: a VMO has at most `abi::user::TOP / 4096`,
/// 2^26, pages, so both fit), not an `Option` of a pair, so that a VMO's slot keeps its size with the walker and the file record beside it (KT13, OMM2, STR1: the slot is built
/// in a frame of its own, `SlotTable::push_vacant`, which must stay under the stack-frame bound).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Restore(u32, u32);

impl Restore {
    const NONE: Restore = Restore(u32::MAX, 0);

    fn of(pages: u64, inherit: u64) -> Restore {
        debug_assert!(pages < u64::from(u32::MAX), "a VMO of 2^32 pages");
        Restore(
            u32::try_from(pages).unwrap_or(u32::MAX.saturating_sub(1)),
            u32::try_from(inherit).unwrap_or(u32::MAX.saturating_sub(1)),
        )
    }

    fn get(self) -> Option<(u64, u64)> {
        (self.0 != u32::MAX).then_some((u64::from(self.0), u64::from(self.1)))
    }

    fn take(&mut self) -> Option<(u64, u64)> {
        core::mem::replace(self, Restore::NONE).get()
    }
}

/// What holds a VMO off (`Vmo::holder`), in one record (NR2): either a chunked range call (`range`: the pages `at .. end` are still to go) or the walks over
/// the VMO's mappings (`walk`: bits, each one's comment says what it holds off), never both (`held_off`: each begin refuses a VMO the other holds), and
/// the thread that runs it (`tid`; 0: none to lend to, the idle hart's reclaim pass, which cannot be switched out and ends within `IDLE_STEPS`, or a
/// holder set by nobody in a host test's store). Laid out to take the room `busy`, `walk` and `walker` had (KT13, `record_bytes`).
#[derive(Clone, Copy, Debug)]
struct Holder {
    /// The range call's cursor (the first page still to go) and end, while `range`.
    at: u64,
    end: u64,
    /// The thread that runs the hold. After a walk's last section it stays until that thread has woken the sleepers (`Vmos::clear_walker`).
    tid: crate::sched::Tid,
    /// The walks under way, as bits: `WALK_SUPPLYING`, `WALK_SNAPSHOT`, `WALK_PROTECT`.
    walk: u8,
    /// A chunked decommit, shrink or drop is under way.
    range: bool,
    /// The range call is the kernel's reclaim of clean pages (STR4): the grants of the pages it takes stay (the server's promise is about the page, not its frame).
    reclaim: bool,
    /// Pages a step of the range call took out of a pager's VMO whose charge was a writer's (STR5): they were credited to that writer as they went (`Vmo::unpay`), and the step's
    /// credit to the VMO's own job is that many fewer (`credit_tracked`). At most `RANGE_STEP` a step; 0 between steps.
    elsewhere: u8,
}

impl Holder {
    const NONE: Holder = Holder {
        at: 0,
        end: 0,
        tid: 0,
        walk: 0,
        range: false,
        reclaim: false,
        elsewhere: 0,
    };

    /// Is something holding the VMO off (a call that would race it waits)?
    fn held(&self) -> bool {
        self.range || self.walk != 0
    }

    /// A walk's fence goes up (`bit`), run by thread `tid` (a second walk of the VMO takes the word over in the first's tail).
    fn raise(&mut self, bit: u8, tid: Option<crate::sched::Tid>) {
        self.walk |= bit;
        self.tid = tid.unwrap_or(0);
    }

    /// The range call's cursor and end, if one is under way.
    fn span(&self) -> Option<(u64, u64)> {
        self.range.then_some((self.at, self.end))
    }
}

struct Vmo {
    /// The VMO's uid (OD415, CNT1): a 64-bit number made at creation and never used for another VMO, whatever place (id) this one has. A holder's
    /// `VmoRef` carries it, and every resolution through `MemAccess` compares it, so a holder that outlives its VMO finds it gone.
    uid: u64,
    kind: VmoKind,
    /// The job charged for this VMO's committed pages (it holds one use of it).
    job: JobId,
    pages: u64,
    /// Made with RESERVE (`vmo_create`): nothing was charged at creation, a page is committed (and charged) by `vmo_commit`, and a touch of a page that is not
    /// committed is a fault that ends the process (OD192 point 3).
    reserve: bool,
    /// The pages of this node charged to its `job` (and so counted in the machine's committed pages, OD192): the whole size of an ordinary VMO or child, one
    /// for each page `vmo_commit` committed in a RESERVE one, one for each page a pager supplied in a pager's. A fault on a page the charge covers always finds
    /// its frame. A hidden node has none (its pages are the source's).
    charge: u64,
    /// The index leaves charged to the job ahead of any page (`KernelBytes`, `LEAF_BYTES` each): at least this many are charged however many the index holds
    /// (`Vmo::leaves_charged`), so that creating a page of a node whose pages are all paid for never needs a charge of its own.
    leaf_floor: Cnt,
    /// A SNAPSHOT child not yet attached: the index leaves already charged for the hidden node its attach will make (the attach cannot fail).
    hidden_floor_paid: Cnt,
    /// The same child's charge for the frames the hidden node will hold: the frames of the source it takes over (a hidden node is charged one page for each frame it
    /// holds, `Vmo::charge`, since a frame can outlive every page that was charged for it once the children that saw it have written their own).
    hidden_frames_paid: Cnt,
    /// Holders of the VMO: its creator (the object a handle names, or the kernel for its own) and every region that maps it (L15). The VMO is
    /// freed when the last is gone.
    refs: u32,
    /// Committed pages by index: the frame, on which the VMO holds one reference.
    committed: PageMap,
    /// Made with the RESIZABLE flag: `set_size` may change `pages` (MM6).
    resizable: bool,
    /// The node this one inherits from (MM8): a page it has not committed itself is found there, window `offset`.
    parent: Option<Link>,
    /// Nodes that have this one as their parent (a hidden node has two or more: with one left it is merged into it), in order of **place** (VID3, `kids`).
    children: crate::kids::Kids,
    /// This node's seat among its parent's children (the key of `Vmo::children` there): its uid when it was attached, the seat of the source for the hidden node a
    /// SNAPSHOT puts over it, and a hidden node's seat for the child a merge moves up into its place. A seat belongs to a position in the family, not to a node, so
    /// a walk's cursor stays right when a node is put over another or merged away (`kids`). Meaningless while `parent` is `None`.
    place: u64,
    /// Pages `0 .. inherit` that this node has not committed are found in the parent; the rest read as zeros (a child that was shrunk and
    /// grown again, or decommitted past what its parent shows).
    inherit: u64,
    /// Made by a SNAPSHOT: holds the source's pages for the source and the child, has no handle and is never mapped or written.
    hidden: bool,
    /// The VMO has had a parent (it may hold translations of the shared zero frame even after a merge made it a root), and whether it was made as a child (STR21, the VMO topic's CHILD). One byte, as the slot has no room for a second (KT13).
    had_parent: Lineage,
    /// Made by `pager_create_vmo` (MM9): the pager, the key its requests carry and the pager's object (OMM1: a wait finds the pager's lock by it, with
    /// no table from number to object). A page nobody has supplied is not zero: it is asked for. Packed (`PagerTag`): the record keeps its size (KT13).
    pager: Option<PagerTag>,
    /// Some node above this one has a pager (VID4, OD418 (2); STR23): set when the link is made, and never changes, so `pager_in_chain` is one read, not a climb. **A node takes its
    /// parent's pager and its parent's own bit**: a PRIVATE child (`child_attach`: the source's pager, or the source's own bit), a SNAPSHOT's child (the source has no pager, a SNAPSHOT
    /// of a pager's own VMO being refused, so the source's own bit), and **the hidden node a SNAPSHOT puts over its source** (`place_hidden`: it takes the source's place under the
    /// source's parent, so the source's bit). A merge takes out a node whose bit is its child's already. `audit_families` holds every node's bit to its parent's.
    pager_above: bool,
    /// The regions that map this VMO (T207 ML1): (the address space's owner id, the region's base) to what the region maps. Kept by `AddressSpace`
    /// under its own lock and the VMO store's, so a holder of either sees its side stable. `refs` counts one reference for each entry.
    maps: crate::fmap::FMap<(u64, u64), MapRef>,
    /// What holds the VMO off right now (NR2, OD419), **one holder at a time**: a chunked `decommit`, shrink or memory-pressure drop (`Holder::range`), or the
    /// walks over its mappings (`Holder::walk`, T335 slice C), and the thread that runs it, which a call or a fault it holds off lends its priority to
    /// (OD284). Read and written under the family's lock only. A call refused for it waits for its end and is made again (`held_refused`, `user::fence`).
    holder: Holder,
    /// How many holds on the VMO have ended (wrapping, NR2): the holder's end bumps it in the hold that lets go, and a call it refused joins the wait only
    /// if it has not moved since the refusal (`PagerNeed::page`). Per VMO: a walk ending elsewhere wakes and writes nothing here.
    ended: u32,
    /// A shrink under way: the size and `inherit` to go back to when it stops short (`range_end(id, false)`), so that no tail stays reachable but unmapped-from.
    restore: Restore,
    /// A child made from a handle without WRITE (OD213 (9), T307): it is never written, committed, decommitted or resized, so it was charged
    /// nothing for its size (only its record, as kernel bytes, with its handle's object). Its `charge` is the frames it holds (none, until a
    /// hidden node it hangs under is merged into it: those frames bring their pages with them), as a hidden node's is.
    read_only: bool,
    /// A pager's VMO that has had a page go dirty and has not been asked about since (T317): the pager was told (a request of kind WRITEBACK is due
    /// or sent) and will query; a page that goes dirty later is not announced again until it has (`Vmos::dirty_query`).
    told: bool,
    /// The notice for `told` is owed to the pager's channel (`Vmos::take_notice`).
    notice_due: bool,
    /// A decommit of a pager's VMO left pages in place because they were dirty or in transit (T317): the call ends `BAD_STATE`, the pages that were
    /// clean having gone (NT's `CcPurgeCacheSection` does the same: a purge does not drop what has not been written, and says so).
    kept: bool,
    /// Made with LARGE (T318): committed whole in 2 MiB blocks of contiguous frames at creation, mapped by block leaves where it can be, never
    /// resized, decommitted, copied, reclaimed or swapped (a reclaimer skips it by this flag).
    large: bool,
    /// How many swap areas use this VMO as their window (T324): its pages are pinned for the areas' lives, so it is never shrunk (the pinned frames would
    /// belong to no index).
    swap_windows: u32,
    /// How many of the VMO's live mappings are executable (T384): kept with its list of mappings (`maps_insert`, `maps_remove`, `maps_set_perms`, `maps_shift`), so that
    /// the code-creation policy asks "is it executable anywhere" in constant time (`Vmos::claim_code_write`). Saturating: a count the list could not hold.
    exec_maps: u32,
    /// How many of the VMO's live mappings are writable (T384), kept as `exec_maps` is: the policy asks "is it writable anywhere" in constant time.
    write_maps: u32,
    /// Written under the code-creation policy (T384, `abi::deny::MAKE_EXEC`): a job under the policy mapped it writable, raised a mapping of it to writable, or wrote it
    /// with `vmo_write` (`Vmos::claim_code_write`). Set once and cleared by nothing, not by an unmap, a protect or the end of the mapping: a job under the policy never
    /// maps it executable (`Vmos::code_written`).
    code_written: bool,
    /// Some VMO below this one (a child, or a node over which one hangs) was made executable under the code-creation policy (T384): it shows this VMO's pages that it has not
    /// written itself, so a write here would change what it runs. Set once, on every ancestor within `mapwalk::WALK_BUDGET` links, by `Vmos::note_exec_view` (an executable mapping, a raise or a clone of a VMO below it, in any job), and cleared by
    /// nothing; `Vmos::claim_code_write` is refused while it is set.
    exec_view: bool,
    /// A shallow SNAPSHOT's pending copy (VID5, `Pend`): `Source` for the source (a reference of the walk's is held on it, and a write to it is held off until the copy is made),
    /// `Child` for the child whose staged frames are not filled yet. Set when the child is attached under the source's hidden parent with frames staged, cleared by
    /// `snapshot_unfence`; one byte, in the padding beside `walk` (a VMO's slot keeps its size, KT13).
    pend: Pend,
    /// The display name (OF6, NM1: **for display only**): set by `object_set_name`, shown by the NAME topic and the kernel's dumps, never compared or decided by. `None`
    /// is the empty name, which every VMO starts with: a name is a heap cell of its own (32 bytes) made by the first `set_name`, so that a VMO's slot, which a family
    /// of one VMO holds in a chunk of its own and which the table builds in a frame of its own (KT13), stays the size it was.
    name: Option<crate::fbox::FBox<crate::name::DisplayName>>,
    /// A file VMO's content size, its time of change and its append hold (STR1, `file.rs`): made the first time a content size is set; `None` is a VMO with none, which
    /// behaves as before. A heap cell the VMO's record pays for (`job::VMO_RECORD_BYTES`), so the slot keeps its size.
    file: Option<crate::fbox::FBox<FileRec>>,
    /// The VMO's **content size** in bytes (STR18, U1): every VMO has one from its creation, the byte count it was made with (not rounded), at most `pages * PAGE_SIZE` (ST1). Changes only in a
    /// section of the family that also holds the bytes it covers (`move_content`, `cut_content`).
    content: u64,
    /// When the content last changed, on the monotonic clock in nanoseconds (the creation time at first, for a VMO made with a time: `create_born`, `child_born`, a FILE pager's; 0 until the first change for the kinds made
    /// without one: LARGE, DMA, physical, a hidden node).
    modified_ns: u64,
    /// Bumped at every change of `content` (wrapping): a call's cursor over a gap is for one value of it, so a shrink and a regrowth to the same size between two sections throws the cursor away
    /// (`FileAt::gap_for`). A `u32`, where the ticket said a `u64` (the slot's size, KT13): a stale cursor matches only after exactly 2^32 changes of the content between two sections of one call, which
    /// the call's own budget (a gap is cleared in sections of at most `RANGE_STEP` pages) makes unreachable in practice.
    content_gen: u32,
    /// What kind of file this VMO is, bits of one byte (the slot keeps its size, KT13). A pager's own VMO (`pager`) is a file VMO (STR22): the size is `TOP`, the end of content bounds faults and
    /// supplies (`file_end`, ST6), and `vmo_set_size` is refused. `FB_FILED` (STR24): **a File has been made from this VMO** (`file_create`): set once, by `Vmos::file_mark` in the call that counts the File, and
    /// cleared by nothing, not by the File's end, so a VMO a File was ever made from is a file's VMO for the rest of its life, with or without a maker. It says the content size bounds what a File shows (`file_end`,
    /// `found_past_end`) and that a cut of the content size drops the pages past it (`set_content_size_step`). `FB_NOTED`: the one test of a climb's hop (`hop_entry`): the node has a pager or is a file's VMO
    /// (a pager's node, or `FB_FILED`), kept with both (`create_pager_in`, `file_mark`) so that a fault on memory that is no file's pays the one test the climb already made for a pager, and no other: the first
    /// such node on the way is the one a page nobody has is asked of and the one the end of a file is judged by.
    fbits: u8,
    /// The file VMO whose `outside` counts this VMO (STR7, T390): a PRIVATE child made from a File of it (`Vmos::child_outside`), from its attach until its last reference goes, and a
    /// SNAPSHOT of a counted VMO (`child_attach`: it shows the file's pages through the hidden node the SNAPSHOT put over the copy). The copy **names** the file and does not find it
    /// through its parent, which a SNAPSHOT makes a hidden node with no file record. The file cannot go while the copy is there (the chain of links holds a reference on each node
    /// above it, and a merge keeps the link to the file), so its id is never another VMO's. `None`: not counted. Its niche keeps the slot's size.
    out_file: Option<core::num::NonZeroU64>,
    /// With `out_file`: the handle the copy was made from had EXECUTE, so the file's `exec_out` counts it too (it can run the file's bytes through a mapping of it, which is no view's region).
    out_exec: bool,
}

/// `Vmo::fbits`: a File has been made from the VMO (STR24).
const FB_FILED: u8 = 1;
/// `Vmo::fbits`: the VMO has a pager or a File has been made from it: the climb notes the first such node.
const FB_NOTED: u8 = 2;
/// A private copy of a File (`file_copy`), or a SNAPSHOT of one (STR24): a node whose mappings were made through a File, whether or not the copy is counted in its file (a copy of a copy is not).
const FB_COPY: u8 = 4;

/// `Vmo::walk`: the source of a `pager_supply` under way (T305 B): its pages are holes between the supply's phases, which run in two families'
/// sections with the family's lock let go between them, so a `commit` is refused (`Busy`) until `supply_end`; and since T335 slice C the walk that
/// takes its pages out of every space runs before the frames move, so from `supply_hold` on a fault on it is `FaultError::Fenced` (no page is mapped
/// again before its frame moves).
const WALK_SUPPLYING: u8 = 1;
/// `Vmo::walk`: a SNAPSHOT of this VMO (or the child it made) is walking the source's mappings a space at a time to take their write permission away
/// (T335 slice C, the SNAPSHOT fence): until the walk's last section a **write** that would give the VMO a page of its own (a copy, a takeover, a fresh
/// page) takes no frame and answers `FaultError::Fenced` (the faulting instruction or the call is tried again); reads are not held. Set on the source
/// and the child in the hold that attaches the child (`snapshot_fence`), cleared by `snapshot_unfence`.
const WALK_SNAPSHOT: u8 = 2;
/// `Vmo::walk`: a `pager_writeback_begin` of this pager's VMO is walking its mappings to take their write permission away (T335 slice C), until
/// `protect_end`. Faults are not held.
const WALK_PROTECT: u8 = 4;

/// The most pages of its own a SNAPSHOT's source may have inside the window for the child to be given copies of them and hang beside the source, with no hidden
/// node made (VID5, OD418 (4)): a bound on one call's work (a 64 KiB copy, in the walk's last section).
pub const SHALLOW_COPY_PAGES: u64 = 16;

/// `Vmo::pend`: what a shallow SNAPSHOT (VID5) still owes (see `Vmos::child_stage` and `Vmos::snapshot_unfence`). Never both: a VMO is the source or the child of the one
/// SNAPSHOT that fences it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pend {
    None,
    /// The source: the frames of its own pages in the window are to be copied into the child at the fence's end, so a write to it is held off (`Vmos::fenced`) until
    /// then, and the walk holds a reference on it (the copy needs its frames, which a close of its last handle meanwhile would free).
    Source,
    /// The child: the frames of its index are staged for the copies and hold nothing yet, so an access to a page it holds is held off (`Vmos::fenced`).
    Child,
}

/// The source's own entries in a SNAPSHOT's window, when the shallow plan applies (`Vmos::copy_window`): the pages (at most `SHALLOW_COPY_PAGES`), which of
/// them hold a frame (the rest are holes), and the link the child gets under the source's hidden parent.
#[derive(Clone, Copy, Debug)]
struct CopyWindow {
    n: usize,
    page: [u64; SHALLOW_COPY_PAGES as usize],
    /// Bit `i`: entry `i` is a frame (else a hole).
    frame: u16,
    link: Link,
}

impl CopyWindow {
    /// Nothing in it yet: `Vmos::copy_window` fills it in.
    const EMPTY: CopyWindow = CopyWindow {
        n: 0,
        page: [0; SHALLOW_COPY_PAGES as usize],
        frame: 0,
        link: Link {
            id: core::num::NonZeroU64::MIN,
            offset: 0,
        },
    };
}

impl Vmo {
    /// Is the index of this VMO charged to its job (T249)? A device VMO is the kernel's own and never is.
    fn index_charged(&self) -> bool {
        self.kind != VmoKind::Device
    }

    /// Is the node's charge the pages committed in it (a RESERVE VMO's, a pager's) and not its whole size?
    fn tracked(&self) -> bool {
        self.reserve || self.pager.is_some()
    }

    /// The index leaves charged to the job now: what the index holds, and never fewer than the floor paid at the call that made the node.
    /// A shrink that stopped short goes back to `(pages, inherit)`; the pages its steps already took (`progress`, the cursor, is past the new size) read as zeros, so the content is
    /// cut where they began (STR1). A frame of its own (KT13).
    #[inline(never)]
    fn roll_back_shrink(&mut self, progress: u64) {
        let Some((pages, inherit)) = self.restore.take() else {
            return;
        };
        if progress > self.pages {
            self.cut_content();
        }
        self.pages = pages;
        self.set_inherit(inherit);
    }

    /// STR16: the pages of `at .. to` (at most a leaf's width) that `mask` names (bit `i` is page `at + i`) were just written back: the pager holds them whole now. Moves the watermark, and marks
    /// the pages it does not reach (`Vmos::writeback_done`). A frame of its own (KT13).
    #[inline(never)]
    fn pager_holds_more(&mut self, at: u64, to: u64, mask: u64) {
        let last = self.file_end();
        let keep = self.keep();
        let held = self.file.as_deref().map_or(0, |f| f.held);
        // (a page cut or zeroed in part while it was in transit keeps the mark it got then: the pager's copy is whole only up to its `z`, and is no rise over it)
        let whole = |m: &PageMap, p: u64| {
            p.checked_sub(at)
                .is_some_and(|i| i < 64 && mask >> i & 1 != 0 && m.mark(p).is_none())
                || m.held_whole(p)
        };
        let mut p = held / PAGE_SIZE;
        // (the page at the watermark was cut or zeroed in part while it was in transit: the pager holds its bytes below its `z` (the frame was whole there when it was copied), and the
        // watermark rises that far, no further)
        if p >= at
            && p < to
            && p < last
            && p.checked_sub(at)
                .is_some_and(|i| i < 64 && mask >> i & 1 != 0)
        {
            if let Some(z) = self
                .committed
                .mark(p)
                .filter(|z| *z < crate::pagemap::Z_WHOLE)
            {
                if let Some(f) = self.file.as_deref_mut() {
                    f.held = f
                        .held
                        .max(p.saturating_mul(PAGE_SIZE).saturating_add(u64::from(z)));
                }
            }
        }
        // (the page at the watermark is the pager's now, whole: the run begins there)
        if p >= at && p < to && p < last && whole(&self.committed, p) {
            while p < to && p < last && whole(&self.committed, p) {
                self.committed.pass_whole(p, keep);
                p = p.saturating_add(1);
            }
            if let Some(f) = self.file.as_deref_mut() {
                f.held = f.held.max(p.saturating_mul(PAGE_SIZE));
            }
        }
        // (every cleaned page the rise did not reach is an island: the pager holds it, and not what is below it)
        let held = self.file.as_deref().map_or(0, |f| f.held);
        let mut m = mask;
        while m != 0 {
            let page = at.saturating_add(u64::from(m.trailing_zeros()));
            m &= m.saturating_sub(1);
            if page < last
                && page.saturating_mul(PAGE_SIZE) >= held
                && self.committed.mark(page).is_none()
            {
                self.committed.set_mark(page, crate::pagemap::Z_WHOLE);
            }
        }
    }

    /// The page where the file ends: the first page that holds no content (STR3). A VMO with no `FileRec` ends where it does, at `pages`. A file VMO a pager made (`FILE`) has
    /// the largest size, and a touch at or past this page is no page of the pager's. The one helper every comparison of a pager VMO's pages with its end goes through.
    fn file_end(&self) -> u64 {
        if self.has_pager() || self.fbits & FB_FILED != 0 {
            self.content.div_ceil(PAGE_SIZE).min(self.pages)
        } else {
            self.pages
        }
    }

    /// Is this a VMO a pager made (`pager_create_vmo`, STR22: every one is a file): the pager is asked for nothing at or past `file_end`, the size is the largest for the VMO's whole life, and a page
    /// goes dirty only with a grant. The one test for "a pager's own VMO" (not one with a pager above it, `pager_above`).
    fn has_pager(&self) -> bool {
        self.pager.is_some()
    }

    /// The VMO's seals (DSC4): `abi::vmo_seals` bits, kept in the high nibble of `fbits` (the slot has no byte to spare, KT13).
    fn seals(&self) -> u64 {
        u64::from(self.fbits >> 4)
    }

    /// Add the seals `bits` (`abi::vmo_seals`, at most the four known).
    fn add_seals(&mut self, bits: u64) {
        self.fbits |= ((bits & abi::vmo_seals::ALL) as u8) << 4;
    }

    /// STR16: is `page` of this file VMO a page **the kernel zero-fills**: the slot holds nothing (no frame, hole, swap slot or owed page) and the page starts at or above the watermark `held`, so
    /// the pager holds none of its bytes? The pager is asked nothing for such a page and a supply of it is not taken. `false` for a VMO that is not a file a pager made. One comparison and the slot
    /// the climb read.
    fn zero_filled(&self, page: u64) -> bool {
        let Some(f) = self.file.as_deref().filter(|_| self.has_pager()) else {
            return false;
        };
        page.saturating_mul(PAGE_SIZE) >= f.held
            && matches!(self.committed.entry(page), Entry::None)
    }

    /// The byte of `page` from which a supply of it is zeroed (STR16), and whether its frame is marked: the pager's `z` of an owed page, and the watermark's byte when the page holds it. 4096 for
    /// a page the pager holds whole.
    fn supply_zero_from(&self, page: u64) -> (u64, Option<u16>) {
        let held = self.file.as_deref().map_or(0, |f| f.held);
        let z = self.committed.owed(page);
        let mut from = z.map_or(PAGE_SIZE, u64::from);
        if page == held / PAGE_SIZE && !held.is_multiple_of(PAGE_SIZE) {
            from = from.min(held % PAGE_SIZE);
        }
        (from, z)
    }

    /// Move the content size to `content` at time `now` (the one place the length of a file changes: a write that grows it, `vmo_set_content_size`, a cut). **A file VMO a pager made
    /// answers a lookup by its content size** (`file_end`), so the change is counted by the family's shape like an entry put: a plan or a climb made before it is thrown away.
    fn move_content(&mut self, content: u64, now: u64) {
        // (STR24: the length of a file a File was made from is judged by lookups too)
        let pager = self.has_pager() || self.fbits & FB_FILED != 0;
        let old = self.content;
        if let Some(f) = self.file.as_deref_mut() {
            // (STR16: the bytes between the old end and the new, and those past a cut, are the kernel's zeros whatever the pager's copy shows: the watermark falls to the smaller of the two
            // ends, in the section that moves the length, so no touch can see one without the other, ST1)
            if content != old {
                f.held = f.held.min(old.min(content));
            }
        }
        self.content = content;
        self.content_gen = self.content_gen.wrapping_add(1);
        self.modified_ns = now;
        if pager {
            self.committed.note_changed();
        }
    }

    /// The content size is cut to the VMO's size (STR1: a shrink that ran to its end).
    #[inline(never)]
    fn cut_content(&mut self) {
        let size = self.pages.saturating_mul(PAGE_SIZE);
        if self.content > size {
            self.content = size;
            self.content_gen = self.content_gen.wrapping_add(1);
        }
    }

    fn leaves_charged(&self) -> u64 {
        (self.committed.leaf_count() as u64).max(self.leaf_floor.get())
    }

    /// The heap's bytes of this node's index that its job paid for ahead and no page has built yet (OD228): the leaves below its floor that it
    /// does not hold (and those its attach will give a hidden node, `hidden_floor_paid`), at `PROMISE_LEAF_BYTES` each, and the map's first
    /// blocks: all of them while it holds no leaf, the spare chunk while it holds one (its second leaf takes it; OD229 review). A touch builds
    /// them with no charge, so the commit keeps the heap's frames for them (`Jobs::charge_heap_grant`).
    fn promised_bytes(&self) -> u64 {
        self.promise_for(self.leaf_floor.get(), self.committed.leaf_count() as u64)
    }

    /// What `promised_bytes` would be with a floor of `floor` leaves and `held` leaves in the index (a shrink's, ahead: OD230).
    fn promise_for(&self, floor: u64, held: u64) -> u64 {
        if !self.index_charged() {
            return 0;
        }
        let leaves = floor
            .saturating_sub(held)
            .saturating_add(self.hidden_floor_paid.get());
        if leaves == 0 {
            return 0;
        }
        let map = match held {
            0 => crate::pagemap::PROMISE_MAP_BYTES,
            1 => crate::pagemap::PROMISE_MAP_SPARE_BYTES,
            _ => 0,
        };
        leaves
            .saturating_mul(crate::pagemap::PROMISE_LEAF_BYTES)
            .saturating_add(map)
    }

    /// What a shrink to `new` pages that runs to its end makes the VMO promise more than now (OD230): it sheds the leaves past the new end,
    /// built ones among them, and its floor is cut to the new size. A leaf the new end cuts, with no entry below the end, may be emptied by
    /// the steps and freed, when the VMO then holds more leaves than its floor: the larger of the two promises counts, at most a leaf more
    /// than the shrink needs. In a frame of its own (KT13).
    #[inline(never)]
    fn shrink_rise(&self, new: u64) -> u64 {
        let leaves = new.div_ceil(crate::pagemap::CHUNK);
        let floor_for = |held: u64| {
            if self.tracked() {
                self.leaf_floor.get().min(leaves.max(held))
            } else {
                leaves
            }
        };
        let held = self.committed.leaves_below(leaves) as u64;
        let cut = new / crate::pagemap::CHUNK;
        let may_go = !new.is_multiple_of(crate::pagemap::CHUNK)
            && self.committed.leaves_below(cut.saturating_add(1))
                > self.committed.leaves_below(cut)
            && self
                .committed
                .next_entry_at_or_after(cut.saturating_mul(crate::pagemap::CHUNK))
                .is_none_or(|(page, _)| page >= new);
        let mut after = self.promise_for(floor_for(held), held);
        if may_go {
            let fewer = held.saturating_sub(1);
            after = after.max(self.promise_for(floor_for(fewer), fewer));
        }
        after.saturating_sub(self.promised_bytes())
    }

    /// Give back up to `gave` pages of the charge of a node whose charge follows its committed pages (a RESERVE VMO's, a pager's).
    fn credit_tracked(&mut self, jobs: &mut dyn JobsAt, gave: u64) {
        let gave = gave.min(self.charge);
        self.charge = self.charge.saturating_sub(gave);
        // (STR5: the pages of a pager's VMO that a writer paid for were credited to the writer as they went; the charge counts them all, the VMO's own job gets back the rest)
        let elsewhere = u64::from(core::mem::take(&mut self.holder.elsewhere)).min(gave);
        jobs.ledger()
            .credit(self.job, Resource::Pages, gave.saturating_sub(elsewhere));
    }

    /// Record `raw` (a frame, or `None` for a hole) at `page`. A new leaf is charged to the VMO's job first unless the floor already paid for it
    /// (`Quota` when the job refuses, `NoMemory` when the memory is not there; nothing changed); the charge goes back if the insert fails.
    fn put(
        &mut self,
        jobs: &mut dyn JobsAt,
        page: u64,
        raw: Option<Pfn>,
    ) -> Result<(), abi::status::Status> {
        self.put_entry(jobs, page, raw.map_or(Entry::Hole, Entry::Frame))
    }

    /// `put` for any entry: a frame, a hole or (T323) a swap slot, which a merge moves with its page (a slot is a page's only copy).
    fn put_entry(
        &mut self,
        jobs: &mut dyn JobsAt,
        page: u64,
        entry: Entry,
    ) -> Result<(), abi::status::Status> {
        let new_leaf = self.index_charged() && !self.committed.has_leaf(page);
        let charge = new_leaf && self.committed.leaf_count() as u64 >= self.leaf_floor.get();
        if charge {
            jobs.ledger()
                .charge(self.job, Resource::KernelBytes, crate::pagemap::LEAF_BYTES)
                .map_err(|e| e.status())?;
        }
        let insert = |m: &mut PageMap| match entry {
            Entry::Frame(pfn) => m.insert(page, pfn),
            Entry::Swap(slot) => m.insert_swap(page, slot),
            _ => m.insert_hole(page),
        };
        // (a leaf below the floor was paid for when the node was made: the heap's frames for it are the promise's, OD228)
        let r = if new_leaf && !charge {
            let first = self.committed.leaf_count() == 0;
            // (the ledger's holder marks the build: the kernel's section marks its hart, T311)
            let mut r = Ok(());
            let committed = &mut self.committed;
            jobs.promised_build(&mut || r = insert(committed));
            if r.is_ok() {
                crate::pagemap::note_promised_built(first);
            }
            r
        } else {
            insert(&mut self.committed)
        };
        if r.is_err() && charge {
            jobs.ledger()
                .credit(self.job, Resource::KernelBytes, crate::pagemap::LEAF_BYTES);
        }
        r
    }

    /// `put` of frame `pfn` marked `PAGER_HAS` with `z` (STR16): a supply into an owed page. The slot is the page's already, so no leaf is made.
    fn put_marked(
        &mut self,
        jobs: &mut dyn JobsAt,
        page: u64,
        pfn: Pfn,
        z: u16,
    ) -> Result<(), abi::status::Status> {
        // (the owed slot has its leaf, charged when the page first came: nothing is charged or promised here)
        debug_assert!(self.committed.has_leaf(page));
        let _ = jobs;
        self.committed.insert_marked(page, pfn, z)
    }

    /// Credit the leaves a removal freed (`before` was `leaf_count()` ahead of it). Every removal from the index goes through a helper that does this
    /// (or credits by the difference itself): the charge is exactly `leaf_count() * LEAF_BYTES`.
    fn credit_leaves(&mut self, jobs: &mut dyn JobsAt, before: usize) {
        if self.committed.leaf_count() < before {
            // (a leaf went: the room its map's vectors kept goes too, T254)
            self.committed.trim();
        }
        // (the floor stays charged: only leaves above it go back)
        let freed = (before as u64)
            .max(self.leaf_floor.get())
            .saturating_sub((self.committed.leaf_count() as u64).max(self.leaf_floor.get()));
        if freed > 0 && self.index_charged() {
            jobs.ledger().credit(
                self.job,
                Resource::KernelBytes,
                freed.saturating_mul(crate::pagemap::LEAF_BYTES),
            );
        }
    }

    /// The leaves a removal keeps when it empties them (OD229): as many as the floor, which the job paid for ahead and a touch builds from
    /// the promise (the promise counts leaves, `promised_bytes`, so the keep does too). A built leaf of the floor stays until a shrink's end or
    /// the VMO's, so the promise never rises again for a leaf it built (what a decommit gives back is the pages, not the index), and the heap's
    /// frames for it are never needed twice.
    fn keep(&self) -> u64 {
        if self.index_charged() {
            self.leaf_floor.get()
        } else {
            0
        }
    }

    /// Remove whatever the index holds at `page` (a frame or a hole).
    fn clear_page(&mut self, jobs: &mut dyn JobsAt, page: u64) -> Entry {
        let before = self.committed.leaf_count();
        let e = self
            .committed
            .clear_keeping(page, self.keep(), self.holder.reclaim);
        self.credit_leaves(jobs, before);
        e
    }

    /// A decommit takes the page at `page` (T324): if an ordinary VMO's page is in transit to swap, the write-out is over (the page is clean, and the write that
    /// may be in flight is given up when it is answered). Returns how many of the frame's pins are the write-out's (the one `swap::out_begin` takes, held until
    /// the page is staged): the decommit takes a page that only that pin holds, and the pin's release frees the frame then.
    fn end_swap_transit(&mut self, page: u64) -> u32 {
        if self.pager.is_none() && self.committed.cancel_transit(page) {
            1
        } else {
            0
        }
    }

    /// A step of `Vmos::range_step` inside the window the VMO inherits: pages `at ..` (up to `stop` and `out.len()` of them) become explicit holes,
    /// and the frames they held go to `out`. (Where it stopped, how many frames, and `NoMemory` if a hole found no leaf.) A frame of its own (KT13).
    #[inline(never)]
    fn hole_step(
        &mut self,
        jobs: &mut dyn JobsAt,
        mut at: u64,
        stop: u64,
        out: &mut [Pfn],
        pinned: Option<&dyn Fn(Pfn, u32) -> bool>,
    ) -> (u64, usize, Option<VmoError>, u64) {
        let (lo, mut kept) = (at, 0u64);
        let stop = stop.min(at.saturating_add(out.len() as u64));
        let mut n = 0usize;
        while at < stop {
            // (T323: a decommit does not take a page whose frame is pinned: the page stays where it is, its mappings go and come back at the next touch)
            let own = self.end_swap_transit(at);
            if pinned.is_some_and(|p| self.committed.get(at).is_some_and(|f| p(f, own))) {
                self.kept = true;
                // (the page is still committed: the step's credit must not count it, so its bit goes in the mask the caller clears from what was shown)
                kept |= 1u64.checked_shl(at.saturating_sub(lo) as u32).unwrap_or(0);
                at = at.saturating_add(1);
                continue;
            }
            if self.committed.entry(at) == Entry::None {
                if let Err(e) = self.put(jobs, at, None) {
                    return (at, n, Some(VmoError::from_status(e)), kept);
                }
            }

            // (T324: a page out on swap goes with its slot, which goes back to its area)
            if let Some(slot) = self.committed.swap_slot(at) {
                jobs.machine().swap().free(slot);
            }
            if let Some(pfn) = self.committed.make_hole(at) {
                if let Some(slot) = out.get_mut(n) {
                    *slot = pfn;
                    n = n.saturating_add(1);
                }
            }
            at = at.saturating_add(1);
        }
        (at, n, None, kept)
    }

    /// A step of `Vmos::range_step` outside the window the VMO inherits: the entries from `at` on (up to `end`, `RANGE_SPAN` pages and
    /// `out.len()` entries) leave the index, and their frames go to `out`. (Where it stopped, and how many frames.) A frame of its own (KT13).
    #[inline(never)]
    fn clear_step(
        &mut self,
        jobs: &mut dyn JobsAt,
        at: u64,
        end: u64,
        out: &mut [Pfn],
        keep_unclean: bool,
        pinned: Option<&dyn Fn(Pfn, u32) -> bool>,
    ) -> (u64, usize, u64) {
        let first = at;
        let r = self.clear_span(jobs, at, end, out, keep_unclean, pinned);
        // (STR4: a decommit or a cut takes the grants of the pages it covered, those of pages the VMO holds nothing for too)
        if self.has_pager() && !self.holder.reclaim {
            let (stop, _, _) = r;
            let before = self.committed.leaf_count();
            let keep = self.keep();
            self.committed.revoke(first, stop, keep);
            self.credit_leaves(jobs, before);
        }
        r
    }

    /// The part of `clear_step` that takes the entries. A frame of its own (KT13).
    #[inline(never)]
    fn clear_span(
        &mut self,
        jobs: &mut dyn JobsAt,
        at: u64,
        end: u64,
        out: &mut [Pfn],
        keep_unclean: bool,
        pinned: Option<&dyn Fn(Pfn, u32) -> bool>,
    ) -> (u64, usize, u64) {
        let mut run = payer::DirtyRun::new();
        let r = self.clear_span_run(jobs, (at, end), (out, keep_unclean, pinned), &mut run);
        // (STR6: the count of the writers' pages the step took, once its credits are made)
        run.settle(jobs.ledger());
        r
    }

    /// STR16: a decommit or a reclaim of `page` of a file VMO a pager made, its payer and pin already dealt with: a marked clean frame (the pager holds its bytes above the watermark) leaves the page
    /// **owed**, in place: the frame goes into `out[*n]` for the caller to free, the pager is asked for the page again and the kernel zeroes the supply from `z`; the leaf stays. `false`: not marked
    /// (a page above the watermark with no mark, or one below it), the caller clears it. A frame of its own (KT13).
    #[inline(never)]
    fn leave_owed(&mut self, page: u64, out: &mut [Pfn], n: &mut usize) -> bool {
        let Some(pfn) = self.committed.frame_to_owed(page, self.holder.reclaim) else {
            return false;
        };
        if let Some(slot) = out.get_mut(*n) {
            *slot = pfn;
            *n = n.saturating_add(1);
        }
        true
    }

    /// STR16: is `page` of a file VMO a pager made an owed page (the pager holds it, and the kernel has no frame): a decommit or a reclaim passes it by.
    fn owed_page(&self, page: u64) -> bool {
        self.has_pager() && self.committed.owed(page).is_some()
    }

    /// `clear_span_run`'s clear of one page: a frame goes into `out[*n]`; a page out on swap goes with its slot, which goes back to its area (T324); the page was committed, so it is credited like
    /// a frame that went, by the count this returns (1 for a swap slot, else 0). A frame of its own (KT13).
    #[inline(never)]
    fn clear_into(
        &mut self,
        jobs: &mut dyn JobsAt,
        pg: u64,
        out: &mut [Pfn],
        n: &mut usize,
    ) -> u64 {
        match self.clear_page(jobs, pg) {
            Entry::Frame(pfn) => {
                if let Some(slot) = out.get_mut(*n) {
                    *slot = pfn;
                    *n = n.saturating_add(1);
                }
                0
            }
            Entry::Swap(slot) => {
                jobs.machine().swap().free(slot);
                1
            }
            _ => 0,
        }
    }

    /// `clear_span`'s loop, the writers' pages it gives back gathered in `run`. A frame of its own (KT13).
    #[inline(never)]
    fn clear_span_run(
        &mut self,
        jobs: &mut dyn JobsAt,
        (mut at, end): (u64, u64),
        (out, keep_unclean, pinned): (&mut [Pfn], bool, Pinned<'_>),
        run: &mut payer::DirtyRun,
    ) -> (u64, usize, u64) {
        let mut n = 0usize;
        let mut swaps = 0u64;
        let mut entries = 0usize;
        // (a step covers at most `RANGE_SPAN` pages: the scan of the mappings' page tables in part B is bounded by it, and so is what B clears)
        let limit = end.min(at.saturating_add(RANGE_SPAN));
        while at < limit && entries < out.len() {
            let Some((pg, _)) = self.committed.next_entry_at_or_after(at) else {
                return (limit, n, swaps);
            };
            if pg >= limit {
                return (limit, n, swaps);
            }
            // (T317: a decommit does not drop a page nobody has written back; it stays, its mappings go and come back at the next touch)
            if keep_unclean
                && matches!(
                    self.committed.state(pg),
                    Some(PageState::Dirty | PageState::Transit)
                )
            {
                self.kept = true;
                at = pg.saturating_add(1);
                continue;
            }
            // (STR16: a decommit or a reclaim of a page the pager holds leaves it owed, in place; an owed page has no frame to give back; a cut takes both whole)
            if keep_unclean && self.owed_page(pg) {
                at = pg.saturating_add(1);
                continue;
            }
            // (T323: nor a page whose frame is pinned: the pin is another's claim on the page where it is; it counts as used, so that the sweep does not
            // pick it again at once, only to have its mappings taken down for nothing)
            let own = self.end_swap_transit(pg);
            if pinned.is_some_and(|p| self.committed.get(pg).is_some_and(|f| p(f, own))) {
                self.committed.touch(pg);
                self.kept = true;
                at = pg.saturating_add(1);
                continue;
            }
            // (STR5: a page a writer pays for is credited to the writer as it goes, before the leaf that holds the payer can be freed)
            self.unpay(jobs, pg, run);
            // (STR16: after the pin test and the payer, a marked clean frame of a file a pager made is given back and leaves the page owed, in place)
            if keep_unclean && self.has_pager() && self.leave_owed(pg, out, &mut n) {
                entries = entries.saturating_add(1);
                at = pg.saturating_add(1);
                continue;
            }
            swaps = swaps.saturating_add(self.clear_into(jobs, pg, out, &mut n));
            entries = entries.saturating_add(1);
            at = pg.saturating_add(1);
        }
        (at, n, swaps)
    }

    /// A new frame at `page` (`Vmos::page_make`), in the index. The page is paid for already (the whole size of an ordinary VMO is charged when it is made,
    /// a RESERVE VMO's page by `vmo_commit`: OD192), so nothing is charged here and a fault on it finds its frame. A frame or an index entry that cannot be
    /// had gives the frame back: `NoMemory`, nothing committed. A frame of its own (KT13).
    #[inline(never)]
    fn new_page<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        jobs: &mut dyn JobsAt,
        page: u64,
    ) -> Result<Pfn, FaultError> {
        let Some(pfn) = mm.db.alloc() else {
            return Err(FaultError::NoMemory);
        };
        // (the bookkeeping first: if it cannot be had, the frame goes back and nothing was committed)
        if let Err(e) = self.put(jobs, page, Some(pfn)) {
            let _ = mm.db.dec(pfn);
            return Err(FaultError::from_status(e));
        }
        Ok(pfn)
    }

    /// Remove the frame at `page` (a hole stays).
    fn take_frame(&mut self, jobs: &mut dyn JobsAt, page: u64) -> Option<Pfn> {
        let before = self.committed.leaf_count();
        let f = self.committed.remove_keeping(page, self.keep());
        self.credit_leaves(jobs, before);
        f
    }
}

/// What `Vmos::supply_out` writes in place of a frame for a source page that is out on swap (T389): no frame, nothing taken from the page.
pub const NO_FRAME: Pfn = Pfn::MAX;

/// One side of a `pager_supply`, as `Vmos::supply_side` reads it.
#[derive(Clone, Copy, Debug)]
pub struct SupplySide {
    /// A pager supplies its pages.
    pub pager: bool,
    /// Anonymous memory (not device memory).
    pub plain: bool,
    /// Held off by a range call or a walk (NR2): the call waits for the hold to end and is made again (`held`'s VMO is the one the need names).
    pub held: bool,
    /// A plain VMO of its own: no pager, no parent, no children, not a hidden node.
    pub own: bool,
    pub pages: u64,
    /// Every page of the range has a frame or is out on swap (false when the range is outside the VMO).
    pub committed: bool,
}

/// `supply_check` over its two sides, the refusals in the order a single store gives them: the pager's VMO gone or not a pager's, the source
/// gone, either busy, the source not a plain VMO of its own, either range outside its VMO, a source page with no frame that is not out on swap.
pub fn supply_judge(
    d: Option<SupplySide>,
    dpage: u64,
    s: Option<SupplySide>,
    spage: u64,
    count: u64,
) -> Result<(), VmoError> {
    let d = d.ok_or(VmoError::Gone)?;
    if !d.pager || !d.plain {
        return Err(VmoError::NotSuppliable);
    }
    let s = s.ok_or(VmoError::Gone)?;
    if d.held || s.held {
        return Err(VmoError::Busy);
    }
    if !s.own {
        return Err(VmoError::NotSuppliable);
    }
    let dend = dpage.checked_add(count).ok_or(VmoError::OutOfRange)?;
    let send = spage.checked_add(count).ok_or(VmoError::OutOfRange)?;
    if dend > d.pages || send > s.pages {
        return Err(VmoError::OutOfRange);
    }
    if !s.committed {
        return Err(VmoError::NotSuppliable);
    }
    Ok(())
}

/// The totals one store of VMOs publishes for the ledger's audit (`Vmos::totals`).
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct VmoTotals {
    /// VMOs alive (`count`).
    pub live: u64,
    /// Frames the pages hold (`frames_held`).
    pub frames: u64,
    /// Pages the VMOs are charged for (`charged_pages`).
    pub charged: u64,
    /// Pages held by DMA VMOs (`dma_frames`).
    pub dma: u64,
    /// The heap's bytes of index promised to the live VMOs and not yet built (OD228, `Vmo::promised_bytes`): the commit the heap keeps for them.
    pub promised: u64,
}

impl core::ops::AddAssign for VmoTotals {
    fn add_assign(&mut self, o: VmoTotals) {
        self.live = self.live.saturating_add(o.live);
        self.frames = self.frames.saturating_add(o.frames);
        self.charged = self.charged.saturating_add(o.charged);
        self.dma = self.dma.saturating_add(o.dma);
        self.promised = self.promised.saturating_add(o.promised);
    }
}

/// What a region says about its window onto the VMO (a copy kept in the VMO's `maps`; ML1 says it equals the region's own): its pages, the first VMO page it shows
/// and whether its permissions allow writing now (NR7: kept current by whoever makes or changes the region: map, split, protect, replace; a shared PI futex's
/// owner is asked of this, not of the owner's space, `Vmos::maps_writable_by`) and whether they allow execution now (DL3: `process_map` under the code-creation policy
/// refuses to map a VMO writable where it is executable and the other way round, `Vmos::maps_any`). Those and the three bits of a region mapped through a File are the top bits of the page count, so the entry
/// keeps its 16 bytes (a region's record is charged by its size, `REGION_ENTRIES_BYTES`, and a VMO's slot is held at its own, KT13).
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct MapRef {
    pages_and_write: u64,
    vmo_page: u64,
}

impl MapRef {
    const WRITABLE: u64 = 1 << 63;
    const EXECUTABLE: u64 = 1 << 62;
    /// Made from a File (STR7): the file's `outside` counts this region.
    const VIEWED: u64 = 1 << 61;
    /// Of a viewed region, what its ceiling allows (`Region::max_perms`): the file's `write_out` and `exec_out` count by these and not by what the region allows now,
    /// since `process_protect` can raise it to them without asking the file (OD426, as Linux counts the mode a mapped file was opened with).
    const MAY_WRITE: u64 = 1 << 60;
    const MAY_EXEC: u64 = 1 << 59;
    const FILE: u64 = Self::VIEWED | Self::MAY_WRITE | Self::MAY_EXEC;
    const FLAGS: u64 = Self::WRITABLE | Self::EXECUTABLE | Self::FILE;

    /// A window of `pages` pages from VMO page `vmo_page`, writable or not, and not executable (`with_exec` says it is).
    pub const fn new(pages: u64, vmo_page: u64, writable: bool) -> MapRef {
        debug_assert!(pages & Self::FLAGS == 0, "a page count has no top bits");
        MapRef {
            pages_and_write: pages | if writable { Self::WRITABLE } else { 0 },
            vmo_page,
        }
    }

    /// A window with both permission bits set at once (one value, no temporaries).
    pub const fn of(pages: u64, vmo_page: u64, writable: bool, exec: bool) -> MapRef {
        debug_assert!(pages & Self::FLAGS == 0, "a page count has no top bits");
        MapRef {
            pages_and_write: pages
                | if writable { Self::WRITABLE } else { 0 }
                | if exec { Self::EXECUTABLE } else { 0 },
            vmo_page,
        }
    }

    /// The same window, executable or not.
    pub const fn with_exec(self, exec: bool) -> MapRef {
        MapRef {
            pages_and_write: (self.pages_and_write & !Self::EXECUTABLE)
                | if exec { Self::EXECUTABLE } else { 0 },
            vmo_page: self.vmo_page,
        }
    }

    /// The same window, made from a File or not (STR7), with the ceiling `max` of its region.
    pub const fn with_view(self, viewed: bool, max: Perms) -> MapRef {
        MapRef {
            pages_and_write: (self.pages_and_write & !Self::FILE)
                | if viewed { Self::VIEWED } else { 0 }
                | if viewed && max.write {
                    Self::MAY_WRITE
                } else {
                    0
                }
                | if viewed && max.exec {
                    Self::MAY_EXEC
                } else {
                    0
                },
            vmo_page: self.vmo_page,
        }
    }

    /// May a viewed region be writable, now or by a `process_protect`?
    pub const fn may_write(&self) -> bool {
        self.pages_and_write & Self::MAY_WRITE != 0
    }

    /// May a viewed region be executable, now or by a `process_protect`?
    pub const fn may_exec(&self) -> bool {
        self.pages_and_write & Self::MAY_EXEC != 0
    }

    /// Was the region made from a File of its VMO (STR7)?
    pub const fn viewed(&self) -> bool {
        self.pages_and_write & Self::VIEWED != 0
    }

    /// How many pages of the VMO the region maps.
    #[inline(always)]
    pub const fn pages(&self) -> u64 {
        self.pages_and_write & !Self::FLAGS
    }

    /// The first VMO page the region shows.
    pub const fn vmo_page(&self) -> u64 {
        self.vmo_page
    }

    /// Does the region's permission allow writing?
    pub const fn writable(&self) -> bool {
        self.pages_and_write & Self::WRITABLE != 0
    }

    /// Does the region's permission allow execution?
    pub const fn executable(&self) -> bool {
        self.pages_and_write & Self::EXECUTABLE != 0
    }

    /// Does the window show any of the VMO's pages `lo .. hi`?
    #[inline(always)]
    pub(crate) const fn shows(&self, lo: u64, hi: u64) -> bool {
        self.vmo_page < hi && lo < self.vmo_page.saturating_add(self.pages())
    }

    fn set_pages(&mut self, pages: u64) {
        let file = self.pages_and_write & Self::FILE;
        *self = MapRef::new(pages, self.vmo_page, self.writable()).with_exec(self.executable());
        self.pages_and_write |= file;
    }

    fn set_perms(&mut self, writable: bool, exec: bool) {
        let file = self.pages_and_write & Self::FILE;
        *self = MapRef::new(self.pages(), self.vmo_page, writable).with_exec(exec);
        self.pages_and_write |= file;
    }
}

impl core::fmt::Debug for MapRef {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("MapRef")
            .field("pages", &self.pages())
            .field("vmo_page", &self.vmo_page)
            .field("writable", &self.writable())
            .field("executable", &self.executable())
            .finish()
    }
}

struct VmoSlot {
    gen: u32,
    vmo: Option<Vmo>,
    /// The page index of a VMO whose last reference went with more than a batch of pages held (T207 PR 3c): the id is invalid already, the pages go
    /// back in batches (`Vmos::drain_dying`), and the slot is free again when the last is gone.
    dying: Option<DyingVmo>,
    /// The next slot with a dying VMO (index + 1, 0 for none).
    dying_next: u32,
    /// The next free slot (index + 1, 0 for none), while this one is on the free list (`Vmos::free_head`): the free list is threaded through the
    /// free slots themselves, so it never allocates (T305 A). A slot on it holds no VMO and is not dying.
    free_next: u32,
    /// The slot's place on the list of slots changed since the totals were last settled (`SlotTable::settle`): the next one's index + 1, `DIRTY_END`
    /// for the last, 0 when the slot is not on it. Threaded through the slots, so marking one allocates nothing (T305 B).
    dirty_next: u32,
    /// What this slot adds to the running totals as of the last settle: frames held (a plain VMO's or a dying one's index), pages charged (a
    /// plain VMO's, or a dying one's that is not DMA) and the index promised and not built (a live VMO's), as `Vmos::recount` counts them.
    counted: (u64, u64, u64),
}

/// The end of the list of dirty slots (`VmoSlot::dirty_next`).
const DIRTY_END: u32 = u32::MAX;

impl VmoSlot {
    /// An empty slot of generation `gen`, built in a frame of its own (KT13: the `Vmo` in it grew with STR18's content size, and the closure that places it
    /// went over the frame limit with it).
    #[inline(never)]
    fn vacant(gen: u32) -> Self {
        VmoSlot {
            gen,
            vmo: None,
            dying: None,
            dying_next: 0,
            free_next: 0,
            dirty_next: 0,
            counted: (0, 0, 0),
        }
    }

    /// What the slot holds for the ledger, counted from scratch: as `Vmos::frames_held`, `Vmos::charged_pages` and `Vmos::promised_bytes` count
    /// each slot.
    fn count(&self) -> (u64, u64, u64) {
        let mut c = (0u64, 0u64, 0u64);
        if let Some(v) = self.vmo.as_ref() {
            if v.kind == VmoKind::Plain {
                // (an unattached SNAPSHOT child's `hidden_frames_paid` is in its job's usage from `child_prepare` on, so it is charged here too, T401)
                c = (
                    v.committed.len() as u64,
                    v.charge.saturating_add(v.hidden_frames_paid.get()),
                    0,
                );
            }
            c.2 = v.promised_bytes();
        }
        // (a dying DMA VMO's frames are in `Vmos::dma`'s pages until `drain_dying` frees them, which the ledger counts apart: not here too)
        if let Some(d) = self.dying.as_ref().filter(|d| !d.dma()) {
            c = (
                c.0.saturating_add(d.committed.len() as u64),
                c.1.saturating_add(d.charge),
                c.2,
            );
        }
        c
    }
}

/// What is left of a VMO that is being given back in batches: its job (still held), its index and what it was charged.
struct DyingVmo {
    job: JobId,
    /// The index leaves paid ahead (`floor`, below 2^30: a VMO has at most 2^26 pages) with the two flags in its top bits (`DYING_CHARGED`, `DYING_DMA`): one word.
    floor_flags: u32,
    committed: PageMap,
    /// The pages still charged for it (the frames' credits as they go, the rest when the last goes).
    charge: u64,
}

/// A step's test of a frame that must stay (a pin's).
type Pinned<'a> = Option<&'a dyn Fn(Pfn, u32) -> bool>;

/// A dying VMO's index was charged to its job (`DyingVmo::floor_flags`).
const DYING_CHARGED: u32 = 1 << 31;
/// A dying VMO is a DMA VMO's: its frames leave the DMA backstop as they are freed, not before.
const DYING_DMA: u32 = 1 << 30;

impl DyingVmo {
    /// The index leaves paid ahead.
    fn leaf_floor(&self) -> u64 {
        u64::from(self.floor_flags & !(DYING_CHARGED | DYING_DMA))
    }
    fn charged(&self) -> bool {
        self.floor_flags & DYING_CHARGED != 0
    }
    fn dma(&self) -> bool {
        self.floor_flags & DYING_DMA != 0
    }
}

/// The slots of the VMOs, in fixed chunks. A VMO's slot is a third of a KiB, so a table of them in one `Vec` doubles to megabytes of contiguous
/// memory as VMOs are made (2048 to 4096 slots is 1.3 MiB, and the old block is alive while the new one is made): a heap that is fragmented has no such
/// hole while it has many times that much free, and `thread_spawn` found it so in a release kernel (T297). A chunk is `SLOT_CHUNK` slots, whatever
/// the table's size, so the largest block it asks for is a few tens of KiB (the list of chunks is a pointer and two words each, itself in blocks of
/// the stated order: OD227 point 7).
#[derive(Default)]
struct SlotTable {
    chunks: crate::chunkvec::ChunkVec<alloc::vec::Vec<VmoSlot>>,
    len: usize,
    /// Slots a chunk holds: `SLOT_CHUNK` (0 reads as it) for a store of every VMO, `FAMILY_CHUNK` for one family's (T305 B: a family of one VMO
    /// must not hold a 27 KiB chunk).
    chunk: u32,
    /// The family's tag (T305 B: the high 32 bits of every id the store makes; 0 for a store of every VMO), kept here so that a lookup by id needs only
    /// the table (`Vmos::vmo_in`); the store's only copy (OD285 (12)).
    tag: u32,
    /// The first slot changed since the last settle (index + 1, 0 for none): every slot handed out mutably (`get_mut`, the one way to change one)
    /// is put on this list, so the running totals need look only at those (T305 B: a section's end does not walk the family).
    dirty_head: u32,
    /// A family's bound on its slots (0: `FAMILY_MAX_VMOS`): only `Vmos::set_slot_bound`, a model hook, sets it.
    bound: u32,
    /// The running totals over every slot, as of the last settle: frames held, pages charged and index promised (`VmoSlot::counted`, summed).
    frames: u64,
    charged: u64,
    promised: u64,
    /// **The family's shape counter** (VID4, OD418 (3)): bumped by one on every change a lookup up a chain can see: an entry of any node's index put, removed or
    /// changed in kind (`PageMap::take_changed`), a node's `parent` (its link, offset included) or `inherit` changed, a node made (`Vmos::place`) or freed
    /// (`Vmos::end_slot`; a merge is a node's freed and a link changed, a SNAPSHOT's attach a node made and a link changed). The one way to a VMO mutably
    /// (`Vmos::vmo_in`) hands out a guard that bumps it when the borrow ends if the node's entries, link or `inherit` changed, so **no change can escape it**: a
    /// site that puts an entry does it through the `PageMap`'s own methods, which say so. A used, dirty or write-protect bit does not change what a lookup
    /// answers and does not bump. A resumed climb that finds it as it left it has seen no change (`Vmos::climb`). A `u64` bumped once per change never reaches its end.
    shape: u64,
}

/// Slots in a chunk of a family's table (T305 B): most families are one VMO, and a chunk of two held one slot spare in each
/// (`kcore/tests/record_bytes.rs`).
const FAMILY_CHUNK: usize = 1;

/// Slots in a chunk of a `SlotTable`.
const SLOT_CHUNK: usize = 64;

/// The bytes of one chunk of the slot table: the largest block the table of VMOs asks the heap for (OD203, T305 A; `kcore/tests/vmo_table_alloc.rs`
/// holds it at 20,000 VMOs). The list of chunks is a pointer and two words a chunk, in blocks of at most 64 KiB (`chunkvec::BLOCK_BYTES`, OD227 point 7)
/// however many VMOs there are.
pub const VMO_SLOT_CHUNK_BYTES: usize = SLOT_CHUNK * core::mem::size_of::<VmoSlot>();

impl SlotTable {
    fn len(&self) -> usize {
        self.len
    }

    /// The slot and generation an id names (`None`: not an id of this store). A family's ids are `tag << 32 | gen << 24 | index + 1` (8 bits of
    /// generation, 24 of index, VID2); a store of every VMO's are `gen << 32 | index + 1`.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: the low bits are at least 1 when checked_sub passes
    fn id_parts(&self, id: u64) -> Option<(usize, u32)> {
        if self.tag != 0 {
            if (id >> 32) as u32 != self.tag {
                return None;
            }
            let index = (id & FAMILY_MAX_VMOS as u64).checked_sub(1)? as usize;
            Some((
                index,
                ((id >> FAMILY_GEN_SHIFT) & u64::from(FAMILY_GEN_MAX)) as u32,
            ))
        } else {
            let index = (id & 0xffff_ffff).checked_sub(1)? as usize;
            Some((index, (id >> 32) as u32))
        }
    }

    /// The most slots a family's table has (`FAMILY_MAX_VMOS` unless a model hook made it smaller).
    fn bound(&self) -> usize {
        if self.bound == 0 {
            FAMILY_MAX_VMOS
        } else {
            self.bound as usize
        }
    }

    fn chunk(&self) -> usize {
        if self.chunk == 0 {
            SLOT_CHUNK
        } else {
            self.chunk as usize
        }
    }

    /// Make room for `n` more slots (at most `SLOT_CHUNK`): after `Ok`, `push` of that many does not allocate. A family's chunk is one slot
    /// (`FAMILY_CHUNK`), so a call that needs two (a SNAPSHOT child and its hidden node) makes two chunks; a chunk made before a later one is
    /// refused stays, as room for the next `create`.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: len <= chunks.len() * chunk (a chunk is made before it is needed); n <= SLOT_CHUNK
    fn try_reserve(&mut self, n: usize) -> Result<(), abi::status::Status> {
        let size = self.chunk();
        debug_assert!(
            n <= SLOT_CHUNK,
            "a reservation covers at most a store's chunk"
        );
        while self.chunks.len() * size - self.len < n {
            self.chunks
                .try_reserve(1)
                .map_err(|_| abi::status::Status::NoMemory)?;
            let mut chunk = alloc::vec::Vec::new();
            chunk
                .try_reserve_exact(size)
                .map_err(|_| abi::status::Status::NoMemory)?;
            self.chunks
                .try_push(chunk)
                .map_err(|_| abi::status::Status::NoMemory)?;
        }
        Ok(())
    }

    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: chunk() is never 0
    fn get(&self, i: usize) -> Option<&VmoSlot> {
        let size = self.chunk();
        self.chunks.get(i / size)?.get(i % size)
    }

    /// `get_mut` with the shape counter beside it (the borrow of the slot and of the counter split, for `VmoMut`).
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: as `get_mut`
    fn get_mut_shaped(&mut self, i: usize) -> Option<(&mut VmoSlot, &mut u64)> {
        let size = self.chunk();
        let head = self.dirty_head;
        let SlotTable {
            chunks,
            dirty_head,
            shape,
            ..
        } = self;
        let s = chunks.get_mut(i / size)?.get_mut(i % size)?;
        if s.dirty_next == 0 {
            s.dirty_next = if head == 0 { DIRTY_END } else { head };
            *dirty_head = i as u32 + 1;
        }
        Some((s, shape))
    }

    /// A slot to change: it is put on the list of slots the next settle looks at (the one way to a slot's contents mutably, so no change escapes
    /// the running totals).
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: chunk() is never 0; i < len <= u32::MAX - 1 (a slot index is 32 bits)
    fn get_mut(&mut self, i: usize) -> Option<&mut VmoSlot> {
        let size = self.chunk();
        let head = self.dirty_head;
        let s = self.chunks.get_mut(i / size)?.get_mut(i % size)?;
        if s.dirty_next == 0 {
            s.dirty_next = if head == 0 { DIRTY_END } else { head };
            self.dirty_head = i as u32 + 1;
        }
        Some(s)
    }

    /// Bring the running totals up to date: each slot on the dirty list is counted again and the difference applied; the list is emptied. Its cost
    /// is the slots changed since the last settle, not the table's size (T305 B).
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: chunk() is never 0; a slot's counted values are in the totals, so the subtraction holds
    fn settle(&mut self) {
        let size = self.chunk();
        let mut at = self.dirty_head;
        self.dirty_head = 0;
        while at != 0 && at != DIRTY_END {
            let i = (at - 1) as usize;
            let Some(s) = self
                .chunks
                .get_mut(i / size)
                .and_then(|c| c.get_mut(i % size))
            else {
                debug_assert!(
                    false,
                    "a dirty slot is a slot of the table (slots are never removed)"
                );
                break;
            };
            at = s.dirty_next;
            s.dirty_next = 0;
            let now = s.count();
            let was = core::mem::replace(&mut s.counted, now);
            self.frames = self.frames - was.0 + now.0;
            self.charged = self.charged - was.1 + now.1;
            self.promised = self.promised - was.2 + now.2;
        }
    }

    /// A chunk nobody reserved (see `push_vacant`).
    #[inline(never)]
    fn chunk_unreserved(&mut self) {
        let size = self.chunk();
        self.chunks
            .try_push(alloc::vec::Vec::with_capacity(size))
            .reserved();
    }

    /// Add an empty slot of generation `gen` at the end. Room was made by `try_reserve` (the kernel's path: it allocates nothing); a caller that did not (the
    /// host tests, which make a VMO without `reserve_one`) gets its chunk here, as a `Vec::push` would have grown. A frame of its own (KT13): the slot is
    /// built where it goes, not passed in.
    #[inline(never)]
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: chunk() is never 0
    fn push_vacant(&mut self, gen: u32) {
        let at = self.len / self.chunk();
        if at >= self.chunks.len() {
            self.chunk_unreserved();
        }
        if let Some(chunk) = self.chunks.get_mut(at) {
            // (the slot is built by the closure, in its own frame, and written in place: KT13)
            let n = chunk.len().saturating_add(1);
            chunk.resize_with(n, || VmoSlot::vacant(gen));
            self.len = self.len.saturating_add(1);
        }
    }

    fn iter(&self) -> impl Iterator<Item = &VmoSlot> {
        self.chunks.iter().flatten()
    }
}

impl core::ops::Index<usize> for SlotTable {
    type Output = VmoSlot;
    #[allow(clippy::expect_used)] // INVARIANT: as slice indexing: the caller holds an index of a slot
    fn index(&self, i: usize) -> &VmoSlot {
        self.get(i).expect("a slot index of the table")
    }
}

impl core::ops::IndexMut<usize> for SlotTable {
    #[allow(clippy::expect_used)] // INVARIANT: as above
    fn index_mut(&mut self, i: usize) -> &mut VmoSlot {
        self.get_mut(i).expect("a slot index of the table")
    }
}

/// Set when a VMO is dying (`Vmos::drain_dying` has work): the drain's queue hint (OMM4: a call refused for room looks here before it helps the drain).
pub static DRAIN_PENDING: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

/// What a write's apply fills: the frames it made (page, whether it was a hole) and the pages it took over.
type Rooms = (alloc::vec::Vec<(u64, bool)>, alloc::vec::Vec<u64>);

/// Dying VMOs ever made (`stash_dying`) and dying VMOs whose last page went back (`drain_dying`): counts that only grow (OMM4). A call refused for room while a
/// drain is pending reads the first as its goal and helps the drain until the second reaches it (ranges that die after its refusal are not its to wait for).
pub static DRAINS_QUEUED: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
pub static DRAINS_DONE: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// A dying VMO's last page went back (`Vmos::drain_dying`): one more range done. A frame of its own (KT13: the drain's frame is at its bound).
#[inline(never)]
fn note_drained() {
    DRAINS_DONE.fetch_add(1, core::sync::atomic::Ordering::SeqCst);
}

/// The host's counter of VMO uids, **the one counter of the process** (CNT1): the next uid to give, from 1 (0 is `VmoRef::NONE`'s). `Vmos::host_uids`
/// takes from it directly, and `vmofam::UidCounter` (`Families`' accessor) takes blocks of it as the kernel's harts do, so a test that mixes a bare `Vmos`
/// with a `Families` never sees one uid twice.
pub(crate) static HOST_UIDS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(1);

/// All memory objects, by id.
#[derive(Default)]
pub struct Vmos {
    /// The frames of the family's frozen root, if it has one (DL10, `frozen.rs`): the boot image's.
    image: Option<crate::fbox::FBox<FrozenImage>>,
    /// The VMOs, in slots; an id is `(generation << 32) | (index + 1)`, so a destroyed VMO's id is not valid again until its generation wraps (a store of every VMO: 2^32 reuses of one slot; a family's: VID2), and no holder takes it for another VMO (the uid). A slab, not a `BTreeMap`,
    /// because creating a VMO must be able to report that it has no memory (KT9): `reserve_one` makes the room, and `create` then cannot fail.
    slots: SlotTable,
    /// The first free slot (index + 1, 0 for none); each free slot names the next (`VmoSlot::free_next`). Threaded through the slots, not a `Vec` of
    /// indices, so that the free list asks the heap for nothing however many VMOs come and go (T305 A, after OD203: a `Vec` of 4 bytes a slot
    /// doubled as the table once did). A slot is put on it whatever its generation (VID2).
    free_head: u32,
    live: u32,
    /// The DMA pages this store's VMOs hold, and the machine's budget they are reserved in.
    dma: DmaHold,
    /// The first slot with a dying VMO (index + 1, 0 for none).
    dying_head: u32,
    /// Frames a chunked decommit took out of a page index and has not freed yet (T207 PR 3d): still charged to their job, held by no index. J1 counts them.
    detached: u64,
    /// The generation a slot made from now on starts at (0, except in a test that reaches the end of the 32 bits: `set_first_generation`).
    first_gen: u32,
    /// Pages that became visible, or were replaced, in a VMO that other mappings may reach through a family (`page_for`): (node, first page,
    /// count), neighbouring pages coalesced (a `vmo_commit` of a large VMO is one entry), **by the thread that logged them** (T335 (5), OD285, VID3: a map from
    /// the thread's id to its run, so a sync finds its entries by one search and no entry of another thread is looked at). That thread, and only it, takes its
    /// entries (`copy_sync_begin`) and walks each over the node's mappings before it runs on (COW1). Made by the first fault that logs, and kept, as a vector's
    /// room was, so that the steady state of a copy-on-write fault allocates nothing.
    copy_log: CopyLog,
    /// The stranger checks under way (`strangers_check`, OD292), made when the first is kept and gone when none is, so that a family with none holds one word.
    stranger_looks: Option<crate::fbox::FBox<StrangerLooks>>,
    /// The thread whose fault or call this section runs (`set_logger`, by the holder of the families as it opens the section): the logger of what the
    /// section logs. 0 when nobody set it (the host tests, which then sync as thread 0).
    logger: u64,
    /// The copy sync's state of this store, in one word so that the store's record stays within its size class (OD285 (12)): the flags `OWE_LOGGED`
    /// (this section logged an entry: its logger owes a sync of this family, `take_owed`), `OWE_REPLACED` (a fault of this section took translations
    /// away from its own space, MM8: its thread flushes them before it runs on), `OWE_REFUSED` (the logger has no room to remember one more family,
    /// `refuse_logging`: a change that would be logged is refused with `FaultError::NoMemory`, as when the log has no room, KT9), and above
    /// `SYNCING_SHIFT` the copy walks under way in this family (`copy_sync_begin` to `copy_sync_end`: their entries are out of the log but not every
    /// space has been visited, so a takeover still waits and the family is not empty, OD285 (10)).
    /// **Three flags are kept in its low bits** (so that three bools do not make the record a word longer, OD285 (12)): `F_ZERO_PINNED` (the zero frame was
    /// made by `ensure_zero`, the kernel, at boot: it stays when the last VMO goes; a lazily made one goes with it), `F_RECLAIM_DUE` (a clean page of a
    /// pager's VMO of this family may be there for the reclaim sweep, T321: set when pages are supplied or cleaned, when a hold of such a VMO ends
    /// (`hold_ended`), and while a sweep still finds clean pages; the holder of the families keeps the family on a list while it is set) and `F_SWAP_DUE` (a resident anonymous page may be there for the
    /// swap-out sweep, T324: set when a frame is made for a page or read back, when a hold of a VMO ends (`hold_ended`), when a write-out ends
    /// with the page still resident (`swap_cancel`, a kernel write, a use: `touch_at`, a SNAPSHOT's move of the frames to its hidden node, a hidden node's merge into its
    /// child: `merge_page`, a takeover of the node's frame: `take_over_from`), and while a sweep
    /// still finds some; kept on a list as `F_RECLAIM_DUE`'s).
    copy_state: u32,
    /// The frame a read of a page nobody has committed maps, read-only, in a VMO that inherits (nothing is committed for such a read).
    zero: Option<Pfn>,
    /// The last page a pager must supply that an access found absent (set by `page_for`; the kernel takes it after a call that failed with it).
    need: Option<PagerNeed>,
    /// Pager VMOs with a dirty notice owed to their pager's channel (T317, `Vmo::notice_due`): the kernel looks for them after every call and fault
    /// (the family's place on the notice queue, then `take_notice`).
    notices_due: u32,
    /// Pager VMOs that went (the last reference dropped, by whatever path: an unmap, a process's end, a cascade from a child's close, the destruction of the VMO's object), each as
    /// (its uid, its pager's object): the waits for its pages end BAD_HANDLE (`take_gone`; AVR2, the second amendment's item 8). Consumed with the notices, after the family's section.
    /// Its room is made when a pager VMO is made (`reserve_pager_note`: a free never allocates and a note is never lost).
    /// (AVR2) The room for the notes of pager VMOs that went (16 bytes a pager VMO, one note each at most): made when a pager VMO is made. Kernel bookkeeping of the store, like its slot
    /// table, which the VMO's own charge stands for; nothing a user chooses the size of beyond the count of pager VMOs, which the job's limits bound.
    gone: alloc::vec::Vec<(u64, crate::object::ObjId)>,
    /// The pager VMOs this store holds now (what `reserve_pager_note` sizes `gone` for).
    pager_vmos: u32,
    /// File VMOs that went from one outside holder to none (STR7, `Vmos::file_note`), each as (its id, its uid): the memory worker settles the level NO_HOLDERS of
    /// the file's maker as it is when the note is taken (`take_holders`, STR15). At most one note per VMO (`FileRec::pending`). Its room is made with the VMO's file record (`reserve_file_note`: a hold's end never allocates), 16 bytes a file VMO.
    released: alloc::vec::Vec<(u64, u64)>,
    /// The file VMOs this store holds now (what `reserve_file_note` sizes `released` and `retired` for).
    file_recs: u32,
    /// The hold nodes (STR14) of file records that went with their VMO: the memory worker retires them after the family's section (`take_retired`; the epoch's retire may reclaim,
    /// which must not happen under `VMO`). Its room is made with the file's record (`reserve_file_note`), 8 bytes a file VMO.
    retired: alloc::vec::Vec<crate::sched::Tid>,
    /// The reclaim sweep's place (T321): the slot of the pager's VMO it is in and the page it goes on from. Per family: the sweep takes one family at a
    /// time (`vmofam::MemAccess::reclaimable`).
    /// (A slot index fits 32 bits: an id carries it in at most 32, `id_at`; kept narrow so the store's record stays within its size class, OD285 (12).)
    rc_slot: u32,
    rc_page: u64,
    /// The swap-out sweep's place (T324): as `rc_slot`, `rc_page`, over the anonymous pages of the family's plain VMOs.
    sw_slot: u32,
    sw_page: u64,
    /// What the holder of the families gave this one to find it again with no lookup (the kernel: its lock's address); every region that maps one of
    /// its VMOs keeps it (`AddressSpace::family_key_at`). 0 in a store of every VMO.
    fam_key: u64,
    /// The greatest owner (process id) that has ever listed a mapping in this family (`maps_insert`): never lowered, so it bounds the owners below any node
    /// (`Vmos::max_owner`, `mapwalk::MapperWalk::new`).
    max_owner: u64,
}

/// How many times a stranger look starts again (a cursor whose node, parent and grandparent have all gone, or a climb it cannot decide) before a walk that can finish in one hold of the family's lock does
/// (OD418 (3)).
pub const RESTARTS_BEFORE_ONE_HOLD: u8 = 2;

/// The restart count of a walk made for a caller that never slices (`Resume::one_hold`): in one hold from the start, and not counted in `CHAIN_ONE_HOLDS`.
const ONE_HOLD_FORM: u8 = u8::MAX;

/// The units one `Vmos::strangers_check` looks at (KW1): moves of the subtree cursor (a node entered, a link climbed) and entries.
pub const STRANGER_BUDGET: usize = 128;
/// The calls (of a family's store) after which a look that has not been asked for is dropped (a call that went away without ending it: ASF1, OD292).
const STRANGER_LOOK_TTL: u64 = 1 << 16;

/// What a stranger check asks (`Vmos::strangers_check`): pages `first .. first + pages` of VMO `id` against mappings by a process not of `job`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StrangerKey {
    pub id: VmoRef,
    pub first: u64,
    pub pages: u64,
    pub job: JobId,
    /// STR24: a mapping made through a File is passed over: one counted in the file (`MapRef::viewed`), and one of a private copy of a File or of a SNAPSHOT of one (the node's `out_file`, which `file_copy` and
    /// `fork` set). The look is of a cut of a file's content size, which V4 does not hold off for what a File shows (a touch past the new end is the file's fault, the client having asked for a mapping that may
    /// fail, `MAY_WAIT`), and only a mapping of the VMO itself, or of a child the server made of it, which nobody was handed as a File, binds it.
    pub plain: bool,
}

impl StrangerKey {
    /// Is mapping `m` of node `v`, owned by `o`, a stranger's that this look counts?
    #[inline(never)]
    fn is_stranger(
        &self,
        m: &MapRef,
        (v, o): (&Vmo, u64),
        win: (u64, u64),
        job_of: &dyn Fn(u64) -> Option<JobId>,
    ) -> bool {
        self.counts(m, v, win) && job_of(o).is_some_and(|j| j != self.job)
    }

    /// Does mapping `m` of node `v` count for this look, with the window `lo .. hi` of the node?
    #[inline(never)]
    fn counts(&self, m: &MapRef, v: &Vmo, (lo, hi): (u64, u64)) -> bool {
        m.shows(lo, hi) && !(self.plain && (m.viewed() || v.fbits & FB_COPY != 0))
    }
}

/// Where a stranger check has got to: the subtree cursor, whether the node it stands on has had its entries looked at, and the entry the look is at in it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StrangerCursor {
    pre: Pre,
    /// The node of `pre` is entered and its entries are not all looked at (`after` is the last one that was).
    in_node: bool,
    after: Option<(u64, u64)>,
    /// What the look has done so far, in the units of its budget: diagnostic only (the cost check of `ksys/tests/family_walk_cost.rs`); nothing decides by it.
    work: u64,
}

impl StrangerCursor {
    /// What the look has done so far: moves of the subtree cursor and entries looked at.
    pub fn work(&self) -> u64 {
        self.work
    }

    /// The look starts again (a change it could not follow): the cursor is at the root, and the restart is counted (`Pre::restarts`).
    fn restart(&mut self) {
        let (n, work) = (self.pre.restarts.saturating_add(1), self.work);
        *self = StrangerCursor::default();
        self.pre.restarts = n;
        self.work = work;
    }
}

/// A pre-order cursor over the subtree of a VMO (VID3, OD418 (1), KW1): the node it stands on, its uid (OD415), its base under the walked root and whether the
/// node's own subtree is done. `Vmos::pre_next` moves it, a unit of its budget a move and a unit a link climbed: to the first child, else to the next
/// sibling after the node's seat (`Vmo::place`), else up a link and to its next sibling, and so on, never above the root. It keeps no stack, so it is
/// three words and a flag whatever the depth, and it survives what happens to the family between two steps (a node put over another, a merge: the seat moves
/// with the position, `kids`). A node freed while the cursor stands on it costs no restart: the cursor remembers its parent and, for a hidden parent, the
/// grandparent, and goes on from the first of them that is there (`Vmos::pre_recover`), never to a node it has passed (`Anc::after`); it begins again only when the node and
/// both have gone (`restarts`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Pre {
    /// The node (0: the walk has not begun).
    node: u64,
    uid: u64,
    base: u64,
    /// Where the walk goes on if the node goes: an ancestor as it was when the cursor came to the node (id 0: none), and the seat in its set the walk
    /// goes on from, inclusive (`Vmos::pre_recover`): the node's parent at the node's own seat (the node cannot be there once gone: a child found at the seat is a
    /// node that took it, and one after it is a sibling), or, the parent being a hidden node (which merges away when a child goes), the grandparent at the parent's seat.
    /// A node that is hidden and merges while the cursor stands on it is found at its seat in the same way.
    anchor: Anc,
    /// For a node whose parent is a hidden node (VID4: it may merge away into its other child, when `anchor` is the grandparent at the parent's seat): the parent's uid
    /// (0: the parent is not hidden) and the node's own seat in it, so that a parent that is still there is gone on from inside, after the node's seat, and never from its start.
    via: (u64, u64),
    /// With `via`: the uid of the first child of the hidden parent when it was seated before the node (a node the cursor has walked; 0: none), so that the survivor that takes the
    /// parent's seat in the grandparent is skipped if it is that one and walked if it is not (VID4 review: the walked side may be the one that survives).
    walked: u64,
    /// The node's children are done: the next move is to a sibling or up.
    up: bool,
    /// The walk goes on from the first child of `anchor` **after** its seat (the nodes at and before it were visited or are the dead node's own place), else from the first at
    /// it: a survivor that took the seat and has not been walked (VID4: no node the cursor has passed is walked again). The second is the same for the dead node's seat in a
    /// hidden parent that is still there (`via`).
    after: [bool; 2],
    /// How many times the walk began again from the root: the cursor's node and its anchor had both gone.
    restarts: u8,
}

/// What `Vmos::parent_still` found: a hidden parent of the cursor's dead node that is still there, its base, and its first child after the dead node's seat.
struct Still {
    node: u64,
    base: u64,
    next: Option<(u64, u64)>,
}

/// The ancestor the cursor goes on from: its id, uid, base under the walk's root and the seat in its set the search starts at.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Anc {
    id: u64,
    uid: u64,
    base: u64,
    seat: u64,
}

impl Anc {
    const NONE: Anc = Anc {
        id: 0,
        uid: 0,
        base: 0,
        seat: 0,
    };
}

impl Pre {
    /// A cursor that has not begun.
    pub const START: Pre = Pre {
        node: 0,
        uid: 0,
        base: 0,
        anchor: Anc::NONE,
        via: (0, 0),
        walked: 0,
        up: false,
        after: [true; 2],
        restarts: 0,
    };

    /// A cursor standing on node `node` (uid `uid`) at the root's base, before its children (the walk of one node's own list, `MapperWalk::own`).
    pub(crate) const fn at(node: u64, uid: u64) -> Pre {
        Pre {
            node,
            uid,
            base: 0,
            anchor: Anc::NONE,
            via: (0, 0),
            walked: 0,
            up: false,
            after: [true; 2],
            restarts: 0,
        }
    }

    /// The cursor put on node `node` (uid `uid`) at `base` under the root, before its children, with its restarts kept (the scan of the family's slots stands it on the nodes it finds).
    pub(crate) fn put_on(&mut self, node: u64, uid: u64, base: u64) {
        *self = Pre {
            node,
            uid,
            base,
            restarts: self.restarts,
            ..Pre::START
        };
    }

    /// The node the cursor stands on, its uid and its base under the root.
    pub(crate) const fn at_node(&self) -> (u64, u64, u64) {
        (self.node, self.uid, self.base)
    }

    /// Is the node the cursor stands on still the node it stood on (live, with its uid)? A frame of its own (KT13).
    #[inline(never)]
    pub(crate) fn is_live(&self, vmos: &Vmos) -> bool {
        vmos.uid(self.node) == Some(self.uid)
    }

    /// The restarts so far (after two, a caller that can hold the family's lock for the rest of its walk does).
    pub fn restarts(&self) -> u8 {
        self.restarts
    }
}

/// What `Vmos::pre_recover` did about a cursor whose node has gone.
enum Recovered {
    /// The move it made is the step's answer.
    Step(PreStep),
    /// The cursor stands on a live ancestor with its subtree done: go on.
    Moved,
    /// Nothing is left to go on from: begin again.
    Restart,
}

/// What one move of `Vmos::pre_next` found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PreStep {
    /// The cursor is on a node: its id, uid and base under the root.
    Node(u64, u64, u64),
    /// The subtree is done (or the root has gone).
    End,
    /// The budget was spent before a move: the cursor is kept.
    More,
}

/// What `Vmos::scan_next` found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ScanStep {
    /// A mapped node below the root that shows the walk's pages: its slot, id, uid and base.
    Found(usize, u64, u64, u64),
    /// The budget was spent: the slot to go on from.
    More(usize),
    /// No slot is left.
    End,
}

/// What `Vmos::climb_base` found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Climb {
    /// The node is below the root, at this base.
    Below(u64),
    /// It is not.
    NotBelow,
    /// The budget was spent before the climb reached either.
    Spent,
}

/// A look under way, kept in the store: **one for each thread** that is making a stranger check (the section's logger, `Vmos::set_logger`), so the
/// looks are as many as the threads in the middle of such a call, and a thread's next check with another key replaces its look.
#[derive(Clone, Copy, Debug)]
pub struct StrangerLook {
    /// The thread; what the kernel's restart names it by (`PagerNeed::page` of the `LOOK_PAGER` need), so that a thread killed before it asks again can end it.
    tid: u64,
    key: StrangerKey,
    cursor: StrangerCursor,
    /// The mappings by strangers made behind the cursor since the look began (`Vmos::look_note`). The answer is `Found` while any of them is still there,
    /// whatever the rest of the look sees.
    noted: Noted,
    /// The store's call count when the look last ran.
    used: u64,
}

impl StrangerLook {
    fn fresh(tid: u64, key: StrangerKey) -> StrangerLook {
        StrangerLook {
            tid,
            key,
            cursor: StrangerCursor::default(),
            noted: Noted::default(),
            used: 0,
        }
    }
}

/// The `(node, owner)` of the strangers' mappings a look was told of: a few, and past them a sticky mark (five distinct strangers mapping the window
/// behind the cursor in one look is refusal enough, and nothing has to grow in a hold that cannot fail).
#[derive(Clone, Copy, Debug, Default)]
struct Noted {
    items: [(u64, u64); NOTED_MAX],
    n: usize,
    overflow: bool,
}

const NOTED_MAX: usize = 4;

impl Noted {
    fn is_empty(&self) -> bool {
        self.n == 0 && !self.overflow
    }

    fn add(&mut self, node: u64, owner: u64) {
        if self.items.iter().take(self.n).any(|&i| i == (node, owner)) {
            return;
        }
        match self.items.get_mut(self.n) {
            Some(place) => {
                *place = (node, owner);
                self.n = self.n.saturating_add(1);
            }
            None => self.overflow = true,
        }
    }
}

/// How many of the frames merges held back one `copy_sync_end` gives back (KW1).
pub const MERGED_HELD_SLICE: usize = 64;

/// What a store keeps that few families ever need, in one box so that the store's record holds one word (KT13): the stranger looks under way, a list
/// that grows with the calls that are making a check (OD292), and the frames merges hold back. Nothing is held when both are empty.
#[derive(Debug, Default)]
pub struct StrangerLooks {
    clock: u64,
    /// **For the model tests only**: a negative control that starts every look over at any mapping made, as OD291 did.
    restart_on_change: bool,
    looks: alloc::vec::Vec<StrangerLook>,
    /// Frames a merge dropped while a copy invalidation was pending and a mapping still named them (TLB2): the store's until no copy walk is pending
    /// (`copy_sync_end`), counted in `Vmos::detached`, charged to nobody (the merge gave the charge back).
    merged_held: alloc::vec::Vec<Pfn>,
}

impl StrangerLooks {
    /// The store's looks, made fallibly (a frame of its own: KT13).
    #[inline(never)]
    fn made() -> Option<crate::fbox::FBox<StrangerLooks>> {
        crate::fbox::FBox::try_new(StrangerLooks::default()).ok()
    }
}

/// What a look of the stranger check found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Strangers {
    /// A process of another job maps pages of the window.
    Found,
    /// None does (as far as the look has gone: the cursor passed every node).
    Clear,
    /// The budget ended: ask again.
    More,
    /// The budget ended and the store has no room to keep the look (the heap is out): NO_MEMORY, nothing changed.
    NoRoom,
}

/// The most VMOs one family holds at once (24 bits of index: `index + 1` is at most this) and the last generation of a family's slot (8 bits; the generation
/// after it is 0: a slot is reused for ever, VID2, OD415). Encodings of the low half of a family's VMO id, `tag << 32 | gen << 24 | index + 1`, which only
/// the kernel sees. The most VMOs is a bound of the encoding, not a limit anyone meets: the job's quotas (OD406) are reached first, long before 2^24 - 1 records
/// (more than 60 GiB of heap) exist. The generation is a fast path only: it rejects most stale ids before the uid compare, and the uid is what makes reuse
/// correct (VID1, CNT1).
pub const FAMILY_MAX_VMOS: usize = 0xff_ffff;
const FAMILY_GEN_MAX: u32 = 0xff;
/// Where a family's id keeps its generation: above the 24 bits of index.
const FAMILY_GEN_SHIFT: u32 = 24;

/// `Vmos::copy_state`'s flags and the shift of its count of walks under way.
const OWE_LOGGED: u32 = 1;
const OWE_REPLACED: u32 = 2;
const OWE_REFUSED: u32 = 4;
const SYNCING_SHIFT: u32 = 7;
/// Flags kept in `Vmos::copy_state` below the count of walks (so that three bools do not make the record a word longer: the family's cell has a byte
/// budget, `vmofam::FAMILY_CELL_BYTES`).
const F_ZERO_PINNED: u32 = 8;
const F_RECLAIM_DUE: u32 = 16;
const F_SWAP_DUE: u32 = 32;
/// The fault of this section flushes what it replaces before the section ends (`AddressSpace::handle_fault_flushed_in`, which sets and clears it).
const F_HOLDER_FLUSHES: u32 = 64;

/// One entry of a family's copy log (T335 (5), OD285): pages `first .. first + count` of VMO `node` became visible or were replaced (MM8), so a
/// translation of them in `node` or a node below it may show older contents; thread `tid` logged it and is the one that syncs it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CopyEntry {
    pub tid: u64,
    pub node: u64,
    /// The node's uid when the entry was logged (OD415): the entry outlives the section, and a node's id may name another VMO by the time it is taken
    /// (VID2), in which case the entry's pages are gone with the node and its walk is empty (`copy_walk_begin`).
    pub uid: u64,
    pub first: u64,
    pub count: u64,
}

/// One entry of a thread's run in the copy log (`CopyEntry` without the thread, which is the run's key).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct RunEntry {
    node: u64,
    uid: u64,
    first: u64,
    count: u64,
}

/// One thread's entries in a family's copy log (VID3, OD418 (1)): the first is kept inline (the common case is one entry, or a few that coalesce, and a run
/// is then one map entry and no allocation of its own), the rest in a vector. Never empty while it is in the map: the run goes with its last entry.
#[derive(Debug)]
struct CopyRun {
    head: RunEntry,
    rest: alloc::vec::Vec<RunEntry>,
}

impl CopyRun {
    fn one(e: RunEntry) -> CopyRun {
        CopyRun {
            head: e,
            rest: alloc::vec::Vec::new(),
        }
    }

    /// A run with no entry (the first thread's cell between two logs of the family).
    fn empty() -> CopyRun {
        CopyRun {
            head: RunEntry::default(),
            rest: alloc::vec::Vec::new(),
        }
    }

    fn is_empty(&self) -> bool {
        self.head.count == 0
    }

    /// The run is `e` alone (its vector's room is kept).
    fn set_only(&mut self, e: RunEntry) {
        self.head = e;
        self.rest.clear();
    }

    fn clear(&mut self) {
        self.head = RunEntry::default();
        self.rest.clear();
    }

    fn len(&self) -> usize {
        if self.is_empty() {
            0
        } else {
            self.rest.len().saturating_add(1)
        }
    }

    /// The run's newest entry.
    fn last_mut(&mut self) -> &mut RunEntry {
        match self.rest.last_mut() {
            Some(e) => e,
            None => &mut self.head,
        }
    }

    fn last(&self) -> RunEntry {
        self.rest.last().copied().unwrap_or(self.head)
    }

    /// Take the newest entry out; whether the run is empty now (the caller removes it).
    fn pop(&mut self) -> (RunEntry, bool) {
        match self.rest.pop() {
            Some(e) => (e, false),
            None => (self.head, true),
        }
    }

    fn entries(&self) -> impl Iterator<Item = RunEntry> + '_ {
        core::iter::once(self.head).chain(self.rest.iter().copied())
    }
}

/// What a family's copy log held for one thread when a write began (`Vmos::log_mark`): its number of entries and the newest one (a copy may have extended it),
/// to put it back as it was if the write is undone.
#[derive(Clone, Copy, Debug)]
struct LogMark {
    len: usize,
    last: Option<RunEntry>,
}

/// A family's copy log, by thread (VID3, OD418 (1)): a map from the thread that logged to its run, so a sync finds its own entries by one search and looks at
/// no other thread's. **The first thread's run lives in a cell of its own** (`one`, made by the first fault that logs and kept, as a vector's room was, so that the
/// steady state of a copy-on-write fault allocates nothing: the cell is 80 bytes, where a map's first chunks are over 2 KiB), and a second thread that logs while
/// the first has entries pending goes into an `FMap` (`more`) made then. A run in `one` that is empty has no thread; a run in `more` is never empty.
#[derive(Debug, Default)]
struct CopyLog {
    one: Option<crate::fbox::FBox<OneRun>>,
    more: Option<crate::fbox::FBox<crate::fmap::FMap<u64, CopyRun>>>,
}

#[derive(Debug)]
struct OneRun {
    tid: u64,
    run: CopyRun,
}

impl CopyLog {
    fn is_empty(&self) -> bool {
        self.one.as_ref().is_none_or(|o| o.run.is_empty())
            && self.more.as_ref().is_none_or(|m| m.is_empty())
    }

    #[inline(never)]
    fn run(&self, tid: u64) -> Option<&CopyRun> {
        match self.one.as_ref() {
            Some(o) if o.tid == tid && !o.run.is_empty() => Some(&o.run),
            _ => self.more.as_ref().and_then(|m| m.get(&tid)),
        }
    }

    #[inline(never)]
    fn run_mut(&mut self, tid: u64) -> Option<&mut CopyRun> {
        match self.one.as_mut() {
            Some(o) if o.tid == tid && !o.run.is_empty() => Some(&mut o.run),
            _ => self.more.as_mut().and_then(|m| m.get_mut(&tid)),
        }
    }

    /// Room for the next entry of `tid` (a new run, or one more in its vector), allocating only what the first logger of a family, a second thread's
    /// first entry, or a run that outgrows its vector needs. Nothing about the log changes if it says no.
    #[inline(never)]
    fn reserve(&mut self, tid: u64) -> Result<(), crate::fmap::NoMem> {
        use crate::fmap::NoMem;
        if let Some(run) = self.run_mut(tid) {
            return run.rest.try_reserve(1).map_err(|_| NoMem);
        }
        match self.one.as_ref() {
            None => {
                self.one = Some(
                    crate::fbox::FBox::try_new(OneRun {
                        tid: 0,
                        run: CopyRun::empty(),
                    })
                    .map_err(|_| NoMem)?,
                );
                Ok(())
            }
            Some(o) if o.run.is_empty() => Ok(()),
            Some(_) => {
                if self.more.is_none() {
                    self.more = Some(
                        crate::fbox::FBox::try_new(crate::fmap::FMap::new()).map_err(|_| NoMem)?,
                    );
                }
                match self.more.as_mut() {
                    Some(m) if m.has_room(1) => Ok(()),
                    Some(m) => m.reserve(1),
                    None => Err(NoMem),
                }
            }
        }
    }

    /// Log `e` for `tid` (after `reserve`): it extends the thread's newest entry when it is the same node and follows it.
    #[inline(never)]
    fn log(&mut self, tid: u64, node: (u64, u64), page: u64) {
        let e = RunEntry {
            node: node.0,
            uid: node.1,
            first: page,
            count: 1,
        };
        if let Some(run) = self.run_mut(tid) {
            let l = run.last_mut();
            if l.node == e.node && l.uid == e.uid && l.first.saturating_add(l.count) == page {
                l.count = l.count.saturating_add(1);
            } else {
                run.rest.push(e);
            }
            return;
        }
        match self.one.as_mut() {
            Some(o) if o.run.is_empty() => {
                o.tid = tid;
                o.run.set_only(e);
            }
            _ => {
                if let Some(m) = self.more.as_mut() {
                    m.insert_reserved(tid, CopyRun::one(e)).reserved();
                }
            }
        }
    }

    /// Take the newest entry of `tid`'s run out; the run goes with its last.
    #[inline(never)]
    fn take(&mut self, tid: u64) -> Option<RunEntry> {
        if let Some(o) = self
            .one
            .as_mut()
            .filter(|o| o.tid == tid && !o.run.is_empty())
        {
            let (e, empty) = o.run.pop();
            if empty {
                o.run.clear();
            }
            return Some(e);
        }
        let m = self.more.as_mut()?;
        let (e, empty) = m.get_mut(&tid)?.pop();
        if empty {
            m.remove(&tid);
        }
        Some(e)
    }

    /// Put `tid`'s run back as `mark` saw it (a refused write).
    #[inline(never)]
    fn unwind(&mut self, tid: u64, mark: LogMark) {
        if mark.len == 0 {
            if self
                .one
                .as_ref()
                .is_some_and(|o| o.tid == tid && !o.run.is_empty())
            {
                if let Some(o) = self.one.as_mut() {
                    o.run.clear();
                }
            } else if let Some(m) = self.more.as_mut() {
                m.remove(&tid);
            }
            return;
        }
        if let Some(run) = self.run_mut(tid) {
            run.rest.truncate(mark.len.saturating_sub(1));
            if let Some(was) = mark.last {
                *run.last_mut() = was;
            }
        }
    }

    /// The runs, thread by thread.
    fn runs(&self) -> impl Iterator<Item = (u64, &CopyRun)> + '_ {
        self.one
            .iter()
            .filter(|o| !o.run.is_empty())
            .map(|o| (o.tid, &o.run))
            .chain(
                self.more
                    .iter()
                    .flat_map(|m| m.iter().map(|(&t, r)| (t, r))),
            )
    }
}

/// The pager of a `PagerNeed` that is not a pager's page but a walk's fence (T335 slice C): a kernel copy or call that met `FaultError::Fenced` posts
/// `PagerNeed { pager: FENCE_PAGER, vmo, page: the VMO's end counter as it was then, pages: 1 }` (`Vmo::ended`, NR2), and the kernel, instead of asking a pager, waits for the
/// VMO's hold to end (the counter to move) and makes the call again. No pager has this id (pager ids count up from 1).
pub const FENCE_PAGER: u32 = u32::MAX;

/// The pager of a `PagerNeed` that says a **bounded look's budget ended** (ASF1, OD291: `Vmos::strangers_check` answered `More`): the call was refused
/// with nothing changed and its look kept in the family's store, and the kernel makes the call again after a preemption point, so that the caller never
/// sees it. No pager has this id either.
pub const LOOK_PAGER: u32 = u32::MAX - 1;

/// The pager of a `PagerNeed` that says a call was **held off by another call in flight on the address space** (NR5): an unmap, a protect or a REPLACE met a range
/// that an unmap or a REPLACE holds. `PagerNeed::space_op` makes it; the kernel sleeps on the holder's list, lending it the priority, and makes the call again.
/// No pager has this id either.
pub const SPACE_OP_PAGER: u32 = u32::MAX - 2;

/// The pager of a `PagerNeed` that says a call's step met a word that other threads keep storing to (NR9, `PagerNeed::settle`): the kernel passes a preemption point and
/// makes the call again, ending it on a kill, an interrupt or the deadline the need carries. No pager has this id either.
pub const SETTLE_PAGER: u32 = u32::MAX - 3;

/// The pager of the `PagerNeed::stale` mark (NR9): taken by the call's own rounds, never waited for. No pager has this id either.
pub const STALE_PAGER: u32 = u32::MAX - 4;

/// Set when `Vmos::need` holds a page a pager must supply: the kernel looks here after every call, so the common case costs one load and no lock.
pub static PAGER_NEED_PENDING: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

/// What a pager is told when a page of one of its VMOs goes dirty and it has not been told since it last asked (`Vmos::take_notice`): the request
/// message of kind `abi::pager::WRITEBACK`, with the VMO's key and the first run of dirty pages (the pager queries for the rest).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DirtyNotice {
    pub pager: u64,
    pub vmo: VmoRef,
    pub key: u64,
    pub page: u64,
    pub pages: u64,
}

/// The part of a region `AddressSpace::age_span` looks at: the region's start and first VMO page, the leaf the mask is over (`first`), and the pages
/// `lo .. hi` of the VMO inside both.
struct AgeSpan {
    start: u64,
    vmo_page: u64,
    first: u64,
    mask: u64,
    lo: u64,
    hi: u64,
}

/// What a page table shows for an access (`AddressSpace::leaf_seen`): no translation, one that does not allow the access, one that does but whose accessed
/// flag is clear (an aged page, T321), or one that does.
enum Seen {
    Absent,
    Wrong,
    Aged,
    Fine,
}

/// What one step of the reclaim sweep found (`Vmos::reclaim_scan`, T321): the pager's VMO, the page number of its leaf's slot 0, the clean pages aged (a mask
/// over the leaf's slots from `base`) and the first run of victims, `(first page, end page)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReclaimPick {
    pub vmo: VmoRef,
    pub base: u64,
    pub aged: u64,
    pub run: Option<(u64, u64)>,
}

impl ReclaimPick {
    /// The victims as a mask over the leaf's slots (0 when there is no run).
    pub fn victims(&self) -> u64 {
        let Some((a, b)) = self.run else {
            return 0;
        };
        let (lo, hi) = (a.saturating_sub(self.base), b.saturating_sub(self.base));
        let upto = u64::MAX
            .checked_shr(64u32.saturating_sub(hi.min(64) as u32))
            .unwrap_or(0);
        let below = u64::MAX
            .checked_shr(64u32.saturating_sub(lo.min(64) as u32))
            .unwrap_or(0);
        upto & !below
    }
}

/// The DMA pages one store holds, and the budget they are reserved in: the machine's, shared by every family (`share_dma_budget`; `Vmos::new`, the host's one
/// store, makes one of its own). A store with none (a family's before the holder shares one) reserves nothing: a DMA build in it is refused.
#[derive(Default)]
struct DmaHold {
    pages: u64,
    shared: Option<alloc::sync::Arc<DmaBudget>>,
}

impl DmaHold {
    fn cap(&self) -> u64 {
        self.shared.as_deref().map_or(0, DmaBudget::cap)
    }

    fn set_cap(&self, pages: u64) {
        if let Some(b) = self.shared.as_deref() {
            b.set_cap(pages);
        }
    }

    fn reserve(&self, pages: u64) -> bool {
        self.shared.as_deref().is_some_and(|b| b.reserve(pages))
    }

    fn release(&self, pages: u64) {
        if let Some(b) = self.shared.as_deref() {
            b.release(pages);
        }
    }

    /// `pages` of this store's DMA VMOs are gone: its count falls and the budget has them back.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: the count was raised by exactly these pages when the VMO was built
    fn give_back(&mut self, pages: u64) {
        self.pages -= pages;
        self.release(pages);
    }
}

/// The pages DMA VMOs may hold together over the whole machine (PL8, the backstop), reserved and given back with atomics (ODV3): every family's store holds
/// the same budget, so a build's room is taken in one step and no lock of another family is needed to read what the others hold.
pub struct DmaBudget {
    total: crate::sync::AtomicU64,
    cap: crate::sync::AtomicU64,
}

impl Default for DmaBudget {
    fn default() -> DmaBudget {
        DmaBudget::new(abi::limits::MAX_DMA_TOTAL_PAGES)
    }
}

impl DmaBudget {
    /// A budget of `cap` pages with none reserved.
    pub fn new(cap: u64) -> DmaBudget {
        DmaBudget {
            total: crate::sync::AtomicU64::new(0),
            cap: crate::sync::AtomicU64::new(cap),
        }
    }

    /// The most pages DMA VMOs may hold together.
    pub fn cap(&self) -> u64 {
        self.cap.load(crate::sync::Ordering::Acquire)
    }

    /// Set the cap (boot, or a test).
    pub fn set_cap(&self, pages: u64) {
        self.cap.store(pages, crate::sync::Ordering::Release);
    }

    /// The pages reserved now.
    pub fn reserved(&self) -> u64 {
        self.total.load(crate::sync::Ordering::Acquire)
    }

    /// Reserve `pages` if they fit under the cap, in one atomic step: whether they were.
    #[cfg(not(feature = "fault-dma-share-snapshot"))]
    pub fn reserve(&self, pages: u64) -> bool {
        let cap = self.cap();
        let mut seen = self.total.load(crate::sync::Ordering::Acquire);
        loop {
            let Some(next) = seen.checked_add(pages).filter(|&n| n <= cap) else {
                return false;
            };
            match self.total.compare_exchange(
                seen,
                next,
                crate::sync::Ordering::AcqRel,
                crate::sync::Ordering::Acquire,
            ) {
                Ok(_) => return true,
                Err(now) => seen = now,
            }
        }
    }

    /// Negative control: the room is read, compared and added in separate steps (a snapshot of the total, as the old per-family share was).
    #[cfg(feature = "fault-dma-share-snapshot")]
    pub fn reserve(&self, pages: u64) -> bool {
        let seen = self.total.load(crate::sync::Ordering::Acquire);
        if pages > self.cap().saturating_sub(seen) {
            return false;
        }
        self.total.fetch_add(pages, crate::sync::Ordering::AcqRel);
        true
    }

    /// Give `pages` back.
    pub fn release(&self, pages: u64) {
        self.total.fetch_sub(pages, crate::sync::Ordering::AcqRel);
    }
}

impl Vmos {
    pub fn new() -> Vmos {
        let mut v = Vmos::default();
        v.dma.shared = Some(alloc::sync::Arc::new(DmaBudget::default()));
        v
    }

    /// The store of one family (T305 B): its ids carry `tag` (never 0) in their high 32 bits, its regions keep `key`, and a read of a page nobody
    /// committed shows `zero` (the holder's shared zero frame, pinned: a family never frees it) when there is one. Allocates nothing: its first
    /// chunk is made by the first `reserve_one`. The DMA backstop is the holder's (`share_dma_budget`).
    pub fn new_family(tag: u32, key: u64, zero: Option<Pfn>) -> Vmos {
        debug_assert!(tag != 0, "a family's tag is never 0");
        Vmos {
            slots: SlotTable {
                chunk: FAMILY_CHUNK as u32,
                tag,
                ..SlotTable::default()
            },
            zero,
            copy_state: if zero.is_some() { F_ZERO_PINNED } else { 0 },
            fam_key: key,
            ..Vmos::default()
        }
    }

    /// Is flag `f` (`F_*`) of `copy_state` set?
    fn bit(&self, f: u32) -> bool {
        self.copy_state & f != 0
    }

    /// Set or clear flag `f` of `copy_state`.
    fn set_bit(&mut self, f: u32, on: bool) {
        if on {
            self.copy_state |= f;
        } else {
            self.copy_state &= !f;
        }
    }

    /// The next `n` uids (1 or 2) for the host tests' and the boot helpers' stores (`Vmos::new`), from one counter of the process that starts at 1 (so
    /// that two stores of a test never give one uid twice). The VMOs of a family take theirs from the holder's `MemAccess::uids`, one counter over every
    /// family (CNT1), never from here. (A static, not a field: the store's record stays within its size class, OD285 (12).)
    pub fn host_uids(&self, n: u64) -> u64 {
        // (`&self`: a test writes `vmos.create_in(jobs, pages, job, vmos.host_uids(1))`)
        HOST_UIDS.fetch_add(n, core::sync::atomic::Ordering::Relaxed)
    }

    /// **A model hook, never called by the kernel**: VMO `id` has uid `uid` from now on, as a VMO made in its place will once places are made again (VID2). The
    /// tests of what a walk or a log keeps across sections use it to put a different VMO where the one they kept was.
    #[doc(hidden)]
    pub fn reissue_uid(&mut self, id: u64, uid: u64) {
        if let Some(mut v) = Self::vmo_in(&mut self.slots, id) {
            v.uid = uid;
        }
    }

    /// The uid of VMO `id` (`None`: gone).
    pub fn uid(&self, id: u64) -> Option<u64> {
        self.vmo(id).map(|v| v.uid)
    }

    /// `id` as a `VmoRef`, for a record made inside the section that holds the VMO (a need, a notice, a pick): `NONE`'s uid when it is gone.
    pub fn vr(&self, id: u64) -> VmoRef {
        VmoRef {
            id,
            uid: self.uid(id).unwrap_or(0),
        }
    }

    /// The `VmoRef` of the live VMO `id` (`None`: gone): for a holder that made the VMO's id and so knows it is the one it means (host tests).
    pub fn vref(&self, id: u64) -> Option<VmoRef> {
        self.vmo(id).map(|v| VmoRef { id, uid: v.uid })
    }

    /// The tag of this family's store (0: a store of every VMO).
    pub fn family_tag(&self) -> u32 {
        self.slots.tag
    }

    /// The key the holder gave this family (`new_family`).
    pub fn family_key(&self) -> u64 {
        self.fam_key
    }

    /// The tag of the family an id names (its high 32 bits; 0 for an id of a store of every VMO).
    pub fn tag_of(id: u64) -> u32 {
        (id >> 32) as u32
    }

    /// Is this store a single family's (it leaves the kernel's flags alone)?
    fn is_family(&self) -> bool {
        self.slots.tag != 0
    }

    /// The id of the VMO in slot `i` at generation `gen`.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: i < FAMILY_MAX_VMOS in a family (reserve_n refuses more), < 2^32 otherwise; gen <= FAMILY_GEN_MAX in a family
    fn id_at(&self, i: usize, gen: u32) -> u64 {
        if self.is_family() {
            (u64::from(self.slots.tag) << 32)
                | (u64::from(gen) << FAMILY_GEN_SHIFT)
                | (i as u64 + 1)
        } else {
            (u64::from(gen) << 32) | (i as u64 + 1)
        }
    }

    /// Set or clear one of the kernel's flags (`DRAIN_PENDING`, `PAGER_NEED_PENDING`): a store of every VMO keeps them; a family's
    /// leaves them to the holder of the families, which knows whether another family still has work (T305 B).
    fn flag(&self, flag: &core::sync::atomic::AtomicBool, value: bool) {
        if !self.is_family() {
            flag.store(value, core::sync::atomic::Ordering::Release);
        }
    }

    /// The last generation a slot has: the next is 0 (the generation wraps, VID2).
    fn gen_max(&self) -> u32 {
        if self.is_family() {
            FAMILY_GEN_MAX
        } else {
            u32::MAX
        }
    }

    /// Make room for one more VMO, in memory: after `Ok`, `create`, `create_in` and `create_physical` do not allocate for their
    /// own bookkeeping, and destroying any VMO never does (KT9).
    pub fn reserve_one(&mut self) -> Result<(), abi::status::Status> {
        self.reserve_n(1)
    }

    /// `reserve_one` for `n` VMOs at once (a SNAPSHOT child makes two: itself and the hidden node).
    /// The free list needs no room (it is threaded through the free slots), so the slot table's chunk ahead is all there is to make.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: slots.len() <= FAMILY_MAX_VMOS in a family; n is 1 or 2
    pub fn reserve_n(&mut self, n: usize) -> Result<(), abi::status::Status> {
        // (a family's ids have 24 bits for the slot: a family that would need a slot past them is refused, unless a free slot is there)
        // (the free slots count: `place` takes one before it grows the table, so a table at the bound with one free slot still has no room for two)
        // (`n` is 1 or 2: the first two free slots are all that is looked at)
        let free = match (self.free_head as usize).checked_sub(1) {
            None => 0,
            Some(i) => 1 + usize::from(self.slots.get(i).is_some_and(|s| s.free_next != 0)),
        };
        if self.is_family() && self.slots.len() + n > self.slots.bound() + free {
            return Err(abi::status::Status::NoMemory);
        }
        self.slots.try_reserve(n)
    }

    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: the index is below 2^32 (slots are bounded by the object quota)
    fn place(&mut self, vmo: Vmo) -> VmoRef {
        let uid = vmo.uid;
        // (the VMO is moved into its slot, not wrapped in a temporary first: it is a quarter of a KiB, KT13)
        let i = match self.pop_free() {
            Some(i) => i,
            None => self.new_slot(),
        };
        self.live = self.live.saturating_add(1);
        let Some(slot) = self.slots.get_mut(i) else {
            return VmoRef::NONE; // (not reached: `i` is a slot)
        };
        let _ = slot.vmo.insert(vmo);
        let gen = slot.gen;
        // (a node made: a lookup that passed where it is now could pass through it, VID4)
        self.slots.shape = self.slots.shape.saturating_add(1);
        VmoRef {
            id: self.id_at(i, gen),
            uid,
        }
    }

    /// A new empty slot at the end of the table (its room was reserved: `reserve_one`), and its index.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: the table is not empty after the push
    #[inline(never)]
    fn new_slot(&mut self) -> usize {
        self.slots.push_vacant(self.first_gen);
        self.slots.len() - 1
    }

    /// **A model hook, never called by the kernel** (VID2 review): a family's table holds at most `n` slots (at most `FAMILY_MAX_VMOS`), so the refusal at the
    /// bound of the ids (`reserve_n`) is reached with a few VMOs and not 2^24.
    #[doc(hidden)]
    pub fn set_slot_bound(&mut self, n: usize) {
        self.slots.bound = u32::try_from(n.min(FAMILY_MAX_VMOS)).unwrap_or(0);
    }

    /// For tests (CNT1; `ff=vmogen` in the kernel): slots made from now on start at generation `gen` (at most the store's last, 8 bits in a
    /// family's), so the wrap of an exhausted slot is reached at its first reuse.
    pub fn set_first_generation(&mut self, gen: u32) {
        self.first_gen = gen.min(self.gen_max());
    }

    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: the index was bounds-checked by `get`
    #[inline]
    fn slot_index(&self, id: u64) -> Option<usize> {
        let (index, gen) = self.slots.id_parts(id)?;
        let s = self.slots.get(index)?;
        (s.vmo.is_some() && s.gen == gen).then_some(index)
    }

    /// The VMO `id` names. One look at the slot (the per-page lookups of a fault call it for each node of a family, so it is inlined into
    /// them: KT5, `count_page_fault_fresh_page`).
    #[inline]
    fn vmo(&self, id: u64) -> Option<&Vmo> {
        let (index, gen) = self.slots.id_parts(id)?;
        let s = self.slots.get(index)?;
        if s.gen != gen {
            return None;
        }
        s.vmo.as_ref()
    }

    /// The VMO of `id` for modification, on the slot table alone, so that the caller can still use the other fields (the job ledger) while it holds the VMO.
    /// **The one way to a VMO mutably** (VID4): the guard bumps the family's shape counter when the borrow ends if the node's entries, link or `inherit` changed
    /// (`VmoMut`), so a site that changes what a lookup sees cannot forget to say so.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: as `slot_index`
    fn vmo_in(slots: &mut SlotTable, id: u64) -> Option<VmoMut<'_>> {
        let (index, gen) = slots.id_parts(id)?;
        let (s, shape) = slots.get_mut_shaped(index)?;
        if s.gen != gen {
            return None;
        }
        let v = s.vmo.as_mut()?;
        Some(VmoMut { v, shape })
    }

    /// Take the VMO `id` names out of its slot and drop it (`take` in a frame of its own, so that its caller holds no copy of a `Vmo`: KT13).
    /// Whether there was one.
    #[inline(never)]
    fn discard(&mut self, id: u64) -> bool {
        self.take(id).is_some()
    }

    /// The pages of a VMO that went at once (`release_last`): the pages it was charged for and the index's leaves (the floor included) credited, the job's
    /// use of it, and the frames' references.
    #[inline(never)]
    fn free_committed<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        jobs: &mut dyn JobsAt,
        job: JobId,
        slot_i: usize,
        (charge, floor): (u64, u64),
    ) {
        let mut committed = self.take_index(slot_i);
        // (STR5: the pages a writer paid for go back to the writer, and the blocks that recorded them with their bytes; the VMO's own job gets back the rest)
        let mut elsewhere = 0u64;
        {
            let l = jobs.ledger();
            let mut run = payer::DirtyRun::new();
            committed.drain_payers(
                |who| {
                    run.give(l, who);
                    elsewhere = elsewhere.saturating_add(1);
                },
                |owner| payer::give_up_block(l, owner),
            );
            run.settle(l);
        }
        jobs.ledger()
            .credit(job, Resource::Pages, charge.saturating_sub(elsewhere));
        // (the index: one charge per leaf it still holds, holes included, and never fewer than the floor)
        jobs.ledger().credit(
            job,
            Resource::KernelBytes,
            (committed.leaf_count() as u64)
                .max(floor)
                .saturating_mul(crate::pagemap::LEAF_BYTES),
        );
        jobs.ledger().release(job);
        committed.drain_entries(
            |pfn| {
                let dropped = mm.db.dec(pfn);
                debug_assert!(
                    dropped.is_ok(),
                    "a committed page holds the VMO's reference"
                );
            },
            // (T324: the slot of a page that goes with its VMO goes back to its area)
            |slot| {
                jobs.machine().swap().free(slot);
            },
        );
    }

    /// The page index of the VMO in slot `i` (whose id `end_slot` ended); the rest of the VMO is dropped where it is (no copy of it in a frame:
    /// KT13). An empty index if the slot holds none (not reached).
    #[inline(never)]
    fn take_index(&mut self, i: usize) -> PageMap {
        let Some(s) = self.slots.get_mut(i) else {
            return PageMap::new();
        };
        let committed = s
            .vmo
            .as_mut()
            .map(|v| v.committed.take_all())
            .unwrap_or_default();
        s.vmo = None;
        committed
    }

    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: the index came from `slot_index`
    fn take(&mut self, id: u64) -> Option<Vmo> {
        let i = self.end_slot(id)?;
        let v = self.slots.get_mut(i).and_then(|s| s.vmo.take());
        self.free_slot(i);
        v
    }

    /// Make the id of the VMO in `id`'s slot invalid (its generation moves on) and count it gone; the VMO is still in the slot, for the caller to
    /// take, and the slot is not free yet (`free_slot`). The slot's index. The generation wraps to 0 after its last (VID2: a place is reused, and the
    /// uid of every holder's `VmoRef` is what tells the VMO that was here from the one that is). (No VMO is moved here: a frame holds a copy of a VMO at
    /// most once, KT13.)
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: the index came from `slot_index`; the generation is below gen_max when incremented
    fn end_slot(&mut self, id: u64) -> Option<usize> {
        let i = self.slot_index(id)?;
        let gen_max = self.gen_max();
        // (a node freed: its id names nothing now, VID4)
        self.slots.shape = self.slots.shape.saturating_add(1);
        let slot = &mut self.slots[i];
        // (VID2, OD415: a slot at the end of its generations (32 bits; 8 in a family's store) goes on to the first, and is reused like any other)
        slot.gen = if slot.gen >= gen_max { 0 } else { slot.gen + 1 };
        self.live = self.live.saturating_sub(1);
        Some(i)
    }

    /// Put slot `i` (empty, not dying) on the free list: always, whatever its generation (VID2).
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: slot indices fit u32 with one to spare (bounded by the object quota)
    fn free_slot(&mut self, i: usize) {
        let head = self.free_head;
        if let Some(slot) = self.slots.get_mut(i) {
            debug_assert!(
                slot.vmo.is_none() && slot.dying.is_none(),
                "a free slot is empty"
            );
            slot.free_next = head;
            self.free_head = i as u32 + 1;
        }
    }

    /// Take the first slot off the free list: its index.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: free_head - 1 is a slot of the table (a free slot is never removed from it)
    fn pop_free(&mut self) -> Option<usize> {
        let i = (self.free_head as usize).checked_sub(1)?;
        let slot = self.slots.get_mut(i);
        debug_assert!(
            slot.as_ref()
                .is_some_and(|s| s.vmo.is_none() && s.dying.is_none()),
            "the free list's head is an empty slot of the table"
        );
        let slot = slot?;
        self.free_head = core::mem::replace(&mut slot.free_next, 0);
        Some(i)
    }

    // ---- the lists of mappings (T207 ML1): kept by `AddressSpace`, which calls these with its own owner id ----

    /// Room for one more entry in `id`'s list of mappings, before the caller changes anything (class R: `Err` is no memory, or no such VMO).
    fn maps_reserve(&mut self, id: u64) -> Result<(), ()> {
        let mut v = Self::vmo_in(&mut self.slots, id).ok_or(())?;
        v.maps.reserve(1).map_err(|_| ())
    }

    /// Record a region (after `maps_reserve`). `meter` is the job of the space that maps it (`AddressSpace::set_meter`): the stranger looks under way
    /// that have gone by the node hear of it here (`look_note`).
    ///
    /// `Err` only when the room `maps_reserve` made was not there: the entry is **not** recorded and nothing else changes (the counts and the look are
    /// after the insert), so the caller, which has not recorded the region either, or takes it back, stays consistent. The room is there when the
    /// caller holds one section from its `maps_reserve` to here (`map_region_obj`, `split_at`: the store is `&mut` throughout, and nothing between
    /// the two touches this VMO's list); across sections it is not (`replace_swap_in` reserves again in its own section).
    fn maps_insert(
        &mut self,
        id: u64,
        key: (u64, u64),
        m: MapRef,
        meter: Option<JobId>,
    ) -> Result<(), falloc::NoMemory> {
        let mut note = false;
        if let Some(mut v) = Self::vmo_in(&mut self.slots, id) {
            let old = v.maps.insert_reserved(key, m)?;
            if let Some(old) = old {
                v.exec_maps = v.exec_maps.saturating_sub(u32::from(old.executable()));
                v.write_maps = v.write_maps.saturating_sub(u32::from(old.writable()));
            }
            v.exec_maps = v.exec_maps.saturating_add(u32::from(m.executable()));
            v.write_maps = v.write_maps.saturating_add(u32::from(m.writable()));
            v.view_counts(old, Some(m));
            note = old.is_some_and(|o| o.viewed());
        }
        if note {
            self.file_note(id);
        }
        self.max_owner = self.max_owner.max(key.0);
        if self.stranger_looks.is_some() {
            self.look_note(id, key.0, m, meter);
        }
        Ok(())
    }

    fn maps_remove(&mut self, id: u64, key: (u64, u64)) {
        let mut viewed = false;
        if let Some(mut v) = Self::vmo_in(&mut self.slots, id) {
            if let Some(m) = v.maps.remove(&key) {
                v.exec_maps = v.exec_maps.saturating_sub(u32::from(m.executable()));
                v.write_maps = v.write_maps.saturating_sub(u32::from(m.writable()));
                v.view_counts(Some(m), None);
                viewed = m.viewed();
            }
            // (the room the list's vectors kept goes too: a VMO that was mapped many times holds what its regions pay for, T254)
            v.maps.trim();
        }
        if viewed {
            // (STR7: the count of the file's holders fell, in this section: the last one's end tells its maker)
            self.file_note(id);
        }
    }

    /// The region at `key` was made from a File of VMO `id` (STR7): the file's `outside` counts it, and `exec_out` and `write_out` if its ceiling `max` allows it to. `false` (and nothing counted) for
    /// a VMO with no file record or an entry already counted or not there: the region is then not marked as viewed either.
    pub fn maps_set_view(&mut self, id: u64, key: (u64, u64), max: Perms) -> bool {
        let Some(mut v) = Self::vmo_in(&mut self.slots, id) else {
            return false;
        };
        if v.file.is_none() {
            return false;
        }
        let Some(old) = v.maps.get(&key).copied() else {
            return false;
        };
        if old.viewed() {
            return false;
        }
        let new = old.with_view(true, max);
        if let Some(e) = v.maps.get_mut(&key) {
            *e = new;
        }
        v.view_counts(Some(old), Some(new));
        true
    }

    /// A region's window changed: its page count (a split's lower half, a merge's union).
    fn maps_set_pages(&mut self, id: u64, key: (u64, u64), pages: u64) {
        if let Some(mut v) = Self::vmo_in(&mut self.slots, id) {
            if let Some(m) = v.maps.get_mut(&key) {
                m.set_pages(pages);
            }
        }
    }

    /// A region's permissions changed (`protect`): whether it allows writing and executing now.
    fn maps_set_perms(&mut self, id: u64, key: (u64, u64), writable: bool, exec: bool) {
        // (a permission change keeps the view bits: the file's counts go by the ceiling, which it does not change)
        if let Some(mut v) = Self::vmo_in(&mut self.slots, id) {
            if let Some(m) = v.maps.get_mut(&key) {
                let (was_x, was_w) = (m.executable(), m.writable());
                let before = *m;
                m.set_perms(writable, exec);
                let after = *m;
                v.exec_maps = v
                    .exec_maps
                    .saturating_add(u32::from(exec))
                    .saturating_sub(u32::from(was_x));
                v.write_maps = v
                    .write_maps
                    .saturating_add(u32::from(writable))
                    .saturating_sub(u32::from(was_w));
                v.view_counts(Some(before), Some(after));
            }
        }
    }

    /// A region's start moved up inside its own gap (a teardown cuts it from the front): the same entry under a new base, allocating nothing.
    fn maps_rekey(&mut self, id: u64, old: (u64, u64), new: (u64, u64)) {
        if let Some(mut v) = Self::vmo_in(&mut self.slots, id) {
            v.maps.rekey(&old, new);
        }
    }

    fn maps_shift(&mut self, id: u64, owner: u64, old: u64, new: u64, m: MapRef) {
        if let Some(mut v) = Self::vmo_in(&mut self.slots, id) {
            if v.maps.rekey(&(owner, old), (owner, new)) {
                if let Some(e) = v.maps.get_mut(&(owner, new)) {
                    let (was_x, was_w) = (e.executable(), e.writable());
                    let before = *e;
                    *e = m;
                    v.exec_maps = v
                        .exec_maps
                        .saturating_add(u32::from(m.executable()))
                        .saturating_sub(u32::from(was_x));
                    v.write_maps = v
                        .write_maps
                        .saturating_add(u32::from(m.writable()))
                        .saturating_sub(u32::from(was_w));
                    v.view_counts(Some(before), Some(m));
                }
            }
        }
    }

    /// Does a mapping by a process whose job is not `job` show pages `first .. first + pages` of VMO `id`, in `id` or any node below it (V4: a PRIVATE
    /// child shows its source's pages through its own mappings)? `job_of` names the job of an owner (a process id); an owner it does not know has no
    /// mapping to speak of. Reads the lists of mappings only, so it needs no address-space lock. Allocates nothing. **The whole answer in one go** (the
    /// host tests' and models' form, and the reference of `strangers_check`): the kernel's calls use `strangers_check`, a bounded look a section.
    pub fn maps_other_job(
        &self,
        id: u64,
        first: u64,
        pages: u64,
        job: JobId,
        job_of: &dyn Fn(u64) -> Option<JobId>,
    ) -> bool {
        self.maps_other_job_in(id, (first, pages), (job, false), job_of)
    }

    /// `maps_other_job` for a cut of a file's content size (STR24): the mappings made through a File are passed over (`StrangerKey::plain`).
    pub fn maps_other_job_plain(
        &self,
        id: u64,
        (first, pages): (u64, u64),
        job: JobId,
        job_of: &dyn Fn(u64) -> Option<JobId>,
    ) -> bool {
        self.maps_other_job_in(id, (first, pages), (job, true), job_of)
    }

    /// `maps_other_job`, with `plain` (see `StrangerKey`).
    fn maps_other_job_in(
        &self,
        id: u64,
        (first, pages): (u64, u64),
        (job, plain): (JobId, bool),
        job_of: &dyn Fn(u64) -> Option<JobId>,
    ) -> bool {
        let key = StrangerKey {
            id: VmoRef {
                id,
                uid: self.uid(id).unwrap_or(0),
            },
            first,
            pages,
            job,
            plain,
        };
        let mut cur = StrangerCursor::default();
        loop {
            match self.strangers_step(&key, &mut cur, usize::MAX, job_of) {
                Strangers::Found => return true,
                Strangers::Clear => return false,
                Strangers::More | Strangers::NoRoom => {}
            }
        }
    }

    /// One look of the stranger check (V1, `maps_other_job`'s question) at **no more than `budget` units** (a move of the subtree cursor, an entry looked
    /// at; KW1, ASF1, OD291): the nodes below `key.id` in pre-order (`pre_next`: no scan of the family's slots, no climb per node), for each its entries that show the
    /// window. `More`: the budget ended, and the cursor says where to go on. A cursor whose node went starts the look again, and **after two restarts the look
    /// finishes in one hold** (bounded by the subtree's nodes and entries, OD418 (3)), so no change of the family keeps it from ending.
    pub fn strangers_step(
        &self,
        key: &StrangerKey,
        cur: &mut StrangerCursor,
        budget: usize,
        job_of: &dyn Fn(u64) -> Option<JobId>,
    ) -> Strangers {
        let mut left = if cur.pre.restarts >= RESTARTS_BEFORE_ONE_HOLD {
            u64::MAX
        } else {
            u64::try_from(budget).unwrap_or(u64::MAX)
        };
        let end = key.first.saturating_add(key.pages);
        let start = left;
        let r = self.strangers_run(key, cur, &mut left, job_of, end);
        cur.work = cur.work.saturating_add(start.saturating_sub(left));
        r
    }

    /// `strangers_step`'s loop (a frame of its own: KT13).
    #[inline(never)]
    fn strangers_run(
        &self,
        key: &StrangerKey,
        cur: &mut StrangerCursor,
        left: &mut u64,
        job_of: &dyn Fn(u64) -> Option<JobId>,
        end: u64,
    ) -> Strangers {
        loop {
            if cur.in_node {
                match self.stranger_node(key, cur, left, job_of) {
                    Some(Strangers::Found) => return Strangers::Found,
                    Some(_) => return Strangers::More,
                    None => {}
                }
                cur.in_node = false;
                cur.after = None;
            }
            if *left == 0 {
                return Strangers::More;
            }
            let before = cur.pre.restarts;
            let step = self.pre_next(key.id, end, &mut cur.pre, left);
            if cur.pre.restarts != before {
                // (the node the cursor stood on went: whatever it had looked at in it is not the new node's)
                cur.in_node = false;
                cur.after = None;
            }
            match step {
                PreStep::Node(id, uid, base) => {
                    // (a node with no mapping, a hidden one included, has no entry to look at; one that starts at or past the window's end shows none of it)
                    let mapped = self
                        .vmo(id)
                        .filter(|v| v.uid == uid)
                        .is_some_and(|v| !v.maps.is_empty());
                    if mapped && base < end {
                        cur.in_node = true;
                        cur.after = None;
                    }
                }
                PreStep::End => return Strangers::Clear,
                PreStep::More => return Strangers::More,
            }
        }
    }

    /// `strangers_step`'s look at the entries of the node the cursor stands on: `None` when they are all looked at (or the node went), `Found`, or `More`
    /// when the budget `left` ends inside it (the cursor keeps the entry). A frame of its own (KT13).
    #[inline(never)]
    fn stranger_node(
        &self,
        key: &StrangerKey,
        cur: &mut StrangerCursor,
        left: &mut u64,
        job_of: &dyn Fn(u64) -> Option<JobId>,
    ) -> Option<Strangers> {
        let v = self.vmo(cur.pre.node).filter(|v| v.uid == cur.pre.uid)?;
        let end = key.first.saturating_add(key.pages);
        let base = cur.pre.base;
        if end <= base {
            return None;
        }
        let window = (key.first.saturating_sub(base), end.saturating_sub(base));
        Self::strangers_entries(key, v, window, cur, left, job_of)
    }

    /// Does node `id` reach a root by its parent links within the family's node count (no cycle)? (`audit_families`.) A frame of its own (KT13).
    #[inline(never)]
    fn reaches_root(&self, id: u64) -> bool {
        let mut left = usize::try_from(self.live)
            .unwrap_or(usize::MAX)
            .saturating_add(1);
        let Some(mut at) = self.chain_start(id, 0, None) else {
            return true;
        };
        // (`Node(0)` is no node: the climb goes to the root, a link a unit)
        !matches!(
            self.chain_find(&mut at, ChainGoal::Node(0), &mut left),
            ChainStep::More
        )
    }

    /// **The scan of the family's slots** (VID4, OD418 (3)): the walk that restarted from the root twice (`RESTARTS_BEFORE_ONE_HOLD`) goes on in the order of the slots, which
    /// no change to the family moves: the first node at slot `from` or after that is not hidden, has a mapping and is `root` or below it, with its base, its uid and its slot.
    /// A slot passed is a unit of `left` and so is the work of its climb; the climb of one node is done in one hold (the family's nodes bound it, as for every climb after two
    /// restarts), so a call does at most `left` units and the one climb it is in the middle of. A node that dies is passed (it had no mapping left), a node made in a slot
    /// already passed was made after the walk began and shows the changed state, so **nothing the scan passed is walked again and nothing is missed whatever the family does**. Allocates nothing.
    pub(crate) fn scan_next(
        &self,
        root: VmoRef,
        end: u64,
        from: usize,
        (left, climbed): (&mut u64, &mut u64),
    ) -> ScanStep {
        // (the root gone, or its id given to another VMO: nothing is below it, as `pre_next` ends the walk)
        if self.uid(root.id) != Some(root.uid) {
            return ScanStep::End;
        }
        let root = root.id;
        for i in from..self.slots.len() {
            if *left == 0 {
                return ScanStep::More(i);
            }
            *left = left.saturating_sub(1);
            let Some(slot) = self.slots.get(i) else {
                continue;
            };
            let Some(v) = slot
                .vmo
                .as_ref()
                .filter(|v| !v.hidden && !v.maps.is_empty())
            else {
                continue;
            };
            let (id, uid) = (self.id_at(i, slot.gen), v.uid);
            let mut big = u64::from(self.live).saturating_add(1);
            let before = big;
            let climb = self.climb_base(root, id, &mut big);
            *left = left.saturating_sub(before.saturating_sub(big));
            *climbed = climbed.saturating_add(before.saturating_sub(big));
            if let Climb::Below(base) = climb {
                if base < end {
                    return ScanStep::Found(i, id, uid, base);
                }
            }
        }
        ScanStep::End
    }

    /// The base of node `id` under `root`: its links climbed, each a unit of `left` (`Climb::Spent` when the budget ends first, whatever the depth: KW1). The
    /// climb the stranger look's `look_note` and `owner_still_shows` make (**the one climb**, `chain_find`'s `ChainGoal::Node`); the walks over a subtree make none (`pre_next`).
    #[inline(never)]
    fn climb_base(&self, root: u64, id: u64, left: &mut u64) -> Climb {
        let Some(mut at) = self.chain_start(id, 0, None) else {
            return Climb::NotBelow;
        };
        let mut budget = usize::try_from(*left).unwrap_or(usize::MAX);
        let before = budget;
        let step = self.chain_find(&mut at, ChainGoal::Node(root), &mut budget);
        hold_units(before.saturating_sub(budget));
        *left = left.saturating_sub(u64::try_from(before.saturating_sub(budget)).unwrap_or(0));
        match step {
            ChainStep::Found { node, page, .. } if node == root => Climb::Below(page),
            ChainStep::More => Climb::Spent,
            _ => Climb::NotBelow,
        }
    }

    /// A mapping `m` of node `id` was made by a space of job `meter`: every look under way whose window `m` shows, in a node below the look's VMO, and whose job
    /// is not `meter`'s, records the stranger (`noted`): the look would not see it, or would see it too late, and the answer is `Found` while it is still
    /// there (V1: the change the check admits comes with the call that answers `Clear`). The node's base is found by a climb of at most `WALK_BUDGET` links: a look
    /// the climb cannot decide **starts again** (counted: after two restarts the look finishes in one hold, `strangers_step`), as OD291's did for every mapping.
    /// One test for each look in progress. A frame of its own (KT13).
    #[inline(never)]
    fn look_note(&mut self, id: u64, owner: u64, m: MapRef, meter: Option<JobId>) {
        let Some(mut looks) = self.stranger_looks.take() else {
            return;
        };
        let restart = looks.restart_on_change;
        for l in looks.looks.iter_mut() {
            if restart {
                // (the control starts the look over without counting it, so that the one-hold backstop of `strangers_step` never comes)
                l.cursor = StrangerCursor::default();
                l.noted = Noted::default();
                continue;
            }
            if l.noted.overflow || !meter.is_some_and(|j| j != l.key.job) {
                continue;
            }
            if self.uid(l.key.id.id) != Some(l.key.id.uid) {
                continue;
            }
            let mut left = crate::mapwalk::WALK_BUDGET;
            let base = match self.climb_base(l.key.id.id, id, &mut left) {
                Climb::Below(b) => b,
                Climb::NotBelow => continue,
                Climb::Spent => {
                    l.cursor.restart();
                    l.noted = Noted::default();
                    continue;
                }
            };
            let end = l.key.first.saturating_add(l.key.pages);
            if end <= base {
                continue;
            }
            let (lo, hi) = (l.key.first.saturating_sub(base), end.saturating_sub(base));
            if self.vmo(id).is_some_and(|v| l.key.counts(&m, v, (lo, hi))) {
                l.noted.add(id, owner);
            }
        }
        self.stranger_looks = Some(looks);
    }

    /// The next move of the pre-order cursor `cur` over the subtree of `root`, within `left` units (VID3, OD418 (1), KW1): a node entered or a sibling moved to
    /// is one unit and so is each link climbed, and the budget is checked before each, so a call does at most `left` units whatever the depth or the number of
    /// siblings. The order is the node, then its children by seat (`Vmo::place`), each the same: the first child, else the next sibling after the node's seat
    /// (`kids::Kids::from`: one search), else the parent's next sibling, and so on up, never above `root`. A node is below the root because the cursor came to it
    /// from there, so its base is the sum of the links crossed and nothing climbs per node. **A node whose base is at or past `end`** (the walk's pages end
    /// before it starts) has no descendant that shows any, so its children are passed over. The root gone (uid) ends it; a cursor whose node has gone goes on from an
    /// ancestor it remembered (`pre_recover`) and begins again (`Pre::restarts`) only if that has gone too. Allocates nothing.
    #[inline(never)]
    pub(crate) fn pre_next(
        &self,
        root: VmoRef,
        end: u64,
        cur: &mut Pre,
        left: &mut u64,
    ) -> PreStep {
        if self.uid(root.id) != Some(root.uid) {
            return PreStep::End;
        }
        if cur.node != 0 && self.uid(cur.node) != Some(cur.uid) {
            match self.pre_recover(root, end, cur, left) {
                Recovered::Step(step) => return step,
                Recovered::Moved => {}
                Recovered::Restart => {
                    let n = cur.restarts.saturating_add(1);
                    *cur = Pre::START;
                    cur.restarts = n;
                }
            }
        }
        if cur.node == 0 {
            if *left == 0 {
                return PreStep::More;
            }
            *left = left.saturating_sub(1);
            self.stand(root, cur, root.id, 0, false);
            return PreStep::Node(root.id, root.uid, 0);
        }
        loop {
            let Some(v) = self.vmo(cur.node) else {
                debug_assert!(false, "the cursor's node was found live a moment ago");
                return PreStep::End;
            };
            if !cur.up {
                cur.up = true;
                if cur.base < end {
                    if let Some((_, c)) = v.children.first() {
                        if *left == 0 {
                            cur.up = false;
                            return PreStep::More;
                        }
                        *left = left.saturating_sub(1);
                        return self.pre_enter(root, cur, c, cur.base);
                    }
                }
            }
            if cur.node == root.id {
                return PreStep::End;
            }
            let Some(l) = v.parent else {
                debug_assert!(false, "a node below the root has a parent");
                return PreStep::End;
            };
            if *left == 0 {
                return PreStep::More;
            }
            *left = left.saturating_sub(1);
            let seat = v.place;
            let parent_base = cur.base.saturating_sub(l.offset);
            let next = self
                .vmo(l.id.get())
                .and_then(|p| p.children.from(seat, true))
                .map(|(_, s)| s);
            if let Some(s) = next {
                return self.pre_enter(root, cur, s, parent_base);
            }
            self.stand(root, cur, l.id.get(), parent_base, true);
        }
    }

    /// The cursor's node has gone (a node with a mapping or a child cannot, so nothing is left below it): go on from the anchor the cursor remembered: its
    /// parent, to the next sibling after the node's seat; or, the parent being a hidden node (merged into its other child, which took its seat), the grandparent
    /// from the parent's seat, which finds the merged child (a node the cursor passed is not walked again but for the case `anchor_after` counts). Only when the
    /// anchor has gone too does the walk begin again, which takes the deaths of two nodes each time (finite: the limits on VMOs). A unit of `left` for the move, as any other. A frame of its own (KT13).
    #[inline(never)]
    fn pre_recover(&self, root: VmoRef, end: u64, cur: &mut Pre, left: &mut u64) -> Recovered {
        let a = cur.anchor;
        let after = self.anchor_after(cur);
        let Some(next) = self.child_from(a.id, a.uid, a.seat, after) else {
            return Recovered::Restart;
        };
        // (a hidden parent that is still there: on from inside it, after the dead node's seat, never from its start)
        let inside = if cur.via.0 == 0 {
            None
        } else {
            self.parent_still(a, cur.via, cur.after[1])
        };
        if *left == 0 {
            return Recovered::Step(PreStep::More);
        }
        *left = left.saturating_sub(1);
        if let Some(Still {
            node: p,
            base: pbase,
            next,
        }) = inside
        {
            return match next {
                Some((_, c)) if pbase < end => Recovered::Step(self.pre_enter(root, cur, c, pbase)),
                _ => {
                    self.stand(root, cur, p, pbase, true);
                    Recovered::Moved
                }
            };
        }
        match next.filter(|_| a.base < end) {
            // (a child found is a node the cursor has not walked: after the seat, or a survivor that took it, `Pre::after`)
            Some((_, c)) => Recovered::Step(self.pre_enter(root, cur, c, a.base)),
            None => {
                self.stand(root, cur, a.id, a.base, true);
                Recovered::Moved
            }
        }
    }

    /// Goes the walk on **after** the anchor's seat (`Pre::after`)? For a node under a hidden parent that has merged away, the node at the grandparent's seat is the survivor.
    /// When the node had no unwalked sibling after it and its own walk was done (`Pre::after[0]`), every survivor is a walked one or a node made since the walk began: skip it.
    /// Otherwise the walked sibling (`Pre::walked`, by uid) is skipped and any other node is walked; **when a walked sibling was there to be taken for it the walk is counted as
    /// restarted** (`Pre::restarts`: a node that is not the walked sibling may be a SNAPSHOT's hidden node over it, whose subtree is walked again, and a walk that is made to do that
    /// again and again reaches the scan of the family's slots, VID4 re-review A1).
    fn anchor_after(&self, cur: &mut Pre) -> bool {
        if cur.via.0 == 0 || cur.after[0] {
            return cur.after[0];
        }
        let a = cur.anchor;
        let at_seat = self
            .child_from(a.id, a.uid, a.seat, false)
            .flatten()
            .filter(|&(seat, _)| seat == a.seat)
            .and_then(|(_, id)| self.vmo(id))
            .map(|n| n.uid);
        if cur.walked != 0 && at_seat == Some(cur.walked) {
            return true;
        }
        if cur.walked != 0 && at_seat.is_some() {
            cur.restarts = cur.restarts.saturating_add(1);
        }
        false
    }

    /// The hidden parent `via.0` (uid) of the dead node, if it is still the child of the grandparent `a` at the seat it had: its id, its base, and the first of its children
    /// after the dead node's seat `via.1`. A frame of its own (KT13).
    #[inline(never)]
    fn parent_still(&self, a: Anc, via: (u64, u64), after: bool) -> Option<Still> {
        let g = self.vmo(a.id).filter(|g| g.uid == a.uid)?;
        let (seat, p) = g.children.from(a.seat, false)?;
        let pv = self.vmo(p).filter(|pv| pv.uid == via.0 && seat == a.seat)?;
        let pbase = a.base.saturating_add(pv.parent.map_or(0, |l| l.offset));
        Some(Still {
            node: p,
            base: pbase,
            next: pv.children.from(via.1, after),
        })
    }

    /// Node `id` (if it is live with `uid`: else `None`) and its first child whose seat is at least `at` (after it, when `after`), with that seat. A frame of its own (KT13).
    #[inline(never)]
    fn child_from(&self, id: u64, uid: u64, at: u64, after: bool) -> Option<Option<(u64, u64)>> {
        let v = self.vmo(id).filter(|v| v.uid == uid)?;
        Some(v.children.from(at, after))
    }

    /// The cursor `cur` put on node `id` at `base` (live), with the anchor it will go on from if the node goes; its restarts stay. A frame of its own (KT13).
    #[inline(never)]
    fn stand(&self, root: VmoRef, cur: &mut Pre, id: u64, base: u64, up: bool) {
        cur.node = id;
        cur.uid = 0;
        cur.base = base;
        cur.anchor = Anc::NONE;
        cur.via = (0, 0);
        cur.walked = 0;
        cur.after = [true; 2];
        cur.up = up;
        let Some(v) = self.vmo(id) else {
            return;
        };
        cur.uid = v.uid;
        if id == root.id {
            return;
        }
        let Some(pl) = v.parent else {
            return;
        };
        let Some(pv) = self.vmo(pl.id.get()) else {
            return;
        };
        let par_base = base.saturating_sub(pl.offset);
        // (the parent, from the node's seat on: **after** it, unless the node is a hidden one whose walk is still to come (`up` false): it merges into its child when
        // that is left alone, and the child takes its seat, unwalked. A plain node's seat can be taken only by a node made since the walk began, which shows
        // the changed state)
        cur.anchor = Anc {
            id: pl.id.get(),
            uid: pv.uid,
            base: par_base,
            seat: v.place,
        };
        cur.after = [!(v.hidden && !up); 2];
        if pl.id.get() == root.id || !pv.hidden {
            return;
        }
        // (a hidden parent merges into its other child when this one goes, and the child takes its seat: go on from the grandparent at the parent's seat, unless the
        // parent is still there. The child is a sibling after this node, unwalked, if there was one after it when the cursor came; else one before it, which was walked:
        // after its seat)
        let rest = pv.children.from(v.place, true).is_some();
        if let Some(gl) = pv.parent {
            if let Some(gv) = self.vmo(gl.id.get()) {
                cur.via = (pv.uid, v.place);
                cur.anchor = Anc {
                    id: gl.id.get(),
                    uid: gv.uid,
                    base: par_base.saturating_sub(gl.offset),
                    seat: pv.place,
                };
                cur.walked = pv
                    .children
                    .from(0, false)
                    .filter(|&(seat, _)| seat < v.place)
                    .and_then(|(_, id)| self.vmo(id))
                    .map_or(0, |n| n.uid);
                cur.after[0] = !rest && cur.after[1];
            }
        }
    }

    /// `pre_next` enters child `c` of a node at base `parent_base`: the cursor stands on it, before its own children.
    #[inline(never)]
    fn pre_enter(&self, root: VmoRef, cur: &mut Pre, c: u64, parent_base: u64) -> PreStep {
        let Some(cv) = self.vmo(c) else {
            debug_assert!(false, "a set of children lists a live node");
            return PreStep::End;
        };
        let base = parent_base.saturating_add(cv.parent.map_or(0, |l| l.offset));
        self.stand(root, cur, c, base, false);
        PreStep::Node(c, cv.uid, base)
    }

    /// The nodes of the subtree of `id` in pre-order with their bases, `(node, base)`: a page `p` of `id` is page `p - base` of the node (when `p >= base`).
    /// The whole walk in one go, by the same cursor the walks use (`pre_next`); for the host tests and audits.
    #[doc(hidden)]
    pub fn subtree_nodes(&self, id: u64) -> alloc::vec::Vec<(u64, u64)> {
        let mut out = alloc::vec::Vec::new();
        let (mut cur, root) = (
            Pre::default(),
            VmoRef {
                id,
                uid: self.uid(id).unwrap_or(0),
            },
        );
        let mut left = u64::MAX;
        while let PreStep::Node(n, _, base) = self.pre_next(root, u64::MAX, &mut cur, &mut left) {
            out.push((n, base));
        }
        out
    }

    /// The greatest owner that has ever mapped a VMO of this family (0: none): the bound a walk reads in the hold that made its change (`mapwalk::MapperWalk::new`),
    /// an owner above it having mapped after, whose translations show the changed state. One word, so reading it costs nothing whatever the subtree (KW1).
    pub(crate) fn max_owner(&self) -> u64 {
        self.max_owner
    }

    /// The entries of node record `v` from the cursor that show pages `lo .. hi` of it, against `key.job` (a frame of its own: KT13).
    #[inline(never)]
    fn strangers_entries(
        key: &StrangerKey,
        v: &Vmo,
        (lo, hi): (u64, u64),
        cur: &mut StrangerCursor,
        left: &mut u64,
        job_of: &dyn Fn(u64) -> Option<JobId>,
    ) -> Option<Strangers> {
        use core::ops::Bound::{Excluded, Included, Unbounded};
        // (resuming in the node: the entry at the cursor, or the greatest before it, may have grown over entries the cursor has not reached, a merge of the
        // owner's regions keeping the lower key (`merge_pair`): it is looked at again. One unit; a merge only joins entries that follow one another, so
        // the group a passed entry joined has its key at or below the cursor and is the greatest there)
        if let Some(a) = cur.after {
            if let Some((&(o, _), m)) = v.maps.range((Unbounded, Included(a))).next_back() {
                *left = left.saturating_sub(1);
                if key.is_stranger(m, (v, o), (lo, hi), job_of) {
                    return Some(Strangers::Found);
                }
            }
        }
        let from = cur.after.map_or(Unbounded, Excluded);
        for (&(o, b), m) in v.maps.range((from, Unbounded)) {
            *left = left.saturating_sub(1);
            if key.is_stranger(m, (v, o), (lo, hi), job_of) {
                return Some(Strangers::Found);
            }
            cur.after = Some((o, b));
            if *left == 0 {
                return Some(Strangers::More);
            }
        }
        None
    }

    /// **For the model tests only**: starts every look over at any mapping made (the behaviour of OD291), the negative control of a look that survives
    /// concurrent changes.
    #[doc(hidden)]
    pub fn looks_restart_on_change(&mut self, on: bool) {
        if self.stranger_looks.is_none() {
            self.stranger_looks = StrangerLooks::made();
        }
        if let Some(l) = self.stranger_looks.as_mut() {
            l.restart_on_change = on;
        }
    }

    /// Thread `tid`'s look (the `LOOK_PAGER` need's `page`) is not going to be asked for again (the thread that made the call was killed): it goes.
    pub fn strangers_abandon(&mut self, tid: u64) {
        if let Some(l) = self.stranger_looks.as_mut() {
            l.looks.retain(|k| k.tid != tid);
        }
        self.drop_looks_if_empty();
    }

    /// A store with no look under way holds no heap for them.
    fn drop_looks_if_empty(&mut self) {
        if self
            .stranger_looks
            .as_ref()
            .is_some_and(|l| l.looks.is_empty() && l.merged_held.is_empty() && !l.restart_on_change)
        {
            self.stranger_looks = None;
        }
    }

    /// The stranger check for the pages `first .. first + pages` of VMO `id` against mappings by a process not of `job`, **a bounded look
    /// a call** (KW1, ASF1, OD291, OD292): `More` says the look's budget (`STRANGER_BUDGET`) ended with the cursor kept in the family's store, so that the
    /// call that is refused and the same thread's next one asking the same (`id`, window and `job`) go on from there; `Found` and `Clear` end the look.
    /// **A look survives concurrent changes**: a mapping by a stranger made behind its cursor records itself in the look (`look_note`), a merge of an
    /// owner's regions behind it is seen by the resume's look at the entry before its place (`strangers_entries`), and what the cursor has not reached it
    /// sees, so it is done after as many calls as its units take (a move of the subtree cursor and an entry are a unit each) unless processes of the
    /// family's own job keep adding nodes and entries ahead of it faster than it passes them (finite: the limits on regions and VMOs). A change it cannot
    /// follow (the node its cursor stands on went, or a stranger's mapping was made too deep below it for a bounded climb) starts it again, and after two
    /// such restarts it finishes in one hold (`strangers_step`). The store keeps **one look for each thread** (`Vmos::set_logger`: the thread whose section this is), a list with no fixed length
    /// that is as long as the threads in the middle of such a call; a thread's check for another question replaces its look, the kernel ends the look of a
    /// thread killed before it asked again, and a look nobody asks for in `STRANGER_LOOK_TTL` calls of the store is dropped.
    pub fn strangers_check(
        &mut self,
        key: &StrangerKey,
        job_of: &dyn Fn(u64) -> Option<JobId>,
    ) -> Strangers {
        let mut look = StrangerLook::fresh(self.logger, *key);
        self.look_take(key, &mut look);
        if !look.noted.is_empty() {
            self.drop_looks_if_empty();
            return Strangers::Found;
        }
        let r = self.strangers_step(key, &mut look.cursor, STRANGER_BUDGET, job_of);
        if r != Strangers::More {
            self.drop_looks_if_empty();
            return r;
        }
        self.look_keep(&look)
    }

    /// The calling thread's look taken out of the store (a new one when it has none, or its own was for another question); expired looks go. A noted
    /// stranger whose mapping is gone (its owner unmapped the window meanwhile) is dropped, so a stale one does not refuse a later call. A frame of its own (KT13).
    #[inline(never)]
    fn look_take(&mut self, key: &StrangerKey, look: &mut StrangerLook) {
        if !self.look_find(key, look) {
            *look = StrangerLook::fresh(self.logger, *key);
        }
        // (a stranger that mapped and went does not refuse a later call: only those still there count; past the few, the mark stays)
        let mut kept = 0;
        for i in 0..look.noted.n {
            let (node, owner) = look.noted.items.get(i).copied().unwrap_or_default();
            if self.owner_still_shows(key, node, owner) {
                if let Some(place) = look.noted.items.get_mut(kept) {
                    *place = (node, owner);
                }
                kept = kept.saturating_add(1);
            }
        }
        look.noted.n = kept;
    }

    /// The calling thread's look for `key`, out of the store into `out`, if it has one (`false`: none; expired looks go; one for another question is
    /// dropped). A frame of its own (KT13).
    #[inline(never)]
    fn look_find(&mut self, key: &StrangerKey, out: &mut StrangerLook) -> bool {
        let tid = self.logger;
        let Some(l) = self.stranger_looks.as_mut() else {
            return false;
        };
        l.clock = l.clock.wrapping_add(1);
        let now = l.clock;
        l.looks
            .retain(|k| now.wrapping_sub(k.used) <= STRANGER_LOOK_TTL);
        let Some(i) = l.looks.iter().position(|k| k.tid == tid) else {
            return false;
        };
        let found = l.looks.get(i).is_some_and(|k| k.key == *key);
        if found {
            if let Some(k) = l.looks.get(i) {
                *out = *k;
            }
        }
        drop(l.looks.drain(i..=i));
        found
    }

    /// Does `owner` still map pages of the window `key` asks about in node `node`? A run of entries longer than a budget answers yes (the conservative
    /// side: a refusal, not a miss). A frame of its own (KT13).
    #[inline(never)]
    fn owner_still_shows(&self, key: &StrangerKey, node: u64, owner: u64) -> bool {
        let mut left = u64::try_from(STRANGER_BUDGET).unwrap_or(u64::MAX);
        let Some(v) = self.vmo(node) else {
            return false;
        };
        let base = match self.climb_base(key.id.id, node, &mut left) {
            Climb::Below(b) => b,
            Climb::NotBelow => return false,
            // (a climb the budget ends is answered yes, the conservative side: a refusal, not a miss)
            Climb::Spent => return true,
        };
        let end = key.first.saturating_add(key.pages);
        if end <= base {
            return false;
        }
        let (lo, hi) = (key.first.saturating_sub(base), end.saturating_sub(base));
        for (_, m) in v.maps.range((owner, 0)..=(owner, u64::MAX)) {
            if left == 0 {
                return true;
            }
            left = left.saturating_sub(1);
            if key.counts(m, v, (lo, hi)) {
                return true;
            }
        }
        false
    }

    /// Keep `look` (the budget ended) and post the need that makes the kernel ask again: `More`, or `NoRoom` when the heap has none for it (a frame of its
    /// own: KT13).
    #[inline(never)]
    fn look_keep(&mut self, look: &StrangerLook) -> Strangers {
        if self.stranger_looks.is_none() {
            match StrangerLooks::made() {
                Some(b) => self.stranger_looks = Some(b),
                None => return Strangers::NoRoom,
            }
        }
        let Some(l) = self.stranger_looks.as_mut() else {
            return Strangers::NoRoom;
        };
        let used = l.clock;
        if l.looks.try_reserve(1).is_err() {
            self.drop_looks_if_empty();
            return Strangers::NoRoom;
        }
        let (id, vmo) = (look.tid, look.key.id);
        l.looks.push(StrangerLook { used, ..*look });
        // (the call is refused: the kernel asks the thread to make it again after a point, and names the look by its thread if the thread is killed first)
        self.need = Some(PagerNeed {
            pager: LOOK_PAGER,
            vmo,
            page: id,
            pages: 1,
        });
        self.flag(&PAGER_NEED_PENDING, true);
        Strangers::More
    }

    /// The list of mappings of VMO `id` (`None`: no such VMO).
    #[inline(never)]
    pub(crate) fn maps_of(&self, id: u64) -> Option<&crate::fmap::FMap<(u64, u64), MapRef>> {
        self.vmo(id).map(|v| &v.maps)
    }

    /// The regions that map `id`, in (owner, base) order.
    pub fn mappings(&self, id: u64) -> alloc::vec::Vec<((u64, u64), MapRef)> {
        self.vmo(id)
            .map(|v| v.maps.iter().map(|(k, m)| (*k, *m)).collect())
            .unwrap_or_default()
    }

    /// The regions that map `id` now as (the owner's id, the window), in (owner, base) order, with no allocation: what the code-creation policy asks of a VMO's other
    /// mappings (DL3: is any of them writable, or executable, and whose). Nothing for a VMO that is gone.
    pub fn maps_live(&self, id: u64) -> impl Iterator<Item = (u64, MapRef)> + '_ {
        self.vmo(id)
            .into_iter()
            .flat_map(|v| v.maps.iter().map(|(k, m)| (k.0, *m)))
    }

    /// Does VMO `id` have a live executable mapping, in any space (T384)? Constant time.
    pub fn is_exec_mapped(&self, id: u64) -> bool {
        self.vmo(id).is_some_and(|v| v.exec_maps > 0)
    }

    /// Does VMO `id` have a live writable mapping, in any space (T384)? Constant time.
    pub fn is_write_mapped(&self, id: u64) -> bool {
        self.vmo(id).is_some_and(|v| v.write_maps > 0)
    }

    /// Was VMO `id` written under the code-creation policy (T384, `claim_code_write`)? Nothing clears it.
    pub fn code_written(&self, id: u64) -> bool {
        self.vmo(id).is_some_and(|v| v.code_written)
    }

    /// A job under the code-creation policy (`abi::deny::MAKE_EXEC`) writes, or is made able to write, VMO `id` (T384, KERNEL-V1-SPEC amendment of 2026-12-19): a write by
    /// `vmo_write`, or a mapping of it made or raised to writable. Refused (`false`, nothing changed) while the VMO has an executable mapping anywhere, since the bytes
    /// would be code the moment they land; otherwise the VMO is marked written for good (`code_written`) and the answer is `true`. One section of the VMO's family,
    /// constant time. A VMO that is gone answers `true` and marks nothing (the caller's own lookup refuses it).
    pub fn claim_code_write(&mut self, id: u64) -> bool {
        let Some(mut v) = Self::vmo_in(&mut self.slots, id) else {
            return true;
        };
        if v.exec_maps > 0 || v.exec_view {
            return false;
        }
        v.code_written = true;
        true
    }

    /// Mark VMO `id` written without asking (T384): a region that could write it goes away in a space of a job under the code-creation policy (an unmap, a replace, a
    /// protect away from writable, a seal), so what the mapping stored is in the VMO and no job under the policy may run it. Nothing is refused: the mapping existed.
    pub fn mark_code_written(&mut self, id: u64) {
        if let Some(mut v) = Self::vmo_in(&mut self.slots, id) {
            v.code_written = true;
        }
    }

    /// A job under the code-creation policy (`abi::deny::MAKE_EXEC`) makes VMO `id` executable: an X mapping, or a raise to X (T384). Refused (`false`, nothing changed) when
    /// the VMO or any ancestor of it was written under the policy (`code_written`: a child shows its ancestors' bytes) or is mapped writable now (`write_maps`, a mapping
    /// made before the bit included), or when the chain is longer than
    /// `mapwalk::WALK_BUDGET` links (the bound of the walk; a deeper VMO is not made executable under the policy). Otherwise every ancestor gets `exec_view`, so that no job
    /// under the policy writes it any more (`claim_code_write`), and the answer is `true`. Two walks of at most `WALK_BUDGET` links in one section of the family; made at
    /// a map or a protect to execute, never at a fault. A VMO that is gone answers `true`.
    pub fn claim_code_exec(&mut self, id: u64) -> bool {
        let cap = crate::mapwalk::WALK_BUDGET;
        let mut at = id;
        let mut links = 0u64;
        loop {
            let Some(v) = self.vmo(at) else {
                return true;
            };
            // (a node on the chain that a mapping writes now, made before the policy or not: the executable view would show what that mapping stores)
            if v.code_written || v.write_maps > 0 {
                return false;
            }
            let Some(l) = v.parent else { break };
            if links >= cap {
                return false;
            }
            links = links.saturating_add(1);
            at = l.id.get();
        }
        self.note_exec_view(id);
        true
    }

    /// VMO `id` is, or is about to be, mapped executable (T384): its ancestors, up to `mapwalk::WALK_BUDGET` links, are marked as seen executing (`exec_view`), so that no job
    /// under the code-creation policy writes them any more. Refuses nothing. Called by `claim_code_exec`, and at the executable mappings the policy does not cover (a job
    /// outside it, which may have mapped a child executable before a job it shares ancestors with was put under the policy). A chain deeper than the bound is marked to the bound.
    pub fn note_exec_view(&mut self, id: u64) {
        let mut at = self.vmo(id).and_then(|v| v.parent).map(|l| l.id.get());
        let mut links = 0u64;
        while let Some(a) = at.filter(|_| links < crate::mapwalk::WALK_BUDGET) {
            let Some(mut v) = Self::vmo_in(&mut self.slots, a) else {
                break;
            };
            v.exec_view = true;
            at = v.parent.map(|l| l.id.get());
            links = links.saturating_add(1);
        }
    }

    /// Is VMO `id` read-only: a child made from a handle without WRITE (OD213 (9))? No handle to it can write it, and a mapping of it is never writable, whatever rights the handle carries.
    pub fn is_read_only(&self, id: u64) -> bool {
        self.vmo(id).is_some_and(|v| v.read_only)
    }

    /// The seals of VMO `id` (DSC4, `abi::vmo_seals`; 0 for none, and for a VMO that is gone).
    pub fn seals(&self, id: u64) -> u8 {
        self.vmo(id).map_or(0, |v| v.seals() as u8)
    }

    /// Is VMO `id` sealed against writes (DSC4, `abi::vmo_seals::WRITE`)? No byte of it changes by any handle or mapping, so a new writable mapping of it is refused.
    #[inline(never)]
    pub fn is_write_sealed(&self, id: u64) -> bool {
        self.vmo(id)
            .is_some_and(|v| v.seals() & abi::vmo_seals::WRITE != 0)
    }

    /// May no mapping of VMO `id` be writable: it is read-only (a child made from a handle without WRITE) or sealed against writes? The one question `process_map`, `process_clone_region`
    /// and `process_protect` ask, in the section that changes the mapping (DSC4).
    #[inline(never)]
    pub fn is_write_barred(&self, id: u64) -> bool {
        self.vmo(id)
            .is_some_and(|v| v.read_only || v.seals() & abi::vmo_seals::WRITE != 0)
    }

    /// The refusal a seal gives a call on VMO `id` that would change what `bit` (`abi::vmo_seals`) guards: `Sealed`.
    #[inline(never)]
    fn sealed_by(v: &Vmo, bit: u64) -> Result<(), VmoError> {
        if v.seals() & bit != 0 {
            return Err(VmoError::Sealed);
        }
        Ok(())
    }

    /// `vmo_seal(vmo, seals)` (DSC4, OD428, OD439, KERNEL-V1-SPEC amendments of 2026-12-20 (second) and 2026-12-21 (fourth)), in one hold of the family's lock: the seals `bits`
    /// (`abi::vmo_seals`, known bits only: the caller's check) are added to the ordinary VMO `id`, for good. In this order:
    /// `NotCopyable` (NOT_SUPPORTED): not an ordinary VMO (a pager's, a device's, a DMA one, a node of a family under a pager, a hidden node); `Sealed` (ACCESS_DENIED): `SEAL` is set already;
    /// `Mapped` (BAD_STATE): `WRITE` while a writable mapping of the VMO lives (`write_maps`, a count the store keeps: constant time); `ParentOpen` (BAD_STATE): `WRITE` of a child whose nearest
    /// ancestor that is not a hidden node (a SNAPSHOT's, which is never written) is not sealed against writes itself, since a page the child has not written would change (a chain longer than
    /// `mapwalk::WALK_BUDGET` is refused); `Busy`: a range call, a supply or a walk holds the VMO, and the need is posted, so the kernel sleeps the caller until the hold ends, lending the holder its priority,
    /// and makes the call again (OD439: never a "call again" for the program). A hold that begins later finds the seal (each of its checks looks: `sealed_by`). Nothing changes on an error.
    #[inline(never)]
    pub fn seal(&mut self, id: u64, bits: u64) -> Result<(), VmoError> {
        let v = self.vmo(id).ok_or(VmoError::Gone)?;
        if v.kind != VmoKind::Plain || v.hidden || v.pager.is_some() || v.pager_above {
            return Err(VmoError::NotCopyable);
        }
        Self::sealed_by(v, abi::vmo_seals::SEAL)?;
        if bits & abi::vmo_seals::WRITE != 0 && v.seals() & abi::vmo_seals::WRITE == 0 {
            // (negative control `fault-seal-count-before-hold`: the count is the caller's to have looked at, in a hold of its own: a mapping made between the two is sealed under)
            if (v.write_maps > 0 && !cfg!(feature = "fault-seal-count-before-hold"))
                || v.swap_windows > 0
            {
                return Err(VmoError::Mapped);
            }
            if !self.parent_sealed(v) {
                return Err(VmoError::ParentOpen);
            }
        }
        if Self::held_off(v) {
            return Err(self.held_refused(id));
        }
        let mut g = Self::vmo_in(&mut self.slots, id).ok_or(VmoError::Gone)?;
        g.add_seals(bits);
        Ok(())
    }

    /// Can no page `v` shows through its parents change (DSC4)? True for a root, and for a node whose nearest ancestor that is not a hidden node is sealed against writes (that one's own
    /// ancestors were judged when it was sealed, and a seal never comes off). A chain deeper than `mapwalk::WALK_BUDGET` links is not judged: false.
    fn parent_sealed(&self, v: &Vmo) -> bool {
        let mut at = v.parent.map(|l| l.id.get());
        let mut links = 0u64;
        while let Some(a) = at {
            let Some(p) = self.vmo(a) else { return false };
            if !p.hidden {
                return p.seals() & abi::vmo_seals::WRITE != 0;
            }
            links = links.saturating_add(1);
            if links >= crate::mapwalk::WALK_BUDGET {
                return false;
            }
            at = p.parent.map(|l| l.id.get());
        }
        true
    }

    /// ML1, checked: every region of every space in `spaces` has its entry in its VMO's list with the same window, every entry names a region of one of
    /// them, and every VMO holds one reference for each entry (the rest of `refs` are handles and children, which this does not know).
    #[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under (an invariant check of the tests)
    pub fn audit_maps<F: PageTableFormat>(
        &self,
        spaces: &[&AddressSpace<F>],
    ) -> Result<(), alloc::string::String> {
        use alloc::format;
        let mut seen = 0usize;
        for sp in spaces {
            for (&base, r) in sp.regions.iter() {
                let v = self.vmo(r.vmo.id).ok_or_else(|| {
                    format!(
                        "region {base:#x} of owner {} maps a VMO that is gone",
                        sp.owner
                    )
                })?;
                match v.maps.get(&(sp.owner, base)) {
                    // (DSC4: a region that went read-only is still listed writable until its protect's end settles it, `protect_settle`: over-counting is the safe side)
                    Some(m)
                        if [r.perms.get().write, true].iter().any(|&w| {
                                *m == MapRef::new(r.pages, r.vmo_page, w)
                                    .with_exec(r.perms.get().exec)
                                    .with_view(r.shape.viewed(), r.max_perms.get())
                            }) => {}
                    other => {
                        return Err(format!(
                            "ML1: region {base:#x} of owner {} says {} pages from {} but the VMO lists {other:?}",
                            sp.owner, r.pages, r.vmo_page
                        ))
                    }
                }
                seen = seen.saturating_add(1);
            }
        }
        let listed: usize = self
            .slots
            .iter()
            .filter_map(|s| s.vmo.as_ref())
            .map(|v| v.maps.len())
            .sum();
        if listed != seen {
            return Err(format!(
                "ML1: the VMOs list {listed} mappings, the spaces hold {seen} regions"
            ));
        }
        Ok(())
    }

    /// A new VMO of `pages` pages charged to the root job (the kernel's own VMOs and the host tests'): `create_in`, which cannot fail for them.
    ///
    /// # Panics
    /// When the machine's commit limit is spent: the kernel's own VMOs are made at boot and at a program's start through `create_in`, which says so.
    #[allow(clippy::expect_used)] // INVARIANT: the root job has no limit and the commit limit is only set by the kernel, after its own VMOs
    pub fn create(&mut self, jobs: &mut dyn JobsAt, pages: u64) -> VmoRef {
        let uid = self.host_uids(1);
        self.create_in(jobs, pages, JobId::ROOT, uid)
            .expect("the root job can commit")
    }

    /// A new ordinary VMO of `pages` pages charged to `job` **now**, whole (OD192 point 2): the job's page limit and the machine's commit limit are
    /// checked, the index leaves the VMO can need are paid for (`KernelBytes`), and the call fails with `Quota` (a job limit) or `NoMemory` (the commit
    /// limit), changing nothing. Its frames are taken as its pages are touched, and a touch never fails for want of one. Room for it in the store must
    /// have been made (`reserve_one`).
    pub fn create_in(
        &mut self,
        jobs: &mut dyn JobsAt,
        pages: u64,
        job: JobId,
        uid: u64,
    ) -> Result<VmoRef, VmoError> {
        self.create_with(jobs, pages, job, false, uid)
    }

    /// `create_with` for a VMO made with `bytes` of content (STR18, U2): its content size starts as `bytes`, **not rounded**, at most `pages` pages' worth (the caller's check), and its time of change
    /// as `now`. The one store beside the VMO's pages, in the section that makes it.
    pub fn create_born(
        &mut self,
        jobs: &mut dyn JobsAt,
        (pages, bytes, now): (u64, u64, u64),
        (job, reserve): (JobId, bool),
        uid: u64,
    ) -> Result<VmoRef, VmoError> {
        let (charge, floor) = if reserve {
            (0, 0)
        } else {
            (pages, pages.div_ceil(crate::pagemap::CHUNK))
        };
        Self::charge_whole(jobs, job, charge, floor, u64::from(floor > 0))?;
        Ok(self.create_node(
            jobs,
            pages,
            job,
            (reserve, charge, floor),
            (uid, (bytes.min(pages.saturating_mul(PAGE_SIZE)), now)),
        ))
    }

    /// `create_in` for a RESERVE VMO (`reserve`): nothing is charged, a page is committed by `vmo_commit` before it is used.
    pub fn create_with(
        &mut self,
        jobs: &mut dyn JobsAt,
        pages: u64,
        job: JobId,
        reserve: bool,
        uid: u64,
    ) -> Result<VmoRef, VmoError> {
        let (charge, floor) = if reserve {
            (0, 0)
        } else {
            (pages, pages.div_ceil(crate::pagemap::CHUNK))
        };
        Self::charge_whole(jobs, job, charge, floor, u64::from(floor > 0))?;
        Ok(self.create_node(
            jobs,
            pages,
            job,
            (reserve, charge, floor),
            (uid, (pages.saturating_mul(PAGE_SIZE), 0)),
        ))
    }

    /// A new LARGE VMO of `pages` pages (a multiple of [`BLOCK_PAGES`]) charged to `job` **now**, whole, as an ordinary one is, and its pages beside them as
    /// large pages (T318: `Resource::LargePages`, the job's limit on them: `Quota` when it is spent). Nothing is committed yet: [`Vmos::large_commit_block`]
    /// takes the blocks, one call each, and a caller that cannot finish gives the VMO back with `release`, which returns every frame taken and every
    /// charge. Room for it in the store must have been made (`reserve_one`). `OutOfRange` for 0 pages or a size that is not whole blocks.
    pub fn create_large(
        &mut self,
        jobs: &mut dyn JobsAt,
        pages: u64,
        job: JobId,
        uid: u64,
    ) -> Result<VmoRef, VmoError> {
        if pages == 0 || !pages.is_multiple_of(BLOCK_PAGES) {
            return Err(VmoError::OutOfRange);
        }
        jobs.ledger()
            .charge(job, Resource::LargePages, pages)
            .map_err(Self::refusal)?;
        let floor = pages.div_ceil(crate::pagemap::CHUNK);
        if let Err(e) = Self::charge_whole(jobs, job, pages, floor, 1) {
            jobs.ledger().credit(job, Resource::LargePages, pages);
            return Err(e);
        }
        let r = self.create_node(
            jobs,
            pages,
            job,
            (false, pages, floor),
            (uid, (pages.saturating_mul(PAGE_SIZE), 0)),
        );
        if let Some(mut v) = Self::vmo_in(&mut self.slots, r.id) {
            v.large = true;
        }
        Ok(r)
    }

    /// Commit block `block` of the LARGE VMO `id` (T318): 512 physically contiguous frames, aligned as a 2 MiB leaf needs, taken from the allocator, zeroed
    /// and entered in the VMO's index, one reference each (M1: the database's counts stay per 4 KiB frame). `NoMemory` when the allocator has no block
    /// (the floor of the class-N reserve is not touched) or no room for an index leaf: nothing of the block stays. A block already committed is
    /// `OutOfRange`.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: block * 512 + 512 is checked against the VMO's size first, which is below the user limit
    pub fn large_commit_block<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        jobs: &mut dyn JobsAt,
        id: u64,
        block: u64,
    ) -> Result<(), VmoError> {
        let first = block.checked_mul(BLOCK_PAGES).ok_or(VmoError::OutOfRange)?;
        {
            let v = self.vmo(id).ok_or(VmoError::Gone)?;
            if !v.large
                || first
                    .checked_add(BLOCK_PAGES)
                    .is_none_or(|end| end > v.pages)
                || v.committed.contains(first)
            {
                return Err(VmoError::OutOfRange);
            }
        }
        let base = Self::block_take(mm)?;
        let Some(mut v) = Self::vmo_in(&mut self.slots, id) else {
            Self::block_give(mm, base);
            return Err(VmoError::Gone);
        };
        if Self::block_enter(&mut v, jobs, first, base).is_err() {
            Self::block_give(mm, base);
            return Err(VmoError::NoMemory);
        }
        Ok(())
    }

    /// A block of 512 contiguous frames from the allocator, aligned to a 2 MiB leaf, zeroed (each frame has one reference). A frame of its own (KT13).
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: the block's frames are base .. base + 512, all the allocator's
    #[inline(never)]
    fn block_take<M: PhysMem>(mm: &mut Mm<M>) -> Result<Pfn, VmoError> {
        let base = mm
            .db
            .alloc_contiguous(BLOCK_PAGES as usize)
            .ok_or(VmoError::NoMemory)?;
        for i in 0..BLOCK_PAGES {
            mm.mem.zero_frame(base + i);
        }
        Ok(base)
    }

    /// The references of a block `block_take` made, dropped (the frames go back to the allocator). A frame of its own (KT13).
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: as `block_take`
    #[inline(never)]
    fn block_give<M: PhysMem>(mm: &mut Mm<M>, base: Pfn) {
        for i in 0..BLOCK_PAGES {
            let dropped = mm.db.dec(base + i);
            debug_assert!(
                dropped.is_ok(),
                "the block's frames hold their one reference"
            );
        }
    }

    /// The block's frames entered in `v`'s index from page `first`; on a refusal (no room for an index leaf) the ones entered are taken out again and the
    /// block stays the caller's. A frame of its own (KT13).
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: the block lies inside the VMO, checked by the caller
    #[inline(never)]
    fn block_enter(v: &mut Vmo, jobs: &mut dyn JobsAt, first: u64, base: Pfn) -> Result<(), ()> {
        for i in 0..BLOCK_PAGES {
            if v.put(jobs, first + i, Some(base + i)).is_err() {
                for j in 0..i {
                    let _ = v.take_frame(jobs, first + j);
                }
                return Err(());
            }
        }
        Ok(())
    }

    /// `create_large` and every block (the host tests, and the calls that have no switch point to take; the kernel commits a block at a time with the
    /// locks let go between). On a refusal the VMO is given back and nothing stays: `Quota`, or `NoMemory` (no block, or no room for the VMO).
    pub fn create_large_in<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        jobs: &mut dyn JobsAt,
        pages: u64,
        job: JobId,
        uid: u64,
    ) -> Result<VmoRef, VmoError> {
        self.reserve_one().map_err(|_| VmoError::NoMemory)?;
        let id = self.create_large(jobs, pages, job, uid)?;
        for block in 0..pages / BLOCK_PAGES {
            if let Err(e) = self.large_commit_block(mm, jobs, id.id, block) {
                let _ = self.release(mm, jobs, id.id);
                return Err(e);
            }
        }
        Ok(id)
    }

    /// Is the VMO a LARGE one (T318)? A reclaimer must skip it: this is the test.
    pub fn is_large(&self, id: u64) -> bool {
        self.vmo(id).is_some_and(|v| v.large)
    }

    /// Where a mapping of `pages` pages at `start` onto VMO `id` from its page `vmo_page` uses block leaves, `None` when the VMO is not a LARGE one.
    pub fn large_geo(&self, id: u64, start: u64, pages: u64, vmo_page: u64) -> Option<LargeGeo> {
        self.is_large(id)
            .then(|| LargeGeo::new(start, pages, vmo_page))
    }

    /// Charge `pages` pages and `floor` index leaves to `job`, all or nothing: `Quota` for a job's limit, `NoMemory` for the machine's.
    ///
    /// `maps` is the nodes whose index map the call promises with those leaves (a node that holds no leaf promises its map's first blocks too,
    /// `Vmo::promised_bytes`): one for a create, up to three for a SNAPSHOT (the child, its hidden node, a RESERVE source raised), so that every
    /// byte the nodes promise was granted (OD228).
    pub(crate) fn charge_whole(
        jobs: &mut dyn JobsAt,
        job: JobId,
        pages: u64,
        floor: u64,
        maps: u64,
    ) -> Result<(), VmoError> {
        if pages > 0 {
            jobs.ledger()
                .charge(job, Resource::Pages, pages)
                .map_err(Self::refusal)?;
        }
        let bytes = floor.saturating_mul(crate::pagemap::LEAF_BYTES);
        if bytes > 0 {
            if let Err(e) = jobs.ledger().charge(job, Resource::KernelBytes, bytes) {
                jobs.ledger().credit(job, Resource::Pages, pages);
                return Err(Self::refusal(e));
            }
            // (OD228: the leaves are built by touches, which charge nothing, so the heap's frames for them are committed now, with the pages)
            let promise = floor
                .saturating_mul(crate::pagemap::PROMISE_LEAF_BYTES)
                .saturating_add(maps.saturating_mul(crate::pagemap::PROMISE_MAP_BYTES));
            if let Err(e) = jobs
                .ledger()
                .charge_heap_grant(crate::pagemap::promise_frames(promise))
            {
                jobs.ledger().credit(job, Resource::KernelBytes, bytes);
                jobs.ledger().credit(job, Resource::Pages, pages);
                return Err(Self::refusal(e));
            }
        }
        Ok(())
    }

    /// The error for a refused charge: a job's limit is `Quota`, the machine's commit limit `NoMemory` (OD188).
    fn refusal(e: crate::job::JobError) -> VmoError {
        if e == crate::job::JobError::Exceeded {
            VmoError::Quota
        } else {
            VmoError::NoMemory
        }
    }

    /// The VMO node itself, once its charge is made (`create_with`).
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: the id counter is a u64 that starts at 1 and gains one per VMO, bounded by the object quota
    fn create_node(
        &mut self,
        jobs: &mut dyn JobsAt,
        pages: u64,
        job: JobId,
        paid: (bool, u64, u64),
        (uid, born): (u64, (u64, u64)),
    ) -> VmoRef {
        jobs.ledger().retain(job);
        self.place_plain(
            VmoKind::Plain,
            job,
            pages,
            PageMap::new(),
            paid,
            (uid, born),
        )
    }

    /// A VMO of `kind` over `committed`, made with one use of `job` already taken: the one place a root VMO is built (a frame of its own, KT13).
    #[inline(never)]
    fn place_plain(
        &mut self,
        kind: VmoKind,
        job: JobId,
        pages: u64,
        committed: PageMap,
        (reserve, charge, floor): (bool, u64, u64),
        (uid, born): (u64, (u64, u64)),
    ) -> VmoRef {
        self.place(Vmo {
            uid,
            kind,
            job,
            pages,
            reserve,
            charge,
            leaf_floor: Cnt::new(floor),
            hidden_floor_paid: Cnt::new(0),
            hidden_frames_paid: Cnt::new(0),
            refs: 1,
            committed,
            resizable: false,
            parent: None,
            children: crate::kids::Kids::new(),
            place: uid,
            hidden: false,
            had_parent: Lineage::Root,
            pager_above: false,
            maps: crate::fmap::FMap::new(),
            holder: Holder::NONE,
            ended: 0,
            restore: Restore::NONE,
            pager: None,
            inherit: 0,
            read_only: false,
            told: false,
            kept: false,
            notice_due: false,
            large: false,
            swap_windows: 0,
            exec_maps: 0,
            write_maps: 0,
            code_written: false,
            exec_view: false,
            pend: Pend::None,
            name: None,
            file: None,
            content: born.0,
            modified_ns: born.1,
            content_gen: 0,
            fbits: 0,
            out_file: None,
            out_exec: false,
        })
    }

    /// A VMO over device memory starting at frame `first` (the caller has checked the range is
    /// inside an allowed device window). Holds one use of the root job.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: the id counter as above; `first + i` for i < pages: the caller passed the device-window check (a range inside one window, so no overflow)
    pub fn create_physical(
        &mut self,
        jobs: &mut dyn JobsAt,
        first: Pfn,
        pages: u64,
        uid: u64,
    ) -> VmoRef {
        jobs.ledger().retain(JobId::ROOT);
        self.place(Vmo {
            uid,
            kind: VmoKind::Device,
            job: JobId::ROOT,
            pages,
            reserve: false,
            charge: 0,
            leaf_floor: Cnt::new(0),
            hidden_floor_paid: Cnt::new(0),
            hidden_frames_paid: Cnt::new(0),
            refs: 1,
            committed: PageMap::from_run(pages, first),
            resizable: false,
            parent: None,
            children: crate::kids::Kids::new(),
            place: uid,
            hidden: false,
            had_parent: Lineage::Root,
            pager_above: false,
            maps: crate::fmap::FMap::new(),
            holder: Holder::NONE,
            ended: 0,
            restore: Restore::NONE,
            pager: None,
            inherit: 0,
            read_only: false,
            told: false,
            kept: false,
            notice_due: false,
            large: false,
            swap_windows: 0,
            exec_maps: 0,
            write_maps: 0,
            code_written: false,
            exec_view: false,
            pend: Pend::None,
            name: None,
            file: None,
            content: pages.saturating_mul(PAGE_SIZE),
            modified_ns: 0,
            content_gen: 0,
            fbits: 0,
            out_file: None,
            out_exec: false,
        })
    }

    /// Set the backstop on the pages DMA VMOs may hold together (PL8, at boot): the budget's cap, over every store that shares it.
    pub fn set_dma_total_cap(&mut self, pages: u64) {
        self.dma.set_cap(pages);
    }

    /// Share `budget` (the machine's DMA backstop, ODV3) with every other store that holds it: the pages of every family's DMA VMOs are reserved in it.
    pub fn share_dma_budget(&mut self, budget: alloc::sync::Arc<DmaBudget>) {
        self.dma.shared = Some(budget);
    }

    pub fn kind(&self, id: u64) -> Option<VmoKind> {
        self.vmo(id).map(|v| v.kind)
    }

    /// A DMA VMO for `vmo_create_dma_in` (IOMMU-SPEC 4.7; OD162 point 3, OD166 point 9): `pages` zeroed frames from the ordinary allocator
    /// (**not** promised contiguous: a device sees them through its domain, so no request fails for want of an aligned block), committed
    /// and charged to `job` now (the pages, and the page index as kernel bytes), pinned and fixed for the VMO's life (the kind refuses a
    /// decommit, a resize, a child and a pager). No per-object limit. `OutOfRange` for 0 pages or more than the whole system backstop
    /// (INVALID_ARGS); `Quota` for the job's limits; `NoMemory` for the backstop's remaining room or the frames. On any failure nothing is left behind.
    ///
    /// Every step of [`Vmos::dma_begin`], [`DmaBuild::step`] and [`Vmos::dma_finish`] in one call (the host tests; the kernel takes the
    /// locks per step: IOMMU-SPEC amendment 2026-11-26 part 1 point 5).
    pub fn create_dma_in<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        jobs: &mut dyn JobsAt,
        pages: u64,
        job: JobId,
        uid: u64,
    ) -> Result<VmoRef, VmoError> {
        let mut b = self.dma_begin(jobs, pages, job, uid)?;
        loop {
            match b.step(mm) {
                Ok(false) => {}
                Ok(true) => return self.dma_finish(mm, jobs, b),
                Err(e) => {
                    self.dma_abort(mm, jobs, b);
                    return Err(e);
                }
            }
        }
    }

    /// `create_dma_in`'s first step (under `VMO` and the ledger's gate): the checks, the backstop's room taken and the charge made, all or nothing.
    /// No frame is taken yet and no VMO exists: the frames are allocated and zeroed by [`DmaBuild::step`], under `FRAME` only, while no
    /// handle can name the VMO.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: the budget's reservation holds these pages, which its cap bounds
    pub fn dma_begin(
        &mut self,
        jobs: &mut dyn JobsAt,
        pages: u64,
        job: JobId,
        uid: u64,
    ) -> Result<DmaBuild, VmoError> {
        if pages == 0 || pages > self.dma.cap() {
            return Err(VmoError::OutOfRange);
        }
        // (one step: the pages are the machine's, and another family's build is racing for them)
        if !self.dma.reserve(pages) {
            return Err(VmoError::NoMemory);
        }
        if let Err(e) = jobs.ledger().charge(job, Resource::Pages, pages) {
            self.dma.release(pages);
            return Err(Self::refusal(e));
        }
        // (the index: one leaf for every 64 pages, all of them full)
        let leaf_bytes = pages
            .div_ceil(64)
            .saturating_mul(crate::pagemap::LEAF_BYTES);
        if jobs
            .ledger()
            .charge(job, Resource::KernelBytes, leaf_bytes)
            .is_err()
        {
            jobs.ledger().credit(job, Resource::Pages, pages);
            self.dma.release(pages);
            return Err(VmoError::Quota);
        }
        self.dma.pages += pages;
        Ok(DmaBuild {
            fam: self.slots.tag,
            uid,
            job,
            pages,
            leaf_bytes,
            committed: PageMap::new(),
            done: 0,
        })
    }

    /// The last step (under `VMO` and the ledger's gate, with `FRAME`): the VMO is made and named, holding a use of its job. A store that has no room
    /// for one more VMO undoes the build (`NoMemory`).
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: the backstop count holds this build's pages
    pub fn dma_finish<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        jobs: &mut dyn JobsAt,
        b: DmaBuild,
    ) -> Result<VmoRef, VmoError> {
        debug_assert_eq!(b.done, b.pages, "dma_finish after every step");
        if self.reserve_one().is_err() {
            self.dma_abort(mm, jobs, b);
            return Err(VmoError::NoMemory);
        }
        jobs.ledger().retain(b.job);
        Ok(self.place_plain(
            VmoKind::Dma,
            b.job,
            b.pages,
            b.committed,
            (false, b.pages, 0),
            (b.uid, (b.pages.saturating_mul(PAGE_SIZE), 0)),
        ))
    }

    /// Undo a build (under `VMO`, the ledger's gate and `FRAME`): its frames back, its charge and the backstop's room returned. Allocates nothing.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: the backstop count holds this build's pages
    pub fn dma_abort<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        jobs: &mut dyn JobsAt,
        mut b: DmaBuild,
    ) {
        b.committed.drain_pfns(|pfn| {
            let dropped = mm.db.dec(pfn);
            debug_assert!(dropped.is_ok(), "a frame this build took");
        });
        jobs.ledger()
            .credit(b.job, Resource::KernelBytes, b.leaf_bytes);
        jobs.ledger().credit(b.job, Resource::Pages, b.pages);
        self.dma.give_back(b.pages);
    }

    /// Take a device mapping's hold on a DMA VMO (as `retain_for_io`, without the frame list: the caller reads the frames a step at a
    /// time with [`Vmos::io_frames`], which stays true for as long as the hold). On any error nothing is held.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: a VMO's reference count is bounded by its holders, each limited far below u32::MAX
    pub fn hold_for_io(&mut self, id: u64, first: u64, pages: u64) -> Result<(), IoHoldError> {
        let v = self.vmo(id).ok_or(IoHoldError::Gone)?;
        if v.kind != VmoKind::Dma {
            return Err(IoHoldError::NotDma);
        }
        let end = first.checked_add(pages).ok_or(IoHoldError::OutOfRange)?;
        if pages == 0 || end > v.pages {
            return Err(IoHoldError::OutOfRange);
        }
        let mut v = Self::vmo_in(&mut self.slots, id).ok_or(IoHoldError::Gone)?;
        v.refs += 1;
        Ok(())
    }

    /// The frames of a DMA VMO's pages `first ..` into `out` (as many as `out` holds); false if the VMO is not a DMA VMO or the range
    /// is not inside it. For a holder of the VMO (`hold_for_io`): its frames never change.
    pub fn io_frames(&self, id: u64, first: u64, out: &mut [Pfn]) -> bool {
        let Some(v) = self.vmo(id).filter(|v| v.kind == VmoKind::Dma) else {
            return false;
        };
        let mut page = first;
        for slot in out.iter_mut() {
            match v.committed.get(page) {
                Some(pfn) => *slot = pfn,
                None => return false,
            }
            page = page.saturating_add(1);
        }
        true
    }

    /// Take a device mapping's hold on a DMA VMO (IOMMU-SPEC 5.1; M8's third kind of holder, counted in the same reference count as a
    /// handle's and a region's) and copy the frames of its pages `first .. first + pages` into `out`. Only a DMA VMO: its frames are
    /// fixed for its life, so the list stays true for as long as the hold. The hold is dropped with `release`, after the fence of the
    /// mapping's removal. On any error nothing is held and `out` is empty.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: a VMO's reference count is bounded by its holders (handles, regions, mappings), each limited far below u32::MAX
    pub fn retain_for_io(
        &mut self,
        id: u64,
        first: u64,
        pages: u64,
        out: &mut alloc::vec::Vec<Pfn>,
    ) -> Result<(), IoHoldError> {
        out.clear();
        let v = self.vmo(id).ok_or(IoHoldError::Gone)?;
        if v.kind != VmoKind::Dma {
            return Err(IoHoldError::NotDma);
        }
        let end = first.checked_add(pages).ok_or(IoHoldError::OutOfRange)?;
        if pages == 0 || end > v.pages {
            return Err(IoHoldError::OutOfRange);
        }
        let n = usize::try_from(pages).map_err(|_| IoHoldError::NoMemory)?;
        out.try_reserve_exact(n)
            .map_err(|_| IoHoldError::NoMemory)?;
        for i in first..end {
            match v.committed.get(i) {
                Some(pfn) => out.push(pfn),
                None => {
                    // (not reached: a DMA VMO has every page committed for its life)
                    out.clear();
                    return Err(IoHoldError::OutOfRange);
                }
            }
        }
        let Some(mut v) = Self::vmo_in(&mut self.slots, id) else {
            out.clear();
            return Err(IoHoldError::Gone);
        };
        v.refs += 1;
        Ok(())
    }

    /// The pages of the DMA VMOs that exist (charged to their jobs as pages, and RAM frames each; `frames_held` does not count them).
    pub fn dma_frames(&self) -> u64 {
        self.dma.pages
    }

    /// How many VMOs exist (a leak counter for tests).
    pub fn count(&self) -> usize {
        self.live as usize
    }

    pub fn exists(&self, id: u64) -> bool {
        self.vmo(id).is_some()
    }

    pub fn pages(&self, id: u64) -> Option<u64> {
        self.vmo(id).map(|v| v.pages)
    }

    /// The frame backing a page the VMO can see: its own committed page, else the nearest ancestor's (MM8).
    pub fn frame(&self, id: u64, page: u64) -> Option<Pfn> {
        self.lookup(id, page).map(|(pfn, _)| pfn)
    }

    /// `frame`, and whether the VMO owns the page (committed in it, so it may be mapped writable) or only inherits it.
    pub fn frame_info(&self, id: u64, page: u64) -> Option<(Pfn, bool)> {
        let (pfn, own) = self.lookup(id, page)?;
        // (a page of a pager's VMO that is not dirty is not mapped writable, T317)
        Some((pfn, own && self.writable_page(id, page)))
    }

    /// The frames a fault-around may map of the pages `first .. first + out.len()` of VMO `id`, all at once: which of them (bit `i` is page `first + i`) and
    /// which may be mapped writable, as `neighbour_frame` says of each. Answered for a VMO that inherits nothing, and for one that only shows a root
    /// (`shown_root`). `None` for any other and for one that is gone: the caller asks page by page.
    #[inline(never)]
    pub fn window_lookup(&self, id: u64, first: u64, out: &mut [Pfn]) -> Option<(u64, u64)> {
        let v = self.vmo(id)?;
        if v.parent.is_some() {
            return self.shown_window(v, first, out);
        }
        let (mask, dirty) = Self::root_frames(v, first, out);
        // (STR3: a frame at or past the end of a file a pager made is no page of the file)
        let mask = mask & Self::low_pages(v.file_end().saturating_sub(first));
        let writable = if v.pager.is_some() {
            dirty
        } else if v.read_only || Self::source_fenced(v) {
            0
        } else {
            u64::MAX
        };
        Some((mask, writable & mask))
    }

    /// The frames the root `v` holds in the window at `first` that a fault-around may map, and which of them are dirty. A frame of its own (KT13).
    #[inline(never)]
    fn root_frames(v: &Vmo, first: u64, out: &mut [Pfn]) -> (u64, u64) {
        let (mut mask, transit, dirty) = v.committed.frames_in(first, out);
        // (T324: a page in transit to swap is not mapped by a fault-around, PIN4)
        if v.pager.is_none() {
            mask &= !transit;
        }
        // (VID5: a frame staged for a shallow SNAPSHOT's copy holds nothing until the fence ends)
        if v.pend == Pend::Child && v.holder.walk & WALK_SNAPSHOT != 0 {
            mask = 0;
        }
        (mask, dirty)
    }

    /// The bits of the first `n` pages of a window.
    fn low_pages(n: u64) -> u64 {
        1u64.checked_shl(u32::try_from(n).unwrap_or(u32::MAX))
            .map_or(u64::MAX, |b| b.wrapping_sub(1))
    }

    /// **A VMO that only shows a root** (DL4): a read-only child (never written, committed, decommitted or resized) that holds no entry of its own, of a
    /// node with no parent. Each of its pages is the parent's at the link's offset, up to what it inherits: the parent and that offset.
    fn shown_root<'a>(&'a self, v: &Vmo) -> Option<(&'a Vmo, u64)> {
        let link = v.parent?;
        let own_nothing = v.read_only && v.committed.next_entry_at_or_after(0).is_none();
        if !own_nothing || v.kind != VmoKind::Plain || v.large || v.has_pager() {
            return None;
        }
        let p = self.vmo(link.id.get()).filter(|p| p.parent.is_none())?;
        Some((p, link.offset))
    }

    /// `window_lookup` of a child that only shows a root: the parent's window at the child's offset, never writable. A frame of its own (KT13).
    #[inline(never)]
    fn shown_window(&self, v: &Vmo, first: u64, out: &mut [Pfn]) -> Option<(u64, u64)> {
        let (p, offset) = self.shown_root(v)?;
        let at = first.checked_add(offset)?;
        let (mask, _) = Self::root_frames(p, at, out);
        // (STR3, STR24, as `found_past_end` judges the climb's answer for a fault-around, which is always through a File: the end of the file is that of
        // the pager's node, else of the child if a File was made from it, else of the parent's File)
        let end = Self::shown_clip(v, p, offset).saturating_sub(first);
        // (past what the child inherits its pages read as zeros: no frame of the parent's)
        let room = end.min(v.inherit.saturating_sub(first));
        Some((mask & Self::low_pages(room), 0))
    }

    /// (STR3, STR24, as `found_past_end` judges the climb's answer for a fault-around, which is always through a File) The first page of a child `v`
    /// that only shows `p` from its page `offset` that is past the end of the file: that of the pager's node, else of the child if a File was made
    /// from it, else of the parent's File; `u64::MAX` with no file.
    fn shown_clip(v: &Vmo, p: &Vmo, offset: u64) -> u64 {
        if p.has_pager() {
            p.file_end().saturating_sub(offset)
        } else if v.fbits & FB_FILED != 0 {
            v.file_end()
        } else if p.fbits & FB_FILED != 0 {
            p.file_end().saturating_sub(offset)
        } else {
            u64::MAX
        }
    }

    /// Are the bytes VMO `id` shows fixed for good, in frames `window_lookup` can name: its own, sealed against writes and shrinking, with no parent and no
    /// pager, or those of such a parent that it only shows (`shown_root`)? Nothing writes, decommits, resizes, copies or reclaims such a page; swap-out
    /// alone may take its frame, and a reference on the frame stops that.
    #[inline(never)]
    pub fn frozen(&self, id: u64) -> bool {
        const FIXED: u64 = abi::vmo_seals::WRITE | abi::vmo_seals::SHRINK;
        let holder = self.vmo(id).and_then(|v| match v.parent {
            None => Some(v),
            Some(_) => self.shown_root(v).map(|(p, _)| p),
        });
        holder.is_some_and(|v| {
            v.kind == VmoKind::Plain
                && v.parent.is_none()
                && v.pager.is_none()
                && !v.large
                && v.seals() & FIXED == FIXED
        })
    }

    /// `frame_info` for a neighbour of a fault (the fault-around), in one walk up the family: `None` also when the frame is in transit to swap (T324) in the
    /// node the page is found in, the VMO's own or an ancestor's. A fault-around leaves such a page unmapped: a mapping of it would not end the write-out
    /// (a fault does, by `touch`), and PIN4 says a fault-around never maps a page in transit. (ASC1's model found the inherited case: a child, or the source of
    /// a SNAPSHOT, mapped its parent's page in transit through a fault-around.) **A hint: one slice of the climb** (`WALK_BUDGET` links), and a climb the slice does not
    /// finish maps nothing: it never resumes (VID4).
    pub fn neighbour_frame(&self, id: u64, page: u64) -> Option<(Pfn, bool)> {
        let mut at = self.chain_start(id, page, None)?;
        let mut budget = crate::mapwalk::WALK_BUDGET as usize;
        let found = self.chain_find(&mut at, ChainGoal::Entry, &mut budget);
        // (STR3: a frame past the end of a file a pager made is not mapped by a fault-around)
        if self.found_past_end(&found, (true, id)) {
            return None;
        }
        let ChainStep::Found {
            node,
            page: at_page,
            entry: Entry::Frame(pfn),
            own,
            ..
        } = found
        else {
            return None;
        };
        let v = self.vmo(node)?;
        if v.pager.is_none() && v.committed.state(at_page) == Some(PageState::Transit) {
            return None;
        }
        // (VID5: a frame staged for a shallow SNAPSHOT's copy holds nothing until the fence ends: a fault-around leaves it unmapped)
        if Self::pending_page(v, at_page) {
            return None;
        }
        // (a page of a pager's VMO that is not dirty is not mapped writable, T317: as `frame_info`)
        Some((pfn, own && self.writable_page(id, page)))
    }

    // ---- the one climb up a chain (VID4, OD418 (2), (3)) ----

    /// The cursor of a climb for `page` of VMO `id` (`None`: the VMO is gone). A read-only child owns nothing for writing, even a frame a merge gave it (OD213 (9)): its
    /// frames are never mapped writable. `first_inherit` is the window the VMO itself inherits when a shrink has already cut it (the pages it cut are still charged to a
    /// RESERVE VMO until the shrink's steps credit them).
    fn chain_start(&self, id: u64, page: u64, first_inherit: Option<u64>) -> Option<ChainAt> {
        let own = !self.vmo(id)?.read_only;
        Some(ChainAt {
            node: id,
            page,
            first_inherit: first_inherit.unwrap_or(NO_WINDOW),
            pager: (0, 0),
            limit: 0,
            first: 0,
            own,
        })
    }

    /// The end of a climb at the cursor `at`, with `entry`. A frame of its own (KT13).
    #[inline(never)]
    fn chain_end(at: &ChainAt, entry: Entry) -> ChainStep {
        ChainStep::Found {
            node: at.node,
            page: at.page,
            entry,
            own: at.own,
            pager: at.pager,
        }
    }

    /// **The one climb up a chain of links** (OD418 (2), KW1): from the cursor `at`, at most `*budget` links (a unit each: `More` says the budget ended and `at` is where to
    /// go on), to the first node that has an entry for the page (`ChainGoal::Entry`; `ChainStep::Found` names the node and the page in it, and the entry), or to where the
    /// chain ends (a root, the end of what a node inherits: `Entry::None` at that node), or to the node `root` (`ChainGoal::Node`: the sum of the links' offsets, the base).
    /// The first node on the way with a pager is noted in the cursor (`ChainAt::pager`): the one a page nobody has is asked of. Every walk up a chain in the family is this
    /// loop; the callers differ in what they do with `More` (`climb`). A frame of its own (KT13).
    #[inline(never)]
    pub(crate) fn chain_find(
        &self,
        at: &mut ChainAt,
        goal: ChainGoal,
        budget: &mut usize,
    ) -> ChainStep {
        loop {
            if goal == ChainGoal::Node(at.node) {
                return Self::chain_end(at, Entry::None);
            }
            let Some(v) = self.vmo(at.node) else {
                return ChainStep::Gone;
            };
            let ended = match goal {
                ChainGoal::Prefix { from, .. } => Self::hop_prefix(v, at, from, budget),
                _ => Self::hop_entry(v, at, goal == ChainGoal::Entry, budget),
            };
            if let Some(step) = ended {
                return step;
            }
        }
    }

    /// One hop of `chain_find` for an entry or a node: the answer when the climb ends at the node `v` (the cursor `at`) or its budget does, else the cursor is moved up
    /// one link. A frame of its own (KT13).
    #[inline(never)]
    fn hop_entry(
        v: &Vmo,
        at: &mut ChainAt,
        by_entry: bool,
        budget: &mut usize,
    ) -> Option<ChainStep> {
        let mut next = at.page;
        if by_entry {
            // (a pager's node is the one that is noted when the climb meets it, over a filed node below it: a File made of a child of a pager's VMO must still ask the pager)
            if v.fbits & FB_NOTED != 0 && (at.pager.0 == 0 || v.pager.is_some()) {
                at.pager = (at.node, at.page);
            }
            match v.committed.entry(at.page) {
                Entry::None => {}
                // (STR16: an owed page is a page the pager holds and the kernel has no frame for: for a climb it is nothing, at the pager's own node, which has no parent; `need_of` and
                // `zero_filled` look at the slot)
                Entry::Owed(_) => return Some(Self::chain_end(at, Entry::None)),
                entry => return Some(Self::chain_end(at, entry)),
            }
        }
        let Some(link) = v.parent else {
            return Some(Self::chain_end(at, Entry::None));
        };
        if by_entry {
            let inherit = if at.own && at.first_inherit != NO_WINDOW {
                at.first_inherit
            } else {
                v.inherit
            };
            if at.page >= inherit {
                return Some(Self::chain_end(at, Entry::None));
            }
            match at.page.checked_add(link.offset) {
                Some(up) => next = up,
                None => return Some(Self::chain_end(at, Entry::None)),
            }
        } else {
            next = next.saturating_add(link.offset);
        }
        if *budget == 0 {
            return Some(ChainStep::More);
        }
        *budget = budget.saturating_sub(1);
        at.node = link.id.get();
        at.page = next;
        at.own = false;
        None
    }

    /// One hop of `chain_find` for `ChainGoal::Prefix`. A frame of its own (KT13).
    #[inline(never)]
    fn hop_prefix(v: &Vmo, at: &mut ChainAt, from: u64, budget: &mut usize) -> Option<ChainStep> {
        // (the window in this node's pages is `lo ..`: the first entry at or after it, inside what the links above pass on, is a page with something behind it)
        let delta = at.page.saturating_sub(from);
        if let Some((p, _)) = v.committed.next_entry_at_or_after(at.page) {
            let rel = p.saturating_sub(delta);
            if rel < at.limit {
                at.first = at.first.min(rel);
            }
        }
        let Some(link) = v.parent else {
            return Some(ChainStep::Found {
                node: at.node,
                page: at.first.saturating_sub(from),
                entry: Entry::None,
                own: at.own,
                pager: (0, 0),
            });
        };
        at.limit = at.limit.min(v.inherit.saturating_sub(delta));
        if *budget == 0 {
            return Some(ChainStep::More);
        }
        *budget = budget.saturating_sub(1);
        at.node = link.id.get();
        at.page = at.page.saturating_add(link.offset);
        at.own = false;
        None
    }

    /// The whole climb in one hold, bounded by the family's nodes (a chain is no longer than the table of its slots: a longer one is a cycle, which the audit finds, and the
    /// climb ends there): for the callers that cannot end their section (the merge's, a call's all-or-nothing steps).
    pub(crate) fn chain_all(&self, at: ChainAt, goal: ChainGoal) -> ChainStep {
        let mut at = at;
        let mut budget = self.slots.len().saturating_add(1);
        let before = budget;
        let step = self.chain_find(&mut at, goal, &mut budget);
        hold_units(before.saturating_sub(budget));
        Self::chain_whole(&at, step)
    }

    /// `chain_all` without the count (the oracle's).
    fn chain_all_quiet(&self, at: ChainAt, goal: ChainGoal) -> ChainStep {
        let mut at = at;
        let mut budget = self.slots.len().saturating_add(1);
        let step = self.chain_find(&mut at, goal, &mut budget);
        Self::chain_whole(&at, step)
    }

    /// The answer of a climb that had the family's nodes for a budget: one that is still going is a cycle.
    fn chain_whole(at: &ChainAt, step: ChainStep) -> ChainStep {
        match step {
            ChainStep::More => {
                debug_assert!(false, "a chain longer than its family's table: a cycle");
                Self::chain_end(at, Entry::None)
            }
            other => other,
        }
    }

    /// One slice of a sliced climb (OD418 (3)): from where `rs` left it if the family's shape is as it left it, else from `start`; at most `WALK_BUDGET` links, **or, once
    /// the walk has restarted `RESTARTS_BEFORE_ONE_HOLD` times, the whole climb in this hold**. `None`: the budget ended, `rs` holds the cursor and the shape, and the caller
    /// ends its section, opens it again by its `VmoRef`, and calls again. A debug build compares a resumed climb's answer with a fresh unsliced climb, so a change that
    /// was not counted shows as a failed assertion (the oracle of the shape counter).
    pub(crate) fn climb(
        &self,
        start: &ChainAt,
        goal: ChainGoal,
        rs: &mut Resume,
    ) -> Option<ChainStep> {
        let mut left = crate::mapwalk::WALK_BUDGET as usize;
        self.climb_within(start, goal, rs, &mut left)
    }

    /// `climb`, with the budget of the section shared between climbs (`left`: a read of several pages spends it page by page): a climb that finds `left` at 0 with a link to go
    /// ends its slice at once. A walk that holds ignores it.
    pub(crate) fn climb_within(
        &self,
        start: &ChainAt,
        goal: ChainGoal,
        rs: &mut Resume,
        left: &mut usize,
    ) -> Option<ChainStep> {
        let resumed = rs.sync(self.slots.shape);
        let mut at = match rs.at.take() {
            Some(c) if resumed => c,
            _ => *start,
        };
        let mut budget = if rs.holds() {
            self.slots.len().saturating_add(1)
        } else {
            *left
        };
        let before = budget;
        let step = self.chain_find(&mut at, goal, &mut budget);
        hold_units(before.saturating_sub(budget));
        if !rs.holds() {
            *left = budget;
        }
        if matches!(step, ChainStep::More) {
            if rs.holds() {
                debug_assert!(false, "a chain longer than its family's table: a cycle");
                return Some(ChainStep::Gone);
            }
            rs.at = Some(at);
            rs.shape = self.slots.shape;
            return None;
        }
        // (counted: a walk that the family's changes made hold, not the callers that never slice, `ONE_HOLD_FORM`)
        if rs.holds() && rs.restarts != ONE_HOLD_FORM {
            CHAIN_ONE_HOLDS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        }
        if resumed {
            self.oracle(start, goal, &step);
        }
        Some(step)
    }

    /// The oracle of the shape counter: a walk that went on from its cursor because the shape did not move gives what a fresh climb gives (a debug build only). A frame of its
    /// own (KT13).
    #[inline(never)]
    fn oracle(&self, start: &ChainAt, goal: ChainGoal, step: &ChainStep) {
        debug_assert!(
            *step == self.chain_all_quiet(*start, goal),
            "a resumed climb differs from a fresh one: a change to the family was not counted by its shape"
        );
    }

    /// What VMO `id` shows at `page`, a slice of the climb at a time (the form the kernel's reads and a fault take, VID4): `None` says the slice ended and `rs` holds the cursor
    /// (call again, after any change to the family); `Some` is the answer, by the first node on the way up that says anything about the page. A host test's view of the
    /// sliced climb (`seen` is the same in one hold).
    pub fn shows_step(&self, id: u64, page: u64, rs: &mut Resume) -> Option<Shows> {
        let start = self.chain_start(id, page, None);
        let Some(start) = start else {
            return Some(Shows::Gone);
        };
        let step = self.climb(&start, ChainGoal::Entry, rs)?;
        Some(match Self::hit_of(&step) {
            Some(Hit::Frame(pfn, own)) => Shows::Frame(pfn, own),
            Some(Hit::Zero) => Shows::Hole,
            Some(Hit::Swapped) => Shows::Swapped,
            None if matches!(step, ChainStep::Gone) => Shows::Gone,
            None => Shows::Nothing,
        })
    }

    /// `shows_step` in one hold.
    pub fn shows(&self, id: u64, page: u64) -> Shows {
        self.shows_step(id, page, &mut Resume::one_hold())
            .unwrap_or(Shows::Gone)
    }

    /// How a read of `page` of VMO `id` would be sliced (a diagnostic for the tests of the budget, VID4): the climb is made a slice (`WALK_BUDGET` links) at a time, as a
    /// fault's is, and this says `(slices, most links in a slice, links in all, whether a frame was found)`. Nothing is changed or counted.
    pub fn climb_cost(&self, id: u64, page: u64) -> Option<(u64, u64, u64, bool)> {
        let mut at = self.chain_start(id, page, None)?;
        let (mut slices, mut most, mut total) = (0u64, 0u64, 0u64);
        loop {
            let mut budget = crate::mapwalk::WALK_BUDGET as usize;
            let step = self.chain_find(&mut at, ChainGoal::Entry, &mut budget);
            let spent = (crate::mapwalk::WALK_BUDGET).saturating_sub(budget as u64);
            slices = slices.saturating_add(1);
            most = most.max(spent);
            total = total.saturating_add(spent);
            if !matches!(step, ChainStep::More) {
                let frame = matches!(
                    step,
                    ChainStep::Found {
                        entry: Entry::Frame(_),
                        ..
                    }
                );
                return Some((slices, most, total, frame));
            }
        }
    }

    /// What a climb found, as the answer of a lookup (`lookup_hit`).
    fn hit_of(step: &ChainStep) -> Option<Hit> {
        match *step {
            ChainStep::Found {
                entry: Entry::Frame(pfn),
                own,
                ..
            } => Some(Hit::Frame(pfn, own)),
            ChainStep::Found {
                entry: Entry::Hole, ..
            } => Some(Hit::Zero),
            ChainStep::Found {
                entry: Entry::Swap(_),
                ..
            } => Some(Hit::Swapped),
            _ => None,
        }
    }

    /// Walk from the VMO towards the root of its family: the first node that says something about the page (a frame, or an explicit hole). **In one hold** (the callers that
    /// cannot end their section: `chain_all`); the fault and the kernel's reads slice (`climb`).
    fn lookup_hit(&self, id: u64, page: u64) -> Option<Hit> {
        self.lookup_hit_inh(id, page, None)
    }

    /// `lookup_hit`, with the window the VMO itself inherits taken as `first_inherit` when given (a shrink has already cut it: the pages it cut are
    /// still charged to a RESERVE VMO until the shrink's steps credit them).
    fn lookup_hit_inh(&self, id: u64, page: u64, first_inherit: Option<u64>) -> Option<Hit> {
        let at = self.chain_start(id, page, first_inherit)?;
        Self::hit_of(&self.chain_all(at, ChainGoal::Entry))
    }

    /// The pager page a lookup of `page` in `id` that found nothing needs (MM9): the first node on the way up that has a pager, with the page in it. `None` when the page
    /// reads as zeros (it is past what a child inherits) or no node has a pager. **From what a climb found** (the climb noted the pager on its way: no second climb).
    fn need_of(&self, found: &ChainStep) -> Option<PagerNeed> {
        let ChainStep::Found {
            entry: Entry::None,
            pager: (node, page),
            ..
        } = *found
        else {
            return None;
        };
        if node == 0 {
            return None;
        }
        let v = self.vmo(node)?;
        // (STR3: a page at or past the end of a file is no page of the pager's: nothing is asked of it. Every caller that must tell this from "no pager" checks `found_past_end` first)
        if v.has_pager() && page >= v.file_end() {
            return None;
        }
        // (STR16: an absent page at or above the watermark is the kernel's zeros: the pager is asked nothing for it, and every caller reads `None` as "not the pager's")
        if v.zero_filled(page) {
            return None;
        }
        Some(PagerNeed {
            pager: u32::try_from(v.pager?.pager()).ok()?,
            vmo: VmoRef {
                id: node,
                uid: v.uid,
            },
            page,
            pages: 1,
        })
    }

    /// The access is through a File: a mapping made through one (`viewed`, the fault's region) or one of a private copy of a File or of a SNAPSHOT of one (the node it began at has `FB_COPY`).
    #[inline(never)]
    fn through_file(&self, (viewed, start): (bool, u64)) -> bool {
        viewed || self.vmo(start).is_some_and(|v| v.fbits & FB_COPY != 0)
    }

    /// STR3, STR24: did the climb end at a page of a file's VMO that is at or past the end of the file, whatever it found there (nothing, a hole, a frame left past the end by a cut)?
    /// The page then belongs to no one: a read or a touch fails (`FaultError::PastEnd`, `VmoError::OutOfRange`) and a write makes a zero page of its own. **A file VMO a pager made (`FILE`)
    /// is judged for every access; any other VMO a File was made from (`Vmo::filed`) only for an access `through_file` (a mapping of a File or of a private copy of one: the fault's
    /// `FaultPlan::viewed`)**, so a mapping of the VMO itself and the calls on a VMO handle are as before. A climb that found a page the asking VMO owns never passed the file's node
    /// (`hop_entry` notes the first node with a pager or a File made), so a PRIVATE child keeps what it wrote past the end and fails on the rest. The climb noted the node on its way: no second climb,
    /// and a fault on memory that is no file's (no node noted) is not asked anything here. A frame of its own (KT13).
    #[inline(never)]
    fn found_past_end(&self, found: &ChainStep, via: (bool, u64)) -> bool {
        let ChainStep::Found {
            pager: (node, page),
            ..
        } = *found
        else {
            return false;
        };
        node != 0
            && self.vmo(node).is_some_and(|v| {
                (v.has_pager() || (v.fbits & FB_FILED != 0 && self.through_file(via)))
                    && page >= v.file_end()
            })
    }

    /// The first page that holds no content of VMO `id` (`Vmo::file_end`: the VMO's size in pages for one with no content size), `None` if the VMO is gone.
    pub fn file_end_pages(&self, id: u64) -> Option<u64> {
        // (STR24: calls on a VMO handle are as before for a filed VMO a pager did not make: its pages are its range, not its content; only a pager's file ends at its content)
        self.vmo(id)
            .map(|v| if v.has_pager() { v.file_end() } else { v.pages })
    }

    /// Does some node above `id` (inclusive) have a pager? A bit (`Vmo::pager_above`, set when a link is made: a node's chain never changes its pagers), no climb.
    pub fn pager_in_chain(&self, id: u64) -> bool {
        self.vmo(id)
            .is_some_and(|v| v.pager.is_some() || v.pager_above)
    }

    /// The page a pager must supply that the last failed access needed (taken: the kernel asks for it once).
    pub fn take_need(&mut self) -> Option<PagerNeed> {
        self.flag(&PAGER_NEED_PENDING, false);
        self.need.take()
    }

    /// The frame VMO `id` itself holds for `page` (not one an ancestor shows): what a holder that pins a page (the write-out path, T324) takes the pin on, under
    /// the family's lock, so the page and its pin cannot part. `None` when the VMO is gone or has no frame there.
    pub fn own_frame(&self, id: u64, page: u64) -> Option<Pfn> {
        self.vmo(id)?.committed.get(page)
    }

    /// The page's frame goes out to swap slot `slot` (T323): its entry becomes the slot (the VMO's charge for the page stays: a page out on swap is still
    /// committed) and the frame is returned for the caller to free once the write is acknowledged and every translation of it has been shot down (the
    /// swap-out path of T324, under the family's lock). `None`, and nothing changed, when the VMO or the page's own frame is not there, the frame is **pinned**
    /// (`pinned`: a pinned frame is never written out, PIN1), the page is dirty or in transit (a pager's page goes by its writeback), or the slot number
    /// is not one the index can hold. Never allocates.
    pub fn swap_out_page(
        &mut self,
        id: u64,
        page: u64,
        slot: u64,
        pinned: &dyn Fn(Pfn) -> bool,
    ) -> Option<Pfn> {
        let mut v = Self::vmo_in(&mut self.slots, id)?;
        // (only the pages of a plain VMO's own index: a DMA VMO's frames are fixed, a LARGE VMO's block goes whole, and a VMO in the middle of a
        // decommit, a supply or a copy is not stable)
        if v.kind != VmoKind::Plain || v.large || Self::held_off(&v) {
            return None;
        }
        let pfn = v.committed.get(page)?;
        if pinned(pfn)
            || matches!(
                v.committed.state(page),
                Some(PageState::Dirty | PageState::Transit)
            )
        {
            return None;
        }
        v.committed.swap_out(page, slot)
    }

    /// The page out on swap at a slot comes back in a frame (T323): the slot it held is returned (the caller frees it). `None`, and nothing changed, when
    /// the page is not out on swap.
    pub fn swap_in_page(&mut self, id: u64, page: u64, pfn: Pfn) -> Option<u64> {
        let slot = Self::vmo_in(&mut self.slots, id)?
            .committed
            .swap_in(page, pfn)?;
        // (a frame is a candidate of the swap-out sweep again)
        self.set_bit(F_SWAP_DUE, true);
        Some(slot)
    }

    /// The slot of page `page` of VMO `id`'s own index, if the page is out on swap there.
    pub fn swap_slot_at(&self, id: u64, page: u64) -> Option<u64> {
        self.vmo(id)?.committed.swap_slot(page)
    }

    /// Begin writing page `page` of VMO `id` out to swap (T324): the page is **in transit** from here until `swap_commit` or `swap_cancel`, and the pick is
    /// the frame (the caller pins it, in the same section). `None`, and nothing changed, when the VMO or the page's own frame is not there, the VMO is not
    /// one the sweep takes pages of (`swappable`), the frame is pinned (PIN1) or the page is not clean (in transit already). Never allocates.
    pub fn swap_begin(&mut self, id: u64, page: u64, pinned: &dyn Fn(Pfn) -> bool) -> Option<Pfn> {
        let mut v = Self::vmo_in(&mut self.slots, id)?;
        if !Self::swappable(&v) {
            return None;
        }
        let pfn = v.committed.get(page)?;
        if pinned(pfn) || v.committed.state(page) != Some(PageState::Clean) {
            return None;
        }
        v.committed.set_transit(page).then_some(pfn)
    }

    /// The frame of page `page` of VMO `id` if the page is in transit to swap with that frame: what the write-out checks again after the page's mappings
    /// were taken away, since a fault, a write or a takeover meanwhile ends the transit (`touch`, `mark_written`, a move of the entry).
    pub fn swap_transit_frame(&self, id: u64, page: u64) -> Option<Pfn> {
        let v = self.vmo(id)?;
        (v.committed.state(page) == Some(PageState::Transit))
            .then(|| v.committed.get(page))
            .flatten()
    }

    /// The write-out of page `page` of VMO `id` is given up (or its page was touched): the page is clean again if it is still in transit with frame `pfn`.
    /// Returns whether it was. Never allocates.
    pub fn swap_cancel(&mut self, id: u64, page: u64, pfn: Pfn) -> bool {
        let ended = match Self::vmo_in(&mut self.slots, id) {
            Some(mut v) if v.committed.get(page) == Some(pfn) => v.committed.cancel_transit(page),
            _ => false,
        };
        // (the page is resident and clean again: a candidate of the swap-out sweep, which passed it over while it was in transit and may have cleared the bit
        // on a round that found every page in transit)
        if ended {
            self.set_bit(F_SWAP_DUE, true);
        }
        ended
    }

    /// The write of page `page` of VMO `id` (frame `pfn`) to swap slot `slot` was acknowledged and nothing touched the page since: its entry becomes the
    /// slot, and the frame is the caller's to free (its index reference and its pin) in the same section, after every translation of it was shot down (TLB2: the
    /// page was unmapped before the write began, and a mapping since would have ended the transit). `false`, and nothing changed, when the page is not in
    /// transit with that frame any more (the caller gives the slot back and unpins). Never allocates.
    pub fn swap_commit(&mut self, id: u64, page: u64, pfn: Pfn, slot: u64) -> bool {
        let Some(mut v) = Self::vmo_in(&mut self.slots, id) else {
            return false;
        };
        if v.committed.get(page) != Some(pfn) || v.committed.state(page) != Some(PageState::Transit)
        {
            return false;
        }
        v.committed.swap_out(page, slot) == Some(pfn)
    }

    /// A swap area takes VMO `id` as its window (T324): a reference on it, and it may not be shrunk while any area holds it. `false` when the VMO is gone.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: at most `AREAS_MAX` (32) areas hold one VMO, and the count is a `u32`
    pub fn hold_swap_window(&mut self, id: u64) -> bool {
        // (DSC4: the kernel writes a window's frames as bounce pages for every page-out: a VMO sealed against writes is not one, and `seal` refuses WRITE of one that is. Here and in `seal` the look and the
        // change are in one hold)
        if self.is_write_barred(id) || self.retain(id).is_err() {
            return false;
        }
        if let Some(mut v) = Self::vmo_in(&mut self.slots, id) {
            v.swap_windows += 1;
        }
        true
    }

    /// The area that held VMO `id` as its window is gone: the reference goes (`hold_swap_window`).
    pub fn release_swap_window<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        jobs: &mut dyn JobsAt,
        id: u64,
    ) {
        if let Some(mut v) = Self::vmo_in(&mut self.slots, id) {
            v.swap_windows = v.swap_windows.saturating_sub(1);
        }
        let _ = self.release(mm, jobs, id);
    }

    /// How many pages of this store are out on swap (the audit: they and the writes in flight are the slots in use, J6).
    pub fn swapped_pages(&self) -> u64 {
        self.slots
            .iter()
            .map(|s| {
                let live = s.vmo.as_ref().map_or(0, |v| v.committed.swapped() as u64);
                let dying = s.dying.as_ref().map_or(0, |d| d.committed.swapped() as u64);
                live.saturating_add(dying)
            })
            .sum()
    }

    /// The page `page` of VMO `id` shows is out on swap (T324): the need to read it back, posted for the caller (`take_need`) as a pager's is. The
    /// pager of the need is the swap area the slot names; the VMO and page are the node that holds the slot (an ancestor's, for a child that inherits it).
    /// `None` when the page is not out on swap. In one hold: a call's all-or-nothing steps (`post_swap_need_for` takes what a climb found).
    #[inline(never)]
    fn post_swap_need(&mut self, id: u64, page: u64) -> Option<PagerNeed> {
        let at = self.chain_start(id, page, None)?;
        let found = self.chain_all(at, ChainGoal::Entry);
        self.post_swap_need_for(&found)
    }

    /// `post_swap_need` for what a climb found: the need is the node and page that hold the slot (no second climb).
    #[inline(never)]
    fn post_swap_need_for(&mut self, found: &ChainStep) -> Option<PagerNeed> {
        let ChainStep::Found {
            node,
            page,
            entry: Entry::Swap(slot),
            ..
        } = *found
        else {
            return None;
        };
        let need = PagerNeed {
            // (an area's number: a `u32` by the pager numbers, below `1 << 20`)
            pager: u32::try_from(slot >> crate::job::SWAP_AREA_SHIFT).unwrap_or(0),
            vmo: self.vr(node),
            page,
            pages: 1,
        };
        self.need = Some(need);
        self.flag(&PAGER_NEED_PENDING, true);
        Some(need)
    }

    /// The state of `page` of the pager's VMO `id` (T317): `None` when the VMO is not a pager's, or the page has no frame.
    pub fn page_state(&self, id: u64, page: u64) -> Option<PageState> {
        let v = self.vmo(id).filter(|v| v.pager.is_some())?;
        v.committed.state(page)
    }

    /// STR16: the byte from which a supply of `page` of file VMO `id` is zeroed, if the pager holds the page above the watermark and nothing of it is resident (`Entry::Owed`); for the tests and the audit.
    pub fn page_owed(&self, id: u64, page: u64) -> Option<u16> {
        self.vmo(id)?.committed.owed(page)
    }

    /// STR16: the watermark of file VMO `id` in bytes (`FileRec::held`); for the tests and the audit.
    pub fn file_held(&self, id: u64) -> Option<u64> {
        self.vmo(id)?.file.as_deref().map(|f| f.held)
    }

    /// How many pages of VMO `id` are dirty or in transit (what a decommit keeps and reclaim must skip).
    pub fn unclean_pages(&self, id: u64) -> u64 {
        self.vmo(id).map_or(0, |v| v.committed.unclean_count())
    }

    /// May a mapping of `page` of VMO `id` be writable (T317)? Always, but for a page of a pager's VMO that is not dirty: it is mapped read-only
    /// until a store makes it so (`page_for`), and a writeback's begin takes the write permission away again. **A writable translation of a page
    /// of a pager's VMO exists only while the page is dirty** (INVARIANTS PG2).
    fn writable_page(&self, id: u64, page: u64) -> bool {
        match self.vmo(id) {
            Some(v) if v.pager.is_some() => v.committed.state(page) == Some(PageState::Dirty),
            // (VID5: the source of a shallow SNAPSHOT keeps its pages, and a writable translation made after its protect walk visited the space would let a store land while
            // the copy of them is made: its pages are mapped read-only until the fence's end, and a write then upgrades the mapping in place)
            Some(v) if Self::source_fenced(v) => false,
            _ => true,
        }
    }

    /// Is `v` the source of a shallow SNAPSHOT whose copies are not made yet (VID5)?
    fn source_fenced(v: &Vmo) -> bool {
        v.pend == Pend::Source && v.holder.walk & WALK_SNAPSHOT != 0
    }

    /// `page` of VMO `id` was used (a read through the kernel, a fault, a mapping's first use after the aging pass, T321): the node that holds the frame
    /// the page shows (the VMO's own, or an ancestor's: a PRIVATE child of a pager's VMO reads the pager's page) is told, so that the reclaim sweep leaves
    /// the page its second chance. Nothing for a page nobody holds or a node that is not a pager's. Never allocates. **One climb to find the node** (a caller that has just
    /// climbed for the page, a fault, passes what it found: `touch_at`).
    pub fn touch(&mut self, id: u64, page: u64) {
        let Some(at) = self.chain_start(id, page, None) else {
            return;
        };
        if let ChainStep::Found {
            node,
            page,
            entry: Entry::Frame(_),
            ..
        } = self.chain_all(at, ChainGoal::Entry)
        {
            self.touch_at(node, page);
        }
    }

    /// `touch` for the node and page a climb found the frame in (no second climb).
    pub fn touch_at(&mut self, node: u64, page: u64) {
        let Some(mut v) = Self::vmo_in(&mut self.slots, node) else {
            return;
        };
        // (one lookup for a page that has a frame: its bit, and for an ordinary VMO's page, T324: it is not a victim of the swap-out sweep's next round, and
        // a use ends a write-out of it that is under way (a mapping may come of this, and the copy written out would be stale), so the page is a candidate
        // again and a sweep that found nothing to take is due)
        let ordinary = v.pager.is_none();
        if let Some(true) = v.committed.used(page, ordinary) {
            drop(v);
            self.set_bit(F_SWAP_DUE, true);
        }
    }

    /// `touch` for the pages `first .. end` of VMO `id`.
    pub fn touch_range(&mut self, id: u64, first: u64, end: u64) {
        let mut p = first;
        while p < end {
            self.touch(id, p);
            p = p.saturating_add(1);
        }
    }

    /// Is a reclaim sweep of this family due (a clean page of a pager's VMO may be there, T321)? The holder of the families keeps the family on its
    /// reclaim list while this is true.
    pub fn has_reclaim(&self) -> bool {
        self.bit(F_RECLAIM_DUE) && !self.is_empty()
    }

    /// One step of the reclaim sweep (T321, NT's working-set aging with a standby list's oldest-first order, as a clock): in the family's pager VMOs, from the
    /// place the last step left off, the next leaf that has a clean page. The clean pages of it that were used since the sweep last passed are aged
    /// (their `recent` bit cleared: the caller takes the accessed flag from their mappings, `AddressSpace::age_vmo_pages`), and the first run of clean pages
    /// that were not is named as the victims. A page that is dirty or in transit is never aged or named; neither is a page of a LARGE VMO, a read-only
    /// child or a node that is not a pager's. `None` when the sweep has been round the family and found no clean page (nothing is due then).
    /// **Nothing is dropped here**: the caller drops the run with the decommit's steps (`range_begin` and on), which skip a page that went dirty
    /// meanwhile.
    ///
    /// `nonpaged` says whether a job is NONPAGED (T323, `Jobs::is_nonpaged`): no page of a VMO charged to one is ever chosen.
    pub fn reclaim_scan(&mut self, nonpaged: &mut dyn FnMut(JobId) -> bool) -> Option<ReclaimPick> {
        self.sweep(false, nonpaged)
    }

    /// The sweep of `reclaim_scan` (`anon` false) or of the swap-out sweep (`anon` true, T324: over the resident anonymous pages of the family's plain
    /// VMOs, with a place of its own).
    fn sweep(
        &mut self,
        anon: bool,
        nonpaged: &mut dyn FnMut(JobId) -> bool,
    ) -> Option<ReclaimPick> {
        let n = self.slots.len();
        let (at, mut page) = if anon {
            (self.sw_slot, self.sw_page)
        } else {
            (self.rc_slot, self.rc_page)
        };
        let mut i = usize::try_from(at).unwrap_or(0);
        for _ in 0..=n {
            if i >= n {
                i = 0;
                page = 0;
            }
            if let Some(id) = self.sweepable(i, anon, nonpaged) {
                if let Some(sc) = Self::vmo_in(&mut self.slots, id)
                    .and_then(|mut v| v.committed.reclaim_scan(page))
                {
                    // (a slot index fits 32 bits, as the id that carries it: `id_at`)
                    let at = u32::try_from(i).unwrap_or(0);
                    if anon {
                        (self.sw_slot, self.sw_page) = (at, sc.next);
                        self.set_bit(F_SWAP_DUE, true);
                    } else {
                        (self.rc_slot, self.rc_page) = (at, sc.next);
                        self.set_bit(F_RECLAIM_DUE, true);
                    }
                    return Some(ReclaimPick {
                        vmo: self.vr(id),
                        base: sc.base,
                        aged: sc.aged,
                        run: sc.run,
                    });
                }
            }
            i = i.saturating_add(1);
            page = 0;
        }
        if anon {
            (self.sw_slot, self.sw_page) = (0, 0);
            self.set_bit(F_SWAP_DUE, false);
        } else {
            (self.rc_slot, self.rc_page) = (0, 0);
            self.set_bit(F_RECLAIM_DUE, false);
        }
        None
    }

    /// The id of the VMO in slot `i`, if the sweep (`anon`: the swap-out one) takes pages of it. The swap-out sweep passes over the nodes that hold the
    /// frozen image's frames (DL10: they are pinned). A frame of its own (KT13).
    #[inline(never)]
    fn sweepable(
        &self,
        i: usize,
        anon: bool,
        nonpaged: &mut dyn FnMut(JobId) -> bool,
    ) -> Option<u64> {
        let s = self.slots.get(i)?;
        let v = s.vmo.as_ref()?;
        let theirs = if anon {
            Self::swappable(v)
        } else {
            Self::reclaimable(v)
        };
        if !theirs || nonpaged(v.job) {
            return None;
        }
        let id = self.id_at(i, s.gen);
        (!(anon && self.holds_image(id))).then_some(id)
    }

    /// A swap area was attached: the resident pages this family already has are candidates of the swap-out sweep (T324).
    pub fn mark_swap_due(&mut self) {
        self.set_bit(F_SWAP_DUE, true);
    }

    /// Is a swap-out sweep of this family due (a resident anonymous page may be there, T324)?
    pub fn has_swap(&self) -> bool {
        self.bit(F_SWAP_DUE) && !self.is_empty()
    }

    /// One step of the swap-out sweep (T324): `reclaim_scan`'s over the resident anonymous pages (no pager, not LARGE, not a read-only child, not busy) of the
    /// family's plain VMOs, hidden nodes included (a SNAPSHOT's pages may go out). The pages a step names are the victims **of the caller's choice to begin a
    /// write-out of**; nothing changes here but the bits the sweep clears. A page in transit (one written out already, or being) is never named.
    pub fn swap_scan(&mut self, nonpaged: &mut dyn FnMut(JobId) -> bool) -> Option<ReclaimPick> {
        self.sweep(true, nonpaged)
    }

    /// A hold of VMO `id` ended (a range call, a walk, a SNAPSHOT's pending copy): the family's sweeps are due again if the VMO is theirs to take pages of and
    /// holds a frame. A sweep step that met the VMO held passed it over, and a round that found nothing else cleared the family's due bit and took it off the
    /// sweep's queue; the end of the hold is the event that makes the pages candidates again (with nothing else to set the bit, a family whose only resident
    /// VMO was held at a step was never swept again: a thread starved for a frame found no page to write out). The caller holds the family's lock; the
    /// section's end queues the family. A VMO that went is passed over. A frame of its own (KT13).
    ///
    /// The sweeps' own job filter (a NONPAGED job, or one no swap area covers: `ksys::swap::swap_pick`) is not consulted here, as `page_make`'s re-arm does
    /// not: such a family costs one empty round per hold end, a bounded step that clears the bit again.
    #[inline(never)]
    fn hold_ended(&mut self, id: u64) {
        let (swap, reclaim) = match self.vmo(id) {
            Some(v) if !v.committed.is_empty() => (
                crate::swap::on() && Self::swappable(v),
                Self::reclaimable(v),
            ),
            _ => return,
        };
        if swap {
            self.set_bit(F_SWAP_DUE, true);
        }
        if reclaim {
            self.set_bit(F_RECLAIM_DUE, true);
        }
    }

    /// May the swap-out sweep take pages of this VMO?
    fn swappable(v: &Vmo) -> bool {
        v.pager.is_none()
            && v.kind == VmoKind::Plain
            && !v.read_only
            && !v.large
            && !Self::walking(v)
            && !v.holder.range
            // (VID5: a frame staged for a shallow SNAPSHOT's copy is not the sweep's: the fill would meet it in transit)
            && v.pend == Pend::None
    }

    /// May the sweep take pages of this VMO: a pager's, with pages of its own, that is not a LARGE VMO or a read-only child, and that no chunked
    /// decommit has hold of (it would be refused `Busy`)?
    fn reclaimable(v: &Vmo) -> bool {
        v.pager.is_some()
            && v.kind == VmoKind::Plain
            && !v.read_only
            && !v.large
            && !v.hidden
            && !Self::walking(v)
            && !v.holder.range
        // (no count of the clean pages here: that walks every leaf for each step of the sweep, and `PageMap::reclaim_scan` finds the next clean leaf from
        // the cursor on its own, so a pass over a family costs its leaves once, not once a step, T321 review 9)
    }

    /// The pages of the pager's VMO `id` that `mask` names (bit `i` is page `base + i`) are used again after a victim test found their mappings
    /// accessed: the sweep leaves them (their `recent` bit set).
    pub fn reclaim_keep(&mut self, id: u64, base: u64, mask: u64) {
        let mut m = mask;
        while m != 0 {
            let bit = u64::from(m.trailing_zeros());
            m &= m.saturating_sub(1);
            self.touch(id, base.saturating_add(bit));
        }
    }

    /// Page `page` of VMO `id` (a pager's, with a frame there) was written: dirty now (a no-op for anything else). The first page to go dirty since the
    /// pager last asked owes it a notice (a request of kind WRITEBACK, `take_notice`), once.
    #[inline(never)]
    fn mark_dirty(&mut self, id: u64, page: u64) {
        let Some(mut v) = Self::vmo_in(&mut self.slots, id) else {
            return;
        };
        if v.pager.is_none() || !v.committed.mark_dirty(page) || v.told {
            return;
        }
        v.told = true;
        // (a notice still owed is owed once: the pager may look (`dirty_query`, which re-arms `told`) before the memory worker has sent it, OMM4)
        if !v.notice_due {
            v.notice_due = true;
            self.notices_due = self.notices_due.saturating_add(1);
        }
    }

    /// The dirty notice owed to a pager, if one is (taken: it is not owed again). `None` when none is.
    pub fn take_notice(&mut self) -> Option<DirtyNotice> {
        if self.notices_due == 0 {
            return None;
        }
        let mut found = None;
        for i in 0..self.slots.len() {
            let Some(slot) = self.slots.get(i) else {
                continue;
            };
            if slot.vmo.as_ref().is_some_and(|v| v.notice_due) {
                found = Some((i, slot.gen));
                break;
            }
        }
        let Some((i, gen)) = found else {
            // (no VMO owes one: the count is put right, so the family is not queued for a notice nobody owes)
            self.notices_due = 0;
            return None;
        };
        let id = self.id_at(i, gen);
        let mut v = Self::vmo_in(&mut self.slots, id)?;
        v.notice_due = false;
        let first = v.committed.first_dirty_run(0, v.pages);
        let (pager, key) = v.pager.map_or((0, 0), |t| (t.pager(), t.key));
        if first.is_none() {
            v.told = false; // (nothing to tell: the next page to go dirty owes the notice)
        }
        drop(v);
        self.notices_due = self.notices_due.saturating_sub(1);
        // (nothing dirty any more: the page was written back or shrunk away before the notice went, so there is nothing to tell)
        let (page, pages) = first?;
        Some(DirtyNotice {
            pager,
            vmo: self.vr(id),
            key,
            page,
            pages,
        })
    }

    /// The notice for VMO `id` could not be written (the pager's channel was full): the pager is not told, so the next page to go dirty owes one again.
    pub fn notice_undelivered(&mut self, id: u64) {
        if let Some(mut v) = Self::vmo_in(&mut self.slots, id) {
            v.told = false;
        }
    }

    /// The dirty runs of the pager's VMO `id` inside pages `first .. first + count`, as (first page, pages): up to `out.len()` of them go to
    /// `out`; returns (runs written, runs in all) as Zircon's `actual` and `avail`. A query whose window reaches the VMO's end (the whole VMO, or the
    /// last piece of a look in pieces: a range call names at most `MAX_PAGER_RANGE_PAGES`, KW1) is the pager looking: the next page to go dirty is
    /// announced again (`told` cleared). Pages in transit are not listed.
    pub fn dirty_query(
        &mut self,
        id: u64,
        first: u64,
        count: u64,
        out: &mut [(u64, u64)],
    ) -> Result<(usize, usize), VmoError> {
        let mut v = Self::vmo_in(&mut self.slots, id).ok_or(VmoError::Gone)?;
        let end = Self::pager_window(&v, first, count)?;
        // (STR3: the look reaches the end of the file, not the end of a VMO of the largest size, which a window of at most MAX_PAGER_RANGE_PAGES never could)
        if end >= v.file_end() {
            v.told = false;
        }
        Ok(v.committed.dirty_runs(first, end, out))
    }

    /// Begin a writeback of pages `first .. first + count` of the pager's VMO `id`: each dirty page is in transit (T317). Returns how many changed.
    /// **The caller then takes the write permission off every mapping of the range, in every address space, and has every hart drop its
    /// translations, before it answers the pager** (`AddressSpace::write_protect_vmo_range`, TLB2): until then a store may still go through a
    /// translation that was cached, and the pager reads the page only after the call returns, so such a store is in what it writes.
    pub fn writeback_begin(&mut self, id: u64, first: u64, count: u64) -> Result<u64, VmoError> {
        let mut v = Self::vmo_in(&mut self.slots, id).ok_or(VmoError::Gone)?;
        let end = Self::pager_window(&v, first, count)?;
        // (T335 C: a writeback's walk, or a supply's, is under way: the pages it is taking write from must not change state under it)
        if Self::held_off(&v) {
            drop(v);
            return Err(self.held_refused(id));
        }
        Ok(v.committed.begin_writeback(first, end))
    }

    /// End a writeback of pages `first .. first + count` of the pager's VMO `id`: each page still in transit is clean (a page written since the
    /// begin is dirty and stays so). Returns how many became clean.
    ///
    /// STR16, a file VMO a pager made: **the one path that makes the pager hold more.** A cleaned page's `z` is 4096 (the pager holds the corrected copy). If a cleaned page is the page at the
    /// watermark (the page that holds it, or starts at it), the watermark rises to the end of the run that begins there and goes on over pages the pager holds whole (cleaned by this call, marked
    /// frames and owed pages with `z` 4096), each mark it passes taken off and each owed page it passes made nothing. It stops at the first other page (absent, a kernel zero page, a page dirty that was
    /// never the pager's, a page with `z` below 4096), at the window's end and at the file's last page. Each cleaned page still above it is marked `PAGER_HAS`. The window is worked in pieces of a
    /// leaf's width, a mask operation each. A rise moves the watermark only over pages the pager holds, which are asked for before and after, so **no climb's answer changes and the family's shape is
    /// not bumped**.
    pub fn writeback_done(
        &mut self,
        jobs: &mut dyn JobsAt,
        id: u64,
        first: u64,
        count: u64,
    ) -> Result<u64, VmoError> {
        let mut v = Self::vmo_in(&mut self.slots, id).ok_or(VmoError::Gone)?;
        let end = Self::pager_window(&v, first, count)?;
        // (T335 C: a writeback's begin is still taking the write permission away: a page made clean now could be stored to through a translation the
        // walk has not reached, and the store would be lost)
        if Self::walking(&v) {
            drop(v);
            return Err(self.held_refused(id));
        }
        let file = v.has_pager();
        let before = v.committed.leaf_count();
        let mut cleaned = 0u64;
        let mut at = first;
        while at < end {
            let to = end.min(at.saturating_add(crate::pagemap::CHUNK));
            let mask = if file {
                v.committed.transit_mask(at, to)
            } else {
                0
            };
            cleaned = cleaned.saturating_add(v.committed.end_writeback(at, to));
            if file && mask != 0 {
                v.pager_holds_more(at, to, mask);
            }
            at = to;
        }
        if file {
            v.credit_leaves(jobs, before);
        }
        drop(v);
        if cleaned > 0 {
            self.set_bit(F_RECLAIM_DUE, true); // (the pages are clean now: the sweep may take them, T321)
        }
        Ok(cleaned)
    }

    /// `v` is a pager's VMO and the pages `first .. first + count` lie inside it: the end of the range.
    fn pager_window(v: &Vmo, first: u64, count: u64) -> Result<u64, VmoError> {
        if v.pager.is_none() {
            return Err(VmoError::NotSuppliable);
        }
        match first.checked_add(count) {
            Some(end) if end <= v.pages => Ok(end),
            _ => Err(VmoError::OutOfRange),
        }
    }

    /// A file VMO a pager makes (`pager_create_vmo`, STR3, STR22): a pager's VMO of the largest size, `abi::user::TOP`, with a content size `content` (a `FileRec`, made before the
    /// VMO so that a refusal makes nothing: `NoMemory`). The size never changes; the content size does (`vmo_set_content_size`, a stream write), and the pager is asked for nothing at or
    /// past the end of the last page that holds content.
    #[allow(clippy::too_many_arguments)] // (the call's parts, as `create_pager_in` has them, and the record's hold node (STR14); the tests name each)
    pub fn create_pager_file_in(
        &mut self,
        jobs: &mut dyn JobsAt,
        job: JobId,
        (pager, obj): (u64, Option<crate::object::ObjId>),
        key: u64,
        (content, now): (u64, u64),
        uid: u64,
        node: crate::sched::Tid,
    ) -> Result<VmoRef, VmoError> {
        if content > abi::user::TOP {
            return Err(VmoError::OutOfRange);
        }
        // (STR7: the room for the note this file's last outside holder's end leaves, made before the record, and the file counted: a hold's end never allocates)
        self.reserve_file_note()?;
        let rec = file::new_file(content, node)?;
        let r = self.create_pager_in(
            jobs,
            abi::user::TOP / PAGE_SIZE,
            job,
            (pager, obj),
            key,
            uid,
        );
        // (the node is the record's only once the record is stored: on an error the caller keeps it, and retires it. The VMO was made by the call above, under this same `&mut self`,
        // so it is in its slot: the `else` is not reached, and if it were there is no VMO at `r.id` to be left without a record, so nothing is left behind)
        let Some(mut v) = Self::vmo_in(&mut self.slots, r.id) else {
            return Err(VmoError::Gone);
        };
        v.file = Some(rec);
        v.fbits |= FB_NOTED;
        v.content = content;
        v.modified_ns = now;
        self.file_recs = self.file_recs.saturating_add(1);
        Ok(r)
    }

    /// A VMO whose pages come from `pager` (MM9): nothing is committed; an access to a page nobody has supplied is a `NeedPager`. The key is what
    /// the pager's requests for it carry; `obj` the pager's object, recorded beside its number (OMM1: a need names it, with no table).
    fn create_pager_in(
        &mut self,
        jobs: &mut dyn JobsAt,
        pages: u64,
        job: JobId,
        (pager, obj): (u64, Option<crate::object::ObjId>),
        key: u64,
        uid: u64,
    ) -> VmoRef {
        // (charged page by page as `pager_supply` delivers, OD192 point 5)
        let r = self.create_node(
            jobs,
            pages,
            job,
            (false, 0, 0),
            (uid, (pages.saturating_mul(PAGE_SIZE), 0)),
        );
        if let Some(mut v) = Self::vmo_in(&mut self.slots, r.id) {
            v.pager = PagerTag::new(pager, key, obj);
            v.fbits |= FB_NOTED;
        }
        self.pager_vmos = self.pager_vmos.saturating_add(1);
        // (the kernel made the room before, `reserve_pager_note`: a call that did not (a host test's) has the room made here, where nothing is lost for its failing)
        let _ = self.reserve_gone(0);
        r
    }

    /// Make the room for the note of one more pager VMO's going (call before `create_pager_in`; NO_MEMORY, nothing changed): the notes owed and the pager VMOs held are all
    /// within the room, so the free of any of them never allocates.
    pub fn reserve_pager_note(&mut self) -> Result<(), abi::status::Status> {
        self.reserve_gone(1)
    }

    fn reserve_gone(&mut self, more: usize) -> Result<(), abi::status::Status> {
        let want = (self.pager_vmos as usize).saturating_add(more);
        self.gone
            .try_reserve(want)
            .map_err(|_| abi::status::Status::NoMemory)
    }

    /// The pager VMO that went whose waits are still to end (its uid and its pager's object), taken: `None` when none is. The caller ends the family's section, then ends the
    /// waits (`ksys::pager::pager_send_notice`).
    pub fn take_gone(&mut self) -> Option<(u64, crate::object::ObjId)> {
        self.gone.pop()
    }

    /// The pager, key and pager object of a VMO made by `create_pager_in`.
    pub fn pager_of(&self, id: u64) -> Option<(u64, u64, Option<crate::object::ObjId>)> {
        self.vmo(id)
            .and_then(|v| v.pager)
            .map(|t| (t.pager(), t.key, t.obj()))
    }

    /// Give pages `spage ..` of `src` to pages `dpage .. dpage + count` of the pager VMO `dst` (MM9 `pager_supply`): the frames **move**, nothing
    /// is copied, and the destination's job is charged for them one page at a time (OD192). The source must be a plain VMO of its own (no
    /// parent, no children, no pager) with every page of the range committed, and **the caller has already unmapped those pages from every
    /// address space** (a frame a mapping still holds is `NotSuppliable`). A destination page that has a frame already is left as it is, and the
    /// source keeps its page. On `Err((moved, e))` the first `moved` pages did move.
    /// Everything `supply` checks about its arguments except that no mapping holds a source frame: the caller runs this **before** it unmaps
    /// the source, so a call that is going to be refused takes no translation away.
    pub fn supply_check(
        &self,
        dst: u64,
        dpage: u64,
        count: u64,
        src: u64,
        spage: u64,
    ) -> Result<(), VmoError> {
        supply_judge(
            self.supply_side(dst, dpage, count),
            dpage,
            self.supply_side(src, spage, count),
            spage,
            count,
        )
    }

    /// What `supply_check` needs to know of one side of a supply (T305 B: the two sides are in two families, each asked under its own):
    /// `None` when VMO `id` is gone.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: page + i < page + count, which is checked against the size first (no overflow: checked_add)
    pub fn supply_side(&self, id: u64, page: u64, count: u64) -> Option<SupplySide> {
        let v = self.vmo(id)?;
        let in_range = page.checked_add(count).is_some_and(|end| end <= v.pages);
        Some(SupplySide {
            pager: v.pager.is_some(),
            plain: v.kind == VmoKind::Plain,
            held: Self::held_off(v),
            own: v.kind == VmoKind::Plain
                && !v.large
                && v.pager.is_none()
                && v.parent.is_none()
                && v.children.is_empty()
                && !v.hidden,
            pages: v.pages,
            // (a page out on swap is committed, as `is_committed` and `vmo_read` count it, T389: `supply_swap_ready` then waits for it)
            committed: in_range
                && (0..count).all(|i| {
                    v.committed.contains(page + i) || v.committed.swap_slot(page + i).is_some()
                }),
        })
    }

    /// Does the page of a pager's VMO still have to be supplied (the VMO is there and has no frame for it)?
    pub fn still_needed(&self, need: PagerNeed) -> bool {
        self.vmo(need.vmo.id).is_some_and(|v| {
            v.uid == need.vmo.uid
                && v.pager.is_some()
                && v.file_end() > need.page
                && !v.committed.contains(need.page)
                // (STR16: a page a cut and a growth made the kernel's zeros since the request is no wait: the waiter looks again and finds zeros)
                && !v.zero_filled(need.page)
        })
    }

    /// The page a swap read is for is still out on swap at the slot the need named (T324): the VMO is there and its entry for the page is that slot.
    pub fn swap_still_needed(&self, need: PagerNeed) -> Option<u64> {
        self.vmo(need.vmo.id)
            .filter(|v| v.uid == need.vmo.uid)
            .and_then(|v| v.committed.swap_slot(need.page))
            .filter(|slot| slot >> crate::job::SWAP_AREA_SHIFT == u64::from(need.pager))
    }

    /// The whole move in one store (`vmofam::supply` over this store alone): what the host tests and a store of every VMO use.
    #[allow(clippy::too_many_arguments)]
    pub fn supply<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        jobs: &mut dyn JobsAt,
        dst: u64,
        dpage: u64,
        count: u64,
        src: u64,
        spage: u64,
    ) -> Result<u64, (u64, VmoError)> {
        let (dst, src) = (self.vr(dst), self.vr(src));
        let mut one = crate::vmofam::Single::new(mm, self, jobs);
        crate::vmofam::supply(&mut one, (dst, dpage), count, (src, spage))
    }

    /// The source's pages that a write-out is under way for are clean again (a supply takes them: T324). A page out on swap is **not** read back here (T389): it is
    /// committed, and the move meets it as a page with no frame to take (`supply_out`): where the destination has the page already nothing is needed of it, and
    /// where it has not the supply waits for the swap read and goes on from that page (`SupplyStep::Swap`, with the need `post_supply_swap_need` posts).
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: spage + i < spage + count, which the caller checked against the size
    fn supply_swap_ready(&mut self, src: u64, spage: u64, count: u64) {
        let Some(s) = self.vmo(src) else {
            return; // (`supply_hold` says so)
        };
        if s.pager.is_some() || spage.saturating_add(count) > s.pages {
            return;
        }
        if let Some(mut v) = Self::vmo_in(&mut self.slots, src) {
            for i in 0..count {
                v.committed.cancel_transit(spage + i);
            }
        }
    }

    /// The need of a supply that met a source page out on swap the destination lacks (T389): the swap read of page `page` of `src`, asked for with the run of `run`
    /// pages the supply still has to move from it (the swap pager begins the reads of the pages of the run that are out on swap too, as far as its window goes, so the
    /// supply does not wait for them one at a time). The same need `vmo_read` posts. Returns whether a need was posted (false: the page is not out on swap now).
    pub fn post_supply_swap_need(&mut self, src: u64, page: u64, run: u64) -> bool {
        if self
            .vmo(src)
            .is_none_or(|v| v.committed.swap_slot(page).is_none())
        {
            return false;
        }
        match self.post_swap_need(src, page) {
            Some(mut need) => {
                need.pages = u32::try_from(run.max(1)).unwrap_or(u32::MAX);
                self.need = Some(need);
                true
            }
            None => false,
        }
    }

    /// Is a walk over the VMO's mappings under way that holds other changes to its pages off (T335 slice C: a supply's, a SNAPSHOT's, a writeback
    /// begin's)? A call that would change the VMO's pages, its family or its writeback state meanwhile is refused `Busy` (a refusal: its need is posted).
    fn walking(v: &Vmo) -> bool {
        v.holder.walk != 0
    }

    /// Is the VMO held by a range call (`busy`) or a walk (`walking`)? A frame of its own (KT13: the callers are near their budget).
    #[inline(never)]
    fn held_off(v: &Vmo) -> bool {
        v.holder.held()
    }

    /// Is a walk over the mappings of VMO `id` under way (`walking`)?
    pub fn is_walking(&self, id: u64) -> bool {
        self.vmo(id).is_some_and(Self::walking)
    }

    /// The SNAPSHOT fence (T335 slice C): `source` and `child` (the SNAPSHOT just attached, in this same hold of the family's lock) are being walked
    /// until `snapshot_unfence`. Meanwhile a write to a page either does not own is `FaultError::Fenced` (no frame is taken) and every call that
    /// would change their pages or their family is refused `Busy`.
    pub fn snapshot_fence(&mut self, source: u64, child: u64) {
        let walker = self.section_thread();
        for id in [source, child] {
            if let Some(mut v) = Self::vmo_in(&mut self.slots, id) {
                v.holder.raise(WALK_SNAPSHOT, walker);
            }
        }
    }

    /// The end of the SNAPSHOT fence `snapshot_fence` set, in the walk's last section (a VMO that went meanwhile is passed over).
    ///
    /// **A shallow SNAPSHOT's copies are made here** (VID5, OD418 (4)): by now the protect walk has taken the write permission off every mapping of the source,
    /// and a write to the source is held off (`Pend::Source`) so nothing changes its pages, so the frames staged in the child's index are filled from the source's
    /// own pages (at most `SHALLOW_COPY_PAGES` copies, in this section, a bounded hold), and the walk's reference on the source is given up. The snapshot's instant
    /// is the end of the protect walk, as the hidden node's is.
    pub fn snapshot_unfence<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        jobs: &mut dyn JobsAt,
        source: VmoRef,
        child: VmoRef,
    ) {
        self.fill_staged(mm, source, child);
        // (the refs, not ids: the walk is kept across sections, and a VMO that went meanwhile may have its place made again; a ref whose uid is not the place's is passed over)
        let mut held = false;
        for r in [source, child] {
            if let Some(mut v) = Self::vmo_in(&mut self.slots, r.id).filter(|v| v.uid == r.uid) {
                v.holder.walk &= !WALK_SNAPSHOT;
                v.ended = v.ended.wrapping_add(1);
                held |= r.id == source.id
                    && core::mem::replace(&mut v.pend, Pend::None) == Pend::Source;
                if r.id == child.id {
                    v.pend = Pend::None;
                }
            }
        }
        for r in [source, child] {
            if self.vmo(r.id).is_some_and(|v| v.uid == r.uid) {
                self.hold_ended(r.id);
            }
        }
        if held {
            // (the walk's reference on the source: the last one may be the walk's, and then the source goes now)
            let _ = self.release(mm, jobs, source.id);
        }
    }

    /// `snapshot_unfence`'s copies: each frame staged in the child's index is filled from the source's own page it stands for (the child's page `q` is the source's
    /// page `q + offset`, the difference of the two links to their hidden parent). A child that went meanwhile has nothing to fill. A frame of its own (KT13).
    #[inline(never)]
    fn fill_staged<M: PhysMem>(&mut self, mm: &mut Mm<M>, source: VmoRef, child: VmoRef) {
        let live = |s: &Self, r: VmoRef| s.vmo(r.id).filter(|v| v.uid == r.uid).is_some();
        if !live(self, child) || self.vmo(child.id).is_none_or(|c| c.pend != Pend::Child) {
            return;
        }
        // (the walk's reference keeps the source: `snapshot_shallow`)
        if !live(self, source) {
            debug_assert!(
                false,
                "the source of a pending copy went with the walk's reference held"
            );
            return;
        }
        let (Some(cv), Some(sv)) = (self.vmo(child.id), self.vmo(source.id)) else {
            return;
        };
        if cv.pend != Pend::Child {
            return;
        }
        let (Some(cl), Some(sl)) = (cv.parent, sv.parent) else {
            debug_assert!(false, "a pending child or its source has no parent");
            return;
        };
        debug_assert!(
            cl.id == sl.id,
            "a shallow SNAPSHOT's two links name two parents"
        );
        let offset = cl.offset.wrapping_sub(sl.offset);
        let mut at = 0;
        let mut copied = 0u64;
        while let Some((q, entry)) = cv.committed.next_entry_at_or_after(at) {
            at = q.saturating_add(1);
            let Entry::Frame(to) = entry else { continue };
            let from = sv.committed.get(q.wrapping_add(offset));
            debug_assert!(
                from.is_some(),
                "the source lost the page a copy was staged for"
            );
            if let Some(from) = from {
                copy_frame(mm, from, to);
            }
            copied = copied.saturating_add(1);
        }
        debug_assert!(
            copied <= SHALLOW_COPY_PAGES,
            "more copies than the plan allows"
        );
    }

    /// The thread this section runs for (`set_logger`), as a walker: `None` when nobody set it (a host test's store of every VMO).
    fn section_thread(&self) -> Option<crate::sched::Tid> {
        (self.logger != 0).then_some(self.logger)
    }

    /// Thread `tid` holds VMO `id` (OMM2): the thread a fenced access lends to. The fence-up calls set it themselves (`snapshot_fence`, `supply_hold`,
    /// `protect_begin`, `range_begin`); this is for a holder that puts a fence up some other way, and for the host tests.
    pub fn set_walker(&mut self, id: u64, tid: crate::sched::Tid) {
        if let Some(mut v) = Self::vmo_in(&mut self.slots, id) {
            v.holder.tid = tid;
        }
    }

    /// The range call that holds VMO `id` is the kernel's reclaim of clean pages (STR4): the grants of the pages it takes stay.
    pub fn set_range_reclaim(&mut self, id: u64) {
        if let Some(mut v) = Self::vmo_in(&mut self.slots, id) {
            if v.holder.range {
                v.holder.reclaim = true;
            }
        }
    }

    /// The thread idle-pass holder `tid` 0: VMO `id`'s range call is run by a thread that cannot be lent to (the idle hart's reclaim pass: it is never switched
    /// out in the middle of the pass, so it ends within `IDLE_STEPS` and a waiter sleeps without lending, NR2).
    pub fn set_range_unlendable(&mut self, id: u64) {
        if let Some(mut v) = Self::vmo_in(&mut self.slots, id) {
            if v.holder.range {
                v.holder.tid = 0;
            }
        }
    }

    /// The thread that holds VMO `r` (`None`: no thread is recorded, or the VMO went: a `VmoRef` whose id names another VMO now has none).
    pub fn walker(&self, r: VmoRef) -> Option<crate::sched::Tid> {
        self.vmo(r.id)
            .filter(|v| v.uid == r.uid)
            .map(|v| v.holder.tid)
            .filter(|&t| t != 0)
    }

    /// What holds VMO `r` off, for a call it refused (NR2): `None` when the VMO is gone (a `VmoRef` whose id names another VMO now is gone: the hold it meant
    /// ended with its VMO); else the VMO's end counter, and, if something holds it, the thread to lend to (`Some(None)`: held, nobody to lend to).
    pub fn holder_view(&self, r: VmoRef) -> Option<(u64, Option<Option<crate::sched::Tid>>)> {
        let v = self.vmo(r.id).filter(|v| v.uid == r.uid)?;
        let tid = Some(v.holder.tid).filter(|&t| t != 0);
        Some((u64::from(v.ended), v.holder.held().then_some(tid)))
    }

    /// The hold thread `tid` ran over VMO `r` has ended and its sleepers were woken: the holder's thread goes, unless a later hold took the VMO over.
    pub fn clear_walker(&mut self, r: VmoRef, tid: crate::sched::Tid) {
        if let Some(mut v) = Self::vmo_in(&mut self.slots, r.id).filter(|v| v.uid == r.uid) {
            if v.holder.tid == tid && !v.holder.held() {
                v.holder.tid = 0;
            }
        }
    }

    /// Is VMO `id` fenced by a SNAPSHOT walk under way?
    pub fn is_snapshotting(&self, id: u64) -> bool {
        self.vmo(id)
            .is_some_and(|v| v.holder.walk & WALK_SNAPSHOT != 0)
    }

    /// A `pager_writeback_begin` of VMO `id` walks its mappings from here until `protect_end` (T335 slice C): another walk, range call, supply,
    /// writeback or reclaim of the VMO is refused `Busy` meanwhile. `Busy` when a walk is under way already, and nothing is changed.
    pub fn protect_begin(&mut self, id: u64) -> Result<(), VmoError> {
        let walker = self.section_thread();
        let mut v = Self::vmo_in(&mut self.slots, id).ok_or(VmoError::Gone)?;
        // (NR2: a range call and a walk exclude each other, one holder at a time)
        if Self::held_off(&v) {
            drop(v);
            return Err(self.held_refused(id));
        }
        v.holder.raise(WALK_PROTECT, walker);
        Ok(())
    }

    /// The end of the walk `protect_begin` started.
    pub fn protect_end(&mut self, id: u64) {
        let ended = if let Some(mut v) = Self::vmo_in(&mut self.slots, id) {
            v.holder.walk &= !WALK_PROTECT;
            v.ended = v.ended.wrapping_add(1);
            true
        } else {
            false
        };
        if ended {
            self.hold_ended(id);
        }
    }

    /// The first section of a `pager_supply` (T335 slice C, T305 B): the source's pages are checked (a page out on swap is committed: the move meets it, T389; no range call or walk under way; inside the source; every page committed), except that
    /// they may still be mapped (the walk that follows takes them out of every space; `supply_held_ready` checks that none is held then, and
    /// `vmofam::supply_held` moves them), and the source is marked as
    /// supplying until `supply_end`: from here a fault on it is `Fenced` (none can map a page again before the frames move), and every call that would
    /// change it is refused `Busy`.
    pub fn supply_hold(&mut self, src: u64, spage: u64, count: u64) -> Result<(), VmoError> {
        self.supply_swap_ready(src, spage, count);
        let s = self.vmo(src).ok_or(VmoError::Gone)?;
        // (DSC4: a supply takes the source's pages, which would leave zeros where a sealed VMO's bytes were)
        Self::sealed_by(s, abi::vmo_seals::WRITE)?;
        if Self::held_off(s) {
            return Err(self.held_refused(src));
        }
        let send = spage.checked_add(count).ok_or(VmoError::OutOfRange)?;
        if send > s.pages {
            return Err(VmoError::OutOfRange);
        }
        // (a page out on swap is committed: it is met by the move, T389)
        if (spage..send).any(|p| s.committed.get(p).is_none() && s.committed.swap_slot(p).is_none())
        {
            return Err(VmoError::NotSuppliable);
        }
        let walker = self.section_thread();
        if let Some(mut v) = Self::vmo_in(&mut self.slots, src) {
            v.holder.raise(WALK_SUPPLYING, walker);
        }
        Ok(())
    }

    /// The last section's check of a supply `supply_hold` began: every page of the range is still committed and held by nothing but the source (no
    /// mapping is left: the walk took them out, and the fence kept them out): the check `supply_out` makes again of each batch, made for the whole
    /// range before the first batch moves, so that a range refused for a page near its end moves nothing.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: spage + i < spage + count, checked against the size
    pub fn supply_held_ready<M: PhysMem>(
        &self,
        mm: &Mm<M>,
        src: u64,
        spage: u64,
        count: u64,
    ) -> Result<(), VmoError> {
        let s = self.vmo(src).ok_or(VmoError::Gone)?;
        // (a walk and a range call exclude each other, NR2: while the supplying walk is up no range call holds the VMO)
        debug_assert!(
            !s.holder.range,
            "a range call holds a VMO a supplying walk holds"
        );
        if s.holder.walk & WALK_SUPPLYING == 0 {
            return Err(VmoError::Busy);
        }
        let send = spage.checked_add(count).ok_or(VmoError::OutOfRange)?;
        if send > s.pages {
            return Err(VmoError::OutOfRange);
        }
        for i in 0..count {
            match s.committed.get(spage + i) {
                Some(pfn) if mm.db.refs(pfn) == Some(1) => {}
                // (a page out on swap: no frame, nothing maps it, T389)
                None if s.committed.swap_slot(spage + i).is_some() => {}
                _ => return Err(VmoError::NotSuppliable),
            }
        }
        Ok(())
    }

    /// The end of a supply `supply_hold` started (on every path): the source's mark goes, and the threads a walk held off may look again
    /// (the end counter moves, `Vmo::ended`).
    pub fn supply_end(&mut self, src: u64) {
        let ended = if let Some(mut v) = Self::vmo_in(&mut self.slots, src) {
            v.holder.walk &= !WALK_SUPPLYING;
            v.ended = v.ended.wrapping_add(1);
            true
        } else {
            false
        };
        if ended {
            self.hold_ended(src);
        }
    }

    /// `pager_supply`'s first phase (T305 B, two families: the source's and the pager VMO's), under the source's family: pages `spage ..
    /// spage + out.len()` of `src` leave its index, each slot left a hole (its leaf stays, so `supply_back` can put a frame back without
    /// allocating), and their frames are written to `out`; they are then **in transit**, held by no VMO (the caller counts them). The source keeps
    /// its charge for them until `supply_back` settles it. Refused, with nothing taken, unless the source is a plain VMO of its own (no parent, no
    /// children, no pager), not busy, and every page of the batch has a frame held by nothing but the VMO (the caller unmapped them). The source's
    /// job.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: spage + out.len() was checked against the size (no overflow: checked_add)
    pub fn supply_out<M: PhysMem>(
        &mut self,
        mm: &Mm<M>,
        src: u64,
        spage: u64,
        out: &mut [Pfn],
    ) -> Result<JobId, VmoError> {
        let s = self.vmo(src).ok_or(VmoError::Gone)?;
        // (the supplying walk is up, and a range call cannot hold the VMO with it, NR2: `supply_held_ready` checked it)
        debug_assert!(
            !s.holder.range,
            "a range call holds a VMO a supplying walk holds"
        );
        if s.kind != VmoKind::Plain
            || s.pager.is_some()
            || s.parent.is_some()
            || !s.children.is_empty()
            || s.hidden
        {
            return Err(VmoError::NotSuppliable);
        }
        let send = spage
            .checked_add(out.len() as u64)
            .ok_or(VmoError::OutOfRange)?;
        if send > s.pages {
            return Err(VmoError::OutOfRange);
        }
        for i in 0..out.len() as u64 {
            match s.committed.get(spage + i) {
                Some(pfn) if mm.db.refs(pfn) == Some(1) => {}
                // (a page out on swap has no frame to take: its place in `out` is `NO_FRAME`, T389)
                None if s.committed.swap_slot(spage + i).is_some() => {}
                _ => return Err(VmoError::NotSuppliable),
            }
        }
        let job = s.job;
        self.supply_take(src, spage, out);
        Ok(job)
    }

    /// `supply_out`'s taking of the frames (its pages were checked): each page's frame to `out` and its slot made a hole, a page out on swap `NO_FRAME` and left as it is
    /// (T389). A frame of its own (KT13).
    #[inline(never)]
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: spage + i < spage + out.len(), checked against the size by the caller
    fn supply_take(&mut self, src: u64, spage: u64, out: &mut [Pfn]) {
        if let Some(mut v) = Self::vmo_in(&mut self.slots, src) {
            for (i, f) in out.iter_mut().enumerate() {
                let page = spage + i as u64;
                *f = if v.committed.swap_slot(page).is_some() {
                    NO_FRAME
                } else {
                    v.committed.make_hole(page).unwrap_or(0)
                };
            }
        }
    }

    /// `pager_supply`'s second phase, under the pager VMO's family: the frames in transit become pages `dpage ..` of `dst`, the destination's job
    /// charged a page for each (OD192). A destination page that has a frame already is left as it is (its waiter is served all the same; the frame
    /// goes back to the source). Stops at the first page it cannot take (the job's limit, the commit, a new leaf of the index): that page and the
    /// rest go back. Returns which frames `dst` took (bit `i` for `frames[i]`), how many pages count as supplied (the leading ones, taken or there
    /// already), and why it stopped short.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: frames.len() <= 64 (a batch, `RANGE_STEP`), so the shifts are in range; dpage + i < dend, checked
    pub fn supply_in<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        jobs: &mut dyn JobsAt,
        dst: u64,
        dpage: u64,
        frames: &[Pfn],
    ) -> (u64, u64, Option<VmoError>) {
        debug_assert!(frames.len() <= 64, "a batch is at most 64 pages");
        let d = match self.vmo(dst) {
            Some(d) => d,
            None => return (0, 0, Some(VmoError::Gone)),
        };
        if d.pager.is_none() || d.kind != VmoKind::Plain {
            return (0, 0, Some(VmoError::NotSuppliable));
        }
        if Self::held_off(d) {
            return (0, 0, Some(VmoError::Busy));
        }
        match dpage.checked_add(frames.len() as u64) {
            Some(end) if end <= d.pages => {}
            _ => return (0, 0, Some(VmoError::OutOfRange)),
        }
        let djob = d.job;
        let (mut taken, mut done) = (0u64, 0u64);
        for (i, &pfn) in frames.iter().enumerate() {
            if pfn == NO_FRAME {
                // (T389: the source's page is out on swap and has no frame to give: where the destination has the page already nothing is needed of it, and where it has not
                // the supply stops before it and waits for the swap read; the pages before it are supplied)
                if self.dest_has_page(dst, dpage + i as u64) {
                    done += 1;
                    continue;
                }
                return (taken, done, Some(VmoError::NeedPager));
            }
            match self.supply_page(mm, jobs, (dst, djob), dpage + i as u64, pfn) {
                // (a page already supplied: the waiter is served as well, and the source keeps its page)
                Ok(false) => done += 1,
                Ok(true) => {
                    taken |= 1 << i;
                    done += 1;
                }
                Err(e) => return (taken, done, Some(e)),
            }
        }
        if taken != 0 {
            self.copy_state |= F_RECLAIM_DUE; // (clean pages are there for the sweep, T321)
        }
        (taken, done, None)
    }

    /// Does the pager VMO `dst` have page `page` already, or is it no page of the file (`supply_in` leaves it as it is and the source keeps its page)?
    #[inline(never)]
    fn dest_has_page(&self, dst: u64, page: u64) -> bool {
        // (a page out on swap is supplied already: its slot is the page's only copy, and is not replaced, nor is the page charged again, T323)
        self.vmo(dst).is_some_and(|v| {
            v.committed.contains(page)
                || matches!(v.committed.entry(page), Entry::Swap(_))
                // (STR3: a page at or past the end of a file a pager made is no page of the file, which a cut may have put there since the request: not taken, the source keeps its page.
                // STR16: nor is a page the kernel zero-fills)
                || (v.has_pager() && (page >= v.file_end() || v.zero_filled(page)))
        })
    }

    /// The pages from `dpage` of the pager VMO `dst` that the destination lacks, in a row, at most `max` (T389: the run a supply's swap read asks the swap area to read ahead,
    /// which stops at a page the destination has: it is not read back for nothing). A bounded look (at most `max` pages, each O(1)). A frame of its own (KT13).
    #[inline(never)]
    pub fn dest_missing_run(&self, dst: u64, dpage: u64, max: u64) -> u64 {
        let mut n = 0;
        while n < max && !self.dest_has_page(dst, dpage.saturating_add(n)) {
            n = n.saturating_add(1);
        }
        n
    }

    /// One page of `supply_in`: frame `pfn` becomes page `page` of the pager VMO `dst` (charged to `djob`): whether it did (`false`: the page was supplied already, or **is not the pager's to
    /// supply**: the source keeps its page and nothing is charged). A frame of its own (KT13).
    ///
    /// STR16, a file VMO a pager made: a page the table calls the kernel's zeros (absent, at or above the watermark) is not taken, as a page past the end is not, so that a cut and a regrowth can
    /// never show the bytes the pager still has there. A page the pager holds is taken, and the kernel zeroes its bytes from `z` (an owed page) and from the watermark's byte (the page that holds
    /// it): the pager's copy may keep what a cut or a growth made zeros. A supply into an owed page makes a frame with the same mark and `z`, so that a second reclaim leaves it owed again.
    #[inline(never)]
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: `from` is below PAGE_SIZE when it is used, so the length and the offset into the frame stay inside the page
    fn supply_page<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        jobs: &mut dyn JobsAt,
        (dst, djob): (u64, JobId),
        page: u64,
        pfn: Pfn,
    ) -> Result<bool, VmoError> {
        if self.dest_has_page(dst, page) {
            return Ok(false);
        }
        let (from, z) = self
            .vmo(dst)
            .filter(|v| v.has_pager())
            .map_or((PAGE_SIZE, None), |v| v.supply_zero_from(page));
        if let Err(e) = jobs.ledger().charge(djob, Resource::Pages, 1) {
            return Err(Self::refusal(e));
        }
        let inserted = match Self::vmo_in(&mut self.slots, dst) {
            Some(mut v) => match z {
                Some(z) => v.put_marked(jobs, page, pfn, z),
                None => v.put(jobs, page, Some(pfn)),
            },
            None => Err(abi::status::Status::NoMemory),
        };
        if let Err(e) = inserted {
            jobs.ledger().credit(djob, Resource::Pages, 1);
            return Err(VmoError::from_status(e));
        }
        if let Some(mut v) = Self::vmo_in(&mut self.slots, dst) {
            v.charge = v.charge.saturating_add(1);
        }
        // (the frame is the VMO's now: the bytes the pager's copy may keep past what the kernel knows to be zeros are zeroed in it, at every supply, until a write-back gives the pager the corrected copy)
        if from < PAGE_SIZE {
            let n = (PAGE_SIZE - from) as usize;
            mm.mem
                .write_bytes((pfn << 12) + from, file::ZEROS.get(..n).unwrap_or(&[]));
        }
        Ok(true)
    }

    /// `pager_supply`'s last phase, under the source's family again: for each frame `dst` took (bit `i` of `taken`) the hole `supply_out` left
    /// goes, and a RESERVE source gives the page's commit back with the frame (an ordinary one keeps its charge: the page reads as zeros there, and
    /// can be touched again); every other frame goes back to its page. A frame whose page is no longer the hole it left (the source went, or
    /// something committed the page meanwhile) is freed: what the source holds now wins. Never allocates (the holes kept their leaves).
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: frames.len() <= 64, so the shifts are in range; spage + i is inside the source (supply_out checked)
    pub fn supply_back<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        jobs: &mut dyn JobsAt,
        (src, sjob): (u64, JobId),
        spage: u64,
        frames: &[Pfn],
        taken: u64,
    ) {
        // (the ledger first, T311: a frame in transit that goes back here was never the family's published frames, so the audit, which takes the
        // ledger, must not run until the section's end stores the totals again)
        let _ = jobs.ledger();
        for (i, &pfn) in frames.iter().enumerate() {
            if pfn == NO_FRAME {
                continue; // (a page out on swap: `supply_out` left its slot as it was)
            }
            let page = spage + i as u64;
            let hole = self
                .vmo(src)
                .is_some_and(|v| matches!(v.committed.entry(page), Entry::Hole));
            if taken & (1 << i) != 0 {
                if let Some(mut v) = Self::vmo_in(&mut self.slots, src) {
                    if hole {
                        let before = v.committed.leaf_count();
                        let keep = v.keep();
                        let _ = v.committed.clear_keeping(page, keep, false);
                        v.credit_leaves(jobs, before);
                    }
                    if v.reserve && v.charge > 0 {
                        v.charge -= 1;
                        jobs.ledger().credit(sjob, Resource::Pages, 1);
                    }
                }
                continue;
            }
            let back = hole
                && Self::vmo_in(&mut self.slots, src)
                    .is_some_and(|mut v| v.committed.insert(page, pfn).is_ok());
            if !back {
                let _ = mm.db.dec(pfn);
            }
        }
    }

    /// `lookup_hit`, for the callers that want a frame (a hole, like nothing, has none).
    fn lookup(&self, id: u64, page: u64) -> Option<(Pfn, bool)> {
        match self.lookup_hit(id, page) {
            Some(Hit::Frame(pfn, own)) => Some((pfn, own)),
            _ => None,
        }
    }

    /// Can the VMO take over the frame it inherits at `page` instead of copying it (KERNEL-V1-SPEC 4.3: "moves it, when no other leaf can see
    /// it")? Only from a hidden node it hangs under directly, charged to the same job, when every other child of that node already holds
    /// its own entry for the page or does not reach it: nothing else can then see the frame, and handing it over changes no one's contents
    /// and no one's charge.
    ///
    /// The node and page that hold the frame a takeover would move, if no other node sees it, **a slice at a time** (VID4, OD418 (3)): the hidden node's children are looked at in the order of their seats, at most `left` (`WALK_BUDGET` a section, shared with the climb before it) of them a
    /// slice, and `Takeover::More` keeps the seat the next slice goes on from in `rs` (with the shape: a family that changed under it starts the whole decision again,
    /// `Vmos::page_found`). A walk that holds (`Resume::one_hold`) looks at them all.
    #[inline(never)]
    fn takeover_scan(&self, id: u64, page: u64, rs: &mut Resume, left: &mut usize) -> Takeover {
        let Some(v) = self.vmo(id) else {
            return Takeover::No;
        };
        let Some(l) = v.parent else {
            return Takeover::No;
        };
        if page >= v.inherit {
            return Takeover::No;
        }
        let Some(op) = page.checked_add(l.offset) else {
            return Takeover::No;
        };
        let Some(o) = self.vmo(l.id.get()) else {
            return Takeover::No;
        };
        if !o.hidden || o.job != v.job || !matches!(o.committed.entry(op), Entry::Frame(_)) {
            return Takeover::No;
        }
        let mut whole = self.slots.len().saturating_add(1);
        let budget: &mut usize = if rs.holds() { &mut whole } else { left };
        let mut at = rs.scan.take().unwrap_or(0);
        while let Some((seat, c)) = o.children.from(at, false) {
            if *budget == 0 {
                rs.scan = Some(seat);
                rs.shape = self.slots.shape;
                return Takeover::More;
            }
            hold_units(1);
            *budget = budget.saturating_sub(1);
            at = seat.saturating_add(1);
            if c == id {
                continue;
            }
            let Some(cv) = self.vmo(c) else {
                return Takeover::No;
            };
            let Some(cl) = cv.parent else {
                return Takeover::No;
            };
            // (a child that reaches the page and does not shadow it sees it: the node exists, so something reads through it)
            if let Some(q) = op.checked_sub(cl.offset) {
                if q < cv.inherit && cv.committed.entry(q) == Entry::None {
                    return Takeover::No;
                }
            }
            if seat == u64::MAX {
                break;
            }
        }
        Takeover::Source(l.id.get(), op)
    }

    /// The parent links above VMO `id`, counted up to `cap` (`None`: the VMO is gone): a reading for a test (`debug_stat` 396, VID5), bounded by `cap` reads of a
    /// record, not a climb that finds anything (a chain is walked by `chain_find`, sliced).
    pub fn links_above(&self, id: u64, cap: u64) -> Option<u64> {
        let mut at = self.vmo(id)?;
        let mut n = 0;
        while n < cap {
            let Some(l) = at.parent else { break };
            at = self.vmo(l.id.get())?;
            n = n.saturating_add(1);
        }
        Some(n)
    }

    /// Is VMO `id` a hidden node (made by a SNAPSHOT to hold its source's pages)?
    pub fn is_hidden(&self, id: u64) -> bool {
        self.vmo(id).is_some_and(|v| v.hidden)
    }

    /// The node VMO `id` inherits from (after a SNAPSHOT of it, the hidden node that holds its pages), if any.
    pub fn parent_of(&self, id: u64) -> Option<u64> {
        self.vmo(id).and_then(|v| v.parent).map(|l| l.id.get())
    }

    /// Does the VMO inherit pages from another (it is a child or the source of a SNAPSHOT)?
    pub fn has_parent(&self, id: u64) -> bool {
        self.vmo(id).is_some_and(|v| v.parent.is_some())
    }

    /// Is every page of the VMO always held in a frame **of its own**, whatever happens in its family (OF4)? A VMO that inherits pages, that has had a
    /// parent, that has children or is a hidden node can have a write replace a page's frame (a copy-on-write), and a frame under a word can be the
    /// shared zero frame: a shared futex does not name a word on such a page, because the word a sleeper compared and the word a waker stores to
    /// could be two frames.
    pub fn futex_stable(&self, id: u64) -> bool {
        self.vmo(id).is_some_and(|v| {
            v.parent.is_none() && v.children.is_empty() && !v.had_parent.any() && !v.hidden
        })
    }

    /// Does the VMO have children (PRIVATE children under it, or the children of a SNAPSHOT are under its hidden node, not it)?
    pub fn has_children(&self, id: u64) -> bool {
        self.vmo(id).is_some_and(|v| !v.children.is_empty())
    }

    /// Does the VMO belong to a family: a parent or children?
    pub fn in_family(&self, id: u64) -> bool {
        self.vmo(id)
            .is_some_and(|v| v.parent.is_some() || !v.children.is_empty())
    }

    /// How many pages at the start of `from .. from + pages` of VMO `id` have nothing behind them: no entry (frame, hole or swap slot) in the VMO or in
    /// any ancestor it inherits from (KLIM4: the part of a grow-down stack a `fork` need not copy, since the child's own stack grows down by the fault).
    /// The cost is the leaves of the chain the walk passes, never the pages. **In one hold** (the host tests'; `fork` slices: `uncommitted_prefix_step`).
    pub fn uncommitted_prefix(&self, id: u64, from: u64, pages: u64) -> u64 {
        let mut rs = Resume::one_hold();
        self.uncommitted_prefix_step(id, from, pages, &mut rs)
            .unwrap_or(0)
    }

    /// One slice of `uncommitted_prefix` (`climb`: `None` says the budget ended, `rs` holds the cursor: end the section, open it again, call again with the same `rs`).
    pub fn uncommitted_prefix_step(
        &self,
        id: u64,
        from: u64,
        pages: u64,
        rs: &mut Resume,
    ) -> Option<u64> {
        let end = from.saturating_add(pages);
        let Some(mut at) = self.chain_start(id, from, None) else {
            return Some(0);
        };
        at.limit = end;
        at.first = end;
        match self.climb(&at, ChainGoal::Prefix { from, end }, rs)? {
            ChainStep::Found { page, .. } => Some(page),
            _ => Some(0),
        }
    }

    /// The hidden node a SNAPSHOT of `offset .. offset + pages` of `source` can hang its child under without making a new one: the source's
    /// parent, when the source holds no page of its own (nothing was written through it since that node was made) and the window is
    /// inside what it inherits. Returns the link the child gets. This is what keeps a `fork` that clones every region of one VMO from
    /// making one layer per region.
    fn snapshot_reuse(&self, source: u64, offset: u64, pages: u64) -> Option<Link> {
        let v = self.vmo(source)?;
        let l = v.parent?;
        let end = offset.checked_add(pages)?;
        // (no entry of its own, holes included: a hole shadows what the node it hangs under shows)
        if v.committed.next_entry_at_or_after(0).is_some()
            || end > v.inherit
            || !self.vmo(l.id.get())?.hidden
        {
            return None;
        }
        Some(Link {
            id: l.id,
            offset: l.offset.checked_add(offset)?,
        })
    }

    /// The shallow SNAPSHOT's plan (VID5, OD418 (4)): when a SNAPSHOT of `offset .. offset + pages` of `source` can give the child copies of the source's own pages in
    /// the window and hang it under the source's hidden parent, with no new hidden node, the window's own entries and the link the child gets. It applies when the
    /// source's parent is a hidden node, the window is inside what the source inherits, the source is not a pager's (a copy with a pager above it is not refused: STR23, so that
    /// a second `fork` of a private file mapping adds no layer), and the source's own entries in the window (**counted by the index's ordered iteration over the window, stopping at 17**: no scan of
    /// the index) number at most `SHALLOW_COPY_PAGES`, none of them out on swap or in transit to it (a copy of such a page would need a read, or the frame
    /// may leave). A hole is an own entry too (it shadows the page the node shows): the child gets one. A frame of its own (KT13).
    #[inline(never)]
    fn copy_window(&self, source: u64, offset: u64, pages: u64, w: &mut CopyWindow) -> Option<()> {
        let v = self.vmo(source)?;
        let l = v.parent?;
        let end = offset.checked_add(pages)?;
        if v.kind != VmoKind::Plain
            || v.large
            || v.pager.is_some()
            || v.holder.range
            || end > v.inherit
            || !self.vmo(l.id.get())?.hidden
        {
            return None;
        }
        w.link = Link {
            id: l.id,
            offset: l.offset.checked_add(offset)?,
        };
        let mut at = offset;
        while let Some((page, entry)) = v.committed.next_entry_at_or_after(at) {
            if page >= end {
                break;
            }
            let frame = match entry {
                Entry::Frame(_) if v.committed.state(page) != Some(PageState::Transit) => true,
                Entry::Hole => false,
                _ => return None,
            };
            let slot = w.page.get_mut(w.n)?;
            *slot = page;
            w.frame |= u16::from(frame) << w.n;
            w.n = w.n.saturating_add(1);
            at = page.checked_add(1)?;
        }
        Some(())
    }

    /// Stage the frames of a shallow SNAPSHOT's copies (VID5, step 2 of OD418 (4)), after `child_prepare` and in the same hold: a frame for each page of its own that
    /// `source` has in the window (`copy_window`), put in the **child's index** at the page it will have there, with nothing in it yet (it is filled by
    /// `snapshot_unfence`, once the protect walk has made every mapping of the source read-only). The frames are the child's own pages, which its charge (its whole size,
    /// OD192) has paid for already, so nothing more is charged. Takes what it can have or nothing: if a frame or a leaf is not to be had the frames taken go back and the
    /// plan is the hidden node's, which needs none. `child_attach` then decides again (`shallow_plan`). A frame of its own (KT13).
    #[inline(never)]
    pub fn child_stage<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        jobs: &mut dyn JobsAt,
        (child, source): (u64, u64),
        (offset, pages): (u64, u64),
    ) {
        let mut w = CopyWindow::EMPTY;
        if self.copy_window(source, offset, pages, &mut w).is_none() {
            return;
        }
        let fresh = self.vmo(child).is_some_and(|c| {
            !c.read_only && c.parent.is_none() && c.committed.next_entry_at_or_after(0).is_none()
        });
        if w.n == 0 || !fresh {
            return;
        }
        for i in 0..w.n {
            let at = w.page.get(i).copied().unwrap_or(0).saturating_sub(offset);
            if !self.stage_entry(mm, jobs, child, at, w.frame >> i & 1 != 0) {
                self.unstage(mm, jobs, child);
                return;
            }
        }
        if w.frame != 0 {
            if let Some(mut c) = Self::vmo_in(&mut self.slots, child) {
                c.pend = Pend::Child;
            }
        }
    }

    /// One entry of `child_stage`: a frame (or a hole) for page `at` of the child. `false`: it could not be had. A frame of its own (KT13).
    #[inline(never)]
    fn stage_entry<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        jobs: &mut dyn JobsAt,
        child: u64,
        at: u64,
        frame: bool,
    ) -> bool {
        let Some(mut c) = Self::vmo_in(&mut self.slots, child) else {
            return false;
        };
        if !frame {
            return c.put(jobs, at, None).is_ok();
        }
        // (a staged frame is zeroed: nothing reaches it before the fill, and nothing of another's stays in it if it is never filled)
        let Some(pfn) = mm.db.alloc() else {
            return false;
        };
        mm.mem.zero_frame(pfn);
        if c.put(jobs, at, Some(pfn)).is_err() {
            let _ = mm.db.dec(pfn);
            return false;
        }
        true
    }

    /// Take back everything `child_stage` staged in an unattached `child`: its frames go back, its leaves are credited as an empty index's, and it holds nothing.
    /// A frame of its own (KT13).
    #[inline(never)]
    fn unstage<M: PhysMem>(&mut self, mm: &mut Mm<M>, jobs: &mut dyn JobsAt, child: u64) {
        while let Some((page, _)) = self
            .vmo(child)
            .and_then(|c| c.committed.next_entry_at_or_after(0))
        {
            let Some(mut c) = Self::vmo_in(&mut self.slots, child) else {
                return;
            };
            if let Entry::Frame(pfn) = c.clear_page(jobs, page) {
                let _ = mm.db.dec(pfn);
            }
        }
        // (no re-arm of the sweeps: every entry of the child went above, so it holds no frame for them to take)
        if let Some(mut c) = Self::vmo_in(&mut self.slots, child) {
            c.pend = Pend::None;
        }
    }

    /// The last look before `child_attach`, in the hold that attaches (VID5): what `child_stage` staged is kept only if the shallow plan still holds (`shallow_plan`: the
    /// source may have changed between the prepare and now, the object being made with the family's section ended), else it goes back, and the attach takes the
    /// hidden node. Nothing is staged, nothing happens.
    pub fn child_settle<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        jobs: &mut dyn JobsAt,
        (child, source): (u64, u64),
        (offset, pages): (u64, u64),
    ) {
        // (any entry: a hole staged alone is one too, `PageMap::is_empty` counts frames only)
        let staged = self
            .vmo(child)
            .is_some_and(|c| c.committed.next_entry_at_or_after(0).is_some());
        if staged && self.shallow_plan(child, source, offset, pages).is_none() {
            self.unstage(mm, jobs, child);
        }
    }

    /// Whether `child_attach` of `child` (prepared, and staged if the plan wanted frames) takes the shallow path: the plan applies to the source now (`copy_window`), the
    /// child is writable, and the entries `child_stage` put in its index are exactly the source's own entries in the window, page for page (what the source gained or
    /// lost since is the hidden node's business). The room in the hidden parent's set of children for the child is made here, which can fail (then the hidden node it is):
    /// the same hold then attaches. The link the child gets. A frame of its own (KT13).
    #[inline(never)]
    fn shallow_plan(&mut self, child: u64, source: u64, offset: u64, pages: u64) -> Option<Link> {
        let mut w = CopyWindow::EMPTY;
        self.copy_window(source, offset, pages, &mut w)?;
        let c = self.vmo(child)?;
        if c.read_only || c.parent.is_some() {
            return None;
        }
        let mut at = 0;
        let mut i = 0usize;
        while let Some((q, entry)) = c.committed.next_entry_at_or_after(at) {
            // (the staged entries must be the source's own entries now, page for page: a SNAPSHOT that took the source's pages over into a new hidden node between the prepare
            // and now, and a later write to another page, leave the same count and kinds at other pages)
            let want = *w.page.get(i)?;
            if i >= w.n || q.checked_add(offset)? != want {
                return None;
            }
            match entry {
                Entry::Frame(_) if w.frame >> i & 1 != 0 => {}
                Entry::Hole if w.frame >> i & 1 == 0 => {}
                _ => return None,
            }
            i = i.saturating_add(1);
            at = q.checked_add(1)?;
        }
        if i != w.n {
            return None;
        }
        let mut h = Self::vmo_in(&mut self.slots, w.link.id.get())?;
        h.children.reserve(1).ok()?;
        Some(w.link)
    }

    /// The attach of a shallow SNAPSHOT (VID5): the child hangs under the source's hidden parent, which gets one more child. No hidden node is made: what the child paid
    /// ahead for one is credited back, and if frames are staged the source is marked (`Pend::Source`: a write to it is held off until the copy, and the walk holds a
    /// reference on it so that the frames it copies from outlive a close of its last handle) and so is the child (`Pend::Child`, set by `child_stage`). The fence is put
    /// up by `snapshot_fence` in this same hold; the copy is `snapshot_unfence`'s. A frame of its own (KT13).
    #[inline(never)]
    fn snapshot_shallow(&mut self, jobs: &mut dyn JobsAt, (child, source): (u64, u64), l: Link) {
        let Some((place, job, pend)) = self.vmo(child).map(|c| (c.uid, c.job, c.pend)) else {
            return;
        };
        if let Some(mut h) = Self::vmo_in(&mut self.slots, l.id.get()) {
            // (room was made by `shallow_plan`: the insert does not allocate)
            h.children.insert(place, child).reserved();
            h.refs = h.refs.saturating_add(1);
        }
        let (floor, frames) = self.take_paid(child);
        Self::credit_unattached(jobs, job, (floor, frames));
        if pend == Pend::Child {
            if let Some(mut v) = Self::vmo_in(&mut self.slots, source) {
                v.pend = Pend::Source;
                v.refs = v.refs.saturating_add(1);
            }
        }
    }

    /// Step one of making a child of `source`'s pages `offset .. offset + pages` charged to `job` (MM8): check everything, reserve every
    /// byte of bookkeeping `child_attach` needs, and make the child, **not yet part of the family**. Nothing about the source changes, so a
    /// caller whose next step fails (no room for a handle) just releases the child. SNAPSHOT: `job` must be the source's job. Room for two
    /// VMOs must have been made (`reserve_n`). `Gone`, `OutOfRange`, `NotCopyable`, `JobMismatch` and `NoMemory` change nothing.
    #[allow(clippy::too_many_arguments)]
    pub fn child_prepare(
        &mut self,
        jobs: &mut dyn JobsAt,
        source: u64,
        offset: u64,
        pages: u64,
        job: JobId,
        mode: ChildMode,
        uid: u64,
    ) -> Result<VmoRef, VmoError> {
        self.child_prepare_as(jobs, source, offset, pages, job, mode, true, uid)
    }

    /// A child `child_prepare_as` made, not yet part of the family, is given its content size `bytes` (STR18, U2: the exact length asked for, at most its pages' worth, not rounded) and its time of
    /// change `now`. One store, in the prepare's own section.
    pub fn child_born(&mut self, child: u64, bytes: u64, now: u64) {
        if let Some(mut c) = Self::vmo_in(&mut self.slots, child) {
            c.content = bytes.min(c.pages.saturating_mul(PAGE_SIZE));
            c.modified_ns = now;
        }
    }

    /// What the hidden node of a SNAPSHOT of `source` is charged: the leaves of its index and a page for each frame it takes over (`(0, 0)` for another
    /// mode, or when the source's node is reused). A frame of its own (KT13).
    #[inline(never)]
    fn hidden_cost(&self, source: u64, mode: ChildMode, reuse: bool) -> (u64, u64) {
        let floor = match mode {
            ChildMode::Snapshot if !reuse => self
                .vmo(source)
                .map_or(0, |v| v.pages.div_ceil(crate::pagemap::CHUNK)),
            _ => 0,
        };
        // (and one page for each frame it takes over from the source)
        let frames = match mode {
            ChildMode::Snapshot if !reuse => {
                // (a page out on swap is still committed: the node is charged for it as for a frame)
                self.vmo(source).map_or(0, |v| {
                    (v.committed.len() as u64).saturating_add(v.committed.swapped() as u64)
                })
            }
            _ => 0,
        };
        (floor, frames)
    }

    /// `child_prepare`, for a child that is `writable` or not (OD213 (9), T307): a child made from a handle without WRITE can never be written,
    /// so it is charged nothing for its size and no index leaves (it holds no page of its own); a SNAPSHOT still charges the hidden node it makes
    /// for the frames that node takes over (COW2: no VMO holds more frames than it is charged for).
    #[allow(clippy::too_many_arguments)]
    pub fn child_prepare_as(
        &mut self,
        jobs: &mut dyn JobsAt,
        source: u64,
        offset: u64,
        pages: u64,
        job: JobId,
        mode: ChildMode,
        writable: bool,
        uid: u64,
    ) -> Result<VmoRef, VmoError> {
        self.child_prepare_gap(
            jobs,
            (source, offset, pages),
            (job, mode, writable),
            (true, uid),
        )
    }

    /// `child_prepare` for a caller whose prepare and attach are **one hold of the family's lock** (a clone's: nothing can change the source between them), so the
    /// attach has one shape and the prepare pays and reserves for that one alone (NR4: no payment for a shape that cannot be needed).
    pub fn child_prepare_held(
        &mut self,
        jobs: &mut dyn JobsAt,
        (source, offset, pages): (u64, u64, u64),
        (job, mode): (JobId, ChildMode),
        uid: u64,
    ) -> Result<VmoRef, VmoError> {
        self.child_prepare_gap(
            jobs,
            (source, offset, pages),
            (job, mode, true),
            (false, uid),
        )
    }

    /// `child_prepare_as`'s body: `gap` says the family's section is let go between the prepare and the attach (the kernel makes the child's object there), so the
    /// source may change in it and the prepare pays for both shapes of a SNAPSHOT (NR4). A frame of its own (KT13).
    #[inline(never)]
    fn child_prepare_gap(
        &mut self,
        jobs: &mut dyn JobsAt,
        (source, offset, pages): (u64, u64, u64),
        (job, mode, writable): (JobId, ChildMode, bool),
        (gap, uid): (bool, u64),
    ) -> Result<VmoRef, VmoError> {
        let reuse = match self.child_check(source, offset, pages, job, mode) {
            Err(VmoError::Busy) => return Err(self.held_refused(source)),
            r => r?,
        };
        // (NR4: a SNAPSHOT changes the family of the node the source hangs under, which a range call or a walk of that node (the memory-pressure drop's) may hold: it waits)
        if mode == ChildMode::Snapshot {
            if let Some(h) = self.held_parent(source) {
                return Err(self.held_refused(h));
            }
        }
        self.child_reserve(source, mode, reuse)?;
        // The child is charged its whole size now, whatever it will write: each of its pages may need a private copy (OD192 point 4), with the index
        // leaves it can need. A SNAPSHOT that makes a hidden node pays that node's leaves too (the attach cannot fail), and a RESERVE source's index is
        // paid up to its whole size, since its pages move to the node and are copied back as the source writes.
        let hidden_paid =
            self.charge_prepared(jobs, (source, job), (mode, reuse, writable), (pages, gap))?;
        // (the source's floor becomes what it is now charged for, even when nothing was raised: the leaves its commits charged one by one move to the
        // hidden node with its pages, and the floor keeps them charged to the source, which may copy every page back; T307 B review)
        if mode == ChildMode::Snapshot {
            if let Some(mut v) = Self::vmo_in(&mut self.slots, source).filter(|v| v.reserve) {
                v.leaf_floor = Cnt::new(
                    v.pages
                        .div_ceil(crate::pagemap::CHUNK)
                        .max(v.committed.leaf_count() as u64),
                );
            }
        }
        jobs.ledger().retain(job);
        let child = self.place_child(job, pages, hidden_paid, uid);
        // (T384: a child shows the bytes its source was written with, so it is written as the source is: a job under the code-creation policy does not run them
        // through the child either)
        self.inherit_code_mark(source, child.id);
        if !writable {
            if let Some(mut c) = Self::vmo_in(&mut self.slots, child.id) {
                c.charge = 0;
                c.leaf_floor = Cnt::new(0);
                c.read_only = true;
            }
        }
        Ok(child)
    }

    /// The charge of `child_prepare_as`: the child's pages and leaves, the hidden node's (its leaves and the frames it takes over) and a raised RESERVE source's, all or
    /// nothing. NR4: a reuse is chosen now, and the attach may find the source with an entry of its own and need the new node: its floor is paid too, and given back at the
    /// attach if the reuse stands; when the job cannot pay both, the choice made now is paid alone and the attach pays the rest in its hold. Returns the hidden node's floor and frames paid.
    /// A frame of its own (KT13).
    #[inline(never)]
    fn charge_prepared(
        &mut self,
        jobs: &mut dyn JobsAt,
        (source, job): (u64, JobId),
        (mode, reuse, writable): (ChildMode, bool, bool),
        (pages, gap): (u64, bool),
    ) -> Result<(u64, u64), VmoError> {
        let (hidden_floor, hidden_frames) = self.hidden_cost(source, mode, reuse);
        let raise = self.raise_source_floor(source, mode);
        // (a read-only child: no page of its own, ever; nothing for its size)
        let (own_pages, child_floor) = if writable {
            (pages, pages.div_ceil(crate::pagemap::CHUNK))
        } else {
            (0, 0)
        };
        let both = match (mode, reuse && gap) {
            (ChildMode::Snapshot, true) => self
                .vmo(source)
                .map_or(0, |v| v.pages.div_ceil(crate::pagemap::CHUNK)),
            _ => 0,
        };
        if both > 0
            && Self::charge_snapshot(
                jobs,
                job,
                (own_pages, hidden_frames),
                (child_floor, both, raise),
            )
            .is_ok()
        {
            return Ok((both, hidden_frames));
        }
        Self::charge_snapshot(
            jobs,
            job,
            (own_pages, hidden_frames),
            (child_floor, hidden_floor, raise),
        )?;
        Ok((hidden_floor, hidden_frames))
    }

    /// The charge of a prepared SNAPSHOT child, all or nothing: its pages (own and the frames its hidden node takes over) and the leaves of its index, of the hidden node's
    /// and of a raised RESERVE source's. A frame of its own (KT13).
    #[inline(never)]
    fn charge_snapshot(
        jobs: &mut dyn JobsAt,
        job: JobId,
        (pages, frames): (u64, u64),
        (child_floor, hidden_floor, raise): (u64, u64, u64),
    ) -> Result<(), VmoError> {
        Self::charge_whole(
            jobs,
            job,
            pages.saturating_add(frames),
            child_floor
                .saturating_add(hidden_floor)
                .saturating_add(raise),
            u64::from(child_floor > 0)
                .saturating_add(u64::from(hidden_floor > 0))
                .saturating_add(u64::from(raise > 0)),
        )
    }

    /// Is the shape a SNAPSHOT of `offset .. offset + pages` of `source` takes now the one `child_prepare_held` paid for `child` (a reuse pays no node, anything else pays
    /// its floor)? For a caller whose prepare and attach are one hold of the family (a clone's), where a change in between is a bug: `debug_assert!`. A frame of its own (KT13).
    #[inline(never)]
    pub fn snapshot_shape_kept(&self, child: u64, source: u64, offset: u64, pages: u64) -> bool {
        let reuse = self.snapshot_reuse(source, offset, pages).is_some();
        self.vmo(child)
            .is_some_and(|c| reuse == (c.hidden_floor_paid.get() == 0))
    }

    /// What an unattached SNAPSHOT child paid ahead for a hidden node it does not make goes back to its job (NR4: the reuse, as the shallow plan's `snapshot_shallow`).
    /// A frame of its own (KT13).
    #[inline(never)]
    fn refund_node(&mut self, jobs: &mut dyn JobsAt, child: u64) {
        let Some(job) = self.vmo(child).map(|c| c.job) else {
            return;
        };
        let (floor, frames) = self.take_paid(child);
        Self::credit_unattached(jobs, job, (floor, frames));
    }

    /// A new child of `source` is marked written (`Vmo::code_written`) if its source is (T384). A frame of its own (KT13).
    #[inline(never)]
    fn inherit_code_mark(&mut self, source: u64, child: u64) {
        // (a source a mapping writes now has bytes the child, a SNAPSHOT's or a PRIVATE one, shows or keeps: the child is as written as the source may become)
        if self.code_written(source) || self.is_write_mapped(source) {
            if let Some(mut c) = Self::vmo_in(&mut self.slots, child) {
                c.code_written = true;
            }
        }
    }

    /// The leaves a SNAPSHOT of RESERVE VMO `source` must pay for to bring its index floor up to its size (0 for any other).
    fn raise_source_floor(&self, source: u64, mode: ChildMode) -> u64 {
        match self.vmo(source) {
            Some(v) if mode == ChildMode::Snapshot && v.reserve => v
                .pages
                .div_ceil(crate::pagemap::CHUNK)
                .max(v.committed.leaf_count() as u64)
                .saturating_sub(v.leaves_charged()),
            _ => 0,
        }
    }

    /// `child_prepare`'s checks (each step of it a frame of its own: KT13): whether a SNAPSHOT reuses the source's hidden parent.
    fn child_check(
        &self,
        source: u64,
        offset: u64,
        pages: u64,
        job: JobId,
        mode: ChildMode,
    ) -> Result<bool, VmoError> {
        let src = self.vmo(source).ok_or(VmoError::Gone)?;
        // (a LARGE VMO has no children: its blocks are one allocation each, and a copy-on-write page of one would break them, T318)
        if src.kind != VmoKind::Plain || src.hidden || src.large {
            return Err(VmoError::NotCopyable);
        }
        if Self::held_off(src) {
            return Err(VmoError::Busy);
        }
        let end = offset.checked_add(pages).ok_or(VmoError::OutOfRange)?;
        if pages == 0 || end > src.pages {
            return Err(VmoError::OutOfRange);
        }
        if mode == ChildMode::Snapshot && src.job != job {
            return Err(VmoError::JobMismatch);
        }
        // (a SNAPSHOT of a pager's own VMO would move the pager's pages into a hidden node the pager cannot reach: only a PRIVATE child, which asks the parent's
        // pager for what it inherits. A SNAPSHOT of a private copy of a file moves the copy's own pages and nothing the pager holds: STR23, OD446. The pages the copy has not
        // written stay in the pager's VMO, and follow it for both, as a copy of a /tmp file's do)
        if mode == ChildMode::Snapshot && src.pager.is_some() {
            return Err(VmoError::NotCopyable);
        }
        // (no limit on the depth of the chain: every walk up it is sliced or bounded by the family's nodes, VID4, OD418)
        let reuse =
            mode == ChildMode::Snapshot && self.snapshot_reuse(source, offset, pages).is_some();
        Ok(reuse)
    }

    /// `child_prepare`'s reservations: room in the set of children the attach will insert into (a new hidden node's own two children are held inline, and the
    /// old parent's set has the source in it, which the hidden node replaces: no growth).
    fn child_reserve(&mut self, source: u64, mode: ChildMode, reuse: bool) -> Result<(), VmoError> {
        let no_memory = |_| VmoError::NoMemory;
        match mode {
            ChildMode::Private => {
                let mut v = Self::vmo_in(&mut self.slots, source).ok_or(VmoError::Gone)?;
                v.children.reserve(1).map_err(no_memory)?;
            }
            ChildMode::Snapshot if reuse => {
                let h = self
                    .vmo(source)
                    .and_then(|v| v.parent)
                    .ok_or(VmoError::Gone)?;
                let mut hv = Self::vmo_in(&mut self.slots, h.id.get()).ok_or(VmoError::Gone)?;
                hv.children.reserve(1).map_err(no_memory)?;
            }
            // (a new node's own two children are held inline; a reuse the attach may find needed instead takes its slot in the attach's own hold, `settle_shape`)
            ChildMode::Snapshot => {}
        }
        Ok(())
    }

    /// The hidden node `source` hangs under if a range call or a walk holds it (NR4: the memory-pressure drop holds hidden nodes), else `None`.
    #[inline(never)]
    fn held_parent(&self, source: u64) -> Option<u64> {
        let l = self.vmo(source)?.parent?;
        self.vmo(l.id.get())
            .filter(|p| Self::held_off(p))
            .map(|_| l.id.get())
    }

    /// The child `child_prepare` makes, placed: not yet part of the family.
    #[inline(never)]
    fn place_child(
        &mut self,
        job: JobId,
        pages: u64,
        (hidden_floor_paid, hidden_frames_paid): (u64, u64),
        uid: u64,
    ) -> VmoRef {
        self.place(Vmo {
            uid,
            kind: VmoKind::Plain,
            job,
            pages,
            reserve: false,
            charge: pages,
            leaf_floor: Cnt::new(pages.div_ceil(crate::pagemap::CHUNK)),
            hidden_floor_paid: Cnt::new(hidden_floor_paid),
            hidden_frames_paid: Cnt::new(hidden_frames_paid),
            refs: 1,
            committed: PageMap::new(),
            resizable: false,
            parent: None,
            children: crate::kids::Kids::new(),
            place: uid,
            hidden: false,
            had_parent: Lineage::Root,
            pager_above: false,
            maps: crate::fmap::FMap::new(),
            holder: Holder::NONE,
            ended: 0,
            restore: Restore::NONE,
            pager: None,
            inherit: 0,
            read_only: false,
            told: false,
            kept: false,
            notice_due: false,
            large: false,
            swap_windows: 0,
            exec_maps: 0,
            write_maps: 0,
            code_written: false,
            exec_view: false,
            pend: Pend::None,
            name: None,
            file: None,
            content: pages.saturating_mul(PAGE_SIZE),
            modified_ns: 0,
            content_gen: 0,
            fbits: 0,
            out_file: None,
            out_exec: false,
        })
    }

    /// [`Vmos::child_attach`] after the hidden node's frames are paid up (OSP4 part 2): the kernel makes the child's object between the prepare and
    /// the attach with the family's section ended (an object lock comes before `VMO` and the ledger's gate), and the source may gain frames meanwhile (a fault,
    /// `vmo_write`, `vmo_commit` on another hart, which take no object lock). The frames a SNAPSHOT's hidden node will take over beyond what the prepare
    /// paid are charged here, in the same hold of the family as the attach, before anything changes: QUOTA when the job's limit refuses them (nothing
    /// changed; the caller lets the prepared child go), BUSY when a range call or a walk over the source's mappings (or over the hidden parent a reuse hangs under) began in it (the
    /// holder's need is posted: the call is made again after its end; the child may hold staged frames, which its release gives back). A window that changed the prepare's
    /// choice of node is met here: the prepare paid and reserved for both shapes (NR4), so the attach takes the one that applies and gives the other's payment back, GONE for a source that
    /// went. Then the attach cannot fail.
    #[allow(clippy::too_many_arguments)]
    pub fn child_attach_paid(
        &mut self,
        jobs: &mut dyn JobsAt,
        child: u64,
        source: u64,
        offset: u64,
        pages: u64,
        mode: ChildMode,
    ) -> Result<(), VmoError> {
        // (NR4: the prepare chose between reusing the source's hidden parent and making a new node, and paid and reserved for both when the job and the heap
        // allowed it: a change of the source in the window (a first entry of its own, or its last gone) is met here, in the hold that attaches, by taking the
        // shape that applies and giving back the other's payment (`snapshot_link`), or by paying the shape that was left out (`settle_shape`). Nothing is
        // refused for the change itself, and nothing is made again by the caller)
        // (a source that went in the window is GONE in either mode, before any choice is compared: the attach would link the child to an id no VMO has, and
        // a SNAPSHOT that would reuse the source's node would answer BUSY for a source no retry can find)
        if self.vmo(source).is_none() {
            return Err(VmoError::Gone);
        }
        // (a walk over the source's mappings began in the window, another SNAPSHOT's fence, a supply's or a writeback's: `child_check` refused one at the prepare. The shallow plan relies on
        // there being one SNAPSHOT's fence on a source and on the source's pages staying where the prepare saw them, and a hidden node made now would take them away from
        // the copy the walk owes: nothing is attached, the need is posted and the call is made again once the walk has ended, VID5 review)
        if self.vmo(source).is_some_and(Self::held_off) {
            return Err(self.held_refused(source));
        }
        if mode == ChildMode::Snapshot {
            self.settle_shape(jobs, child, source, (offset, pages))?;
        }
        // (a shallow SNAPSHOT makes no hidden node: it is charged nothing for one, and what the prepare paid for one is credited back at the attach, VID5)
        if mode == ChildMode::Snapshot
            && self.snapshot_reuse(source, offset, pages).is_none()
            && self.shallow_plan(child, source, offset, pages).is_none()
        {
            let Some((job, held)) = self.vmo(source).map(|v| {
                (
                    v.job,
                    (v.committed.len() as u64).saturating_add(v.committed.swapped() as u64),
                )
            }) else {
                return Err(VmoError::Gone);
            };
            let paid = self.vmo(child).map_or(0, |c| c.hidden_frames_paid.get());
            if held > paid {
                jobs.at(|j| j.charge(job, Resource::Pages, held.saturating_sub(paid)))
                    .map_err(Self::refusal)?;
                if let Some(mut c) = Self::vmo_in(&mut self.slots, child) {
                    c.hidden_frames_paid = Cnt::new(held);
                }
            }
        }
        self.child_attach(jobs, child, source, offset, pages, mode);
        Ok(())
    }

    /// The shape the attach takes was not paid or reserved for by the prepare (NR4: it paid and reserved both, unless the job or the heap could not): the missing part
    /// is paid or reserved now, in the attach's hold, before anything changes. A reuse needs a slot in the hidden parent's set of children (`NO_MEMORY` if it cannot be
    /// had, which a call that chose the reuse from the start would have met in its own prepare); a new node needs its index floor (`QUOTA` or `NO_MEMORY` as the
    /// ledger says, which the prepare of a call that chose it from the start would have answered). Nothing is changed on a refusal. A frame of its own (KT13).
    #[inline(never)]
    fn settle_shape(
        &mut self,
        jobs: &mut dyn JobsAt,
        child: u64,
        source: u64,
        (offset, pages): (u64, u64),
    ) -> Result<(), VmoError> {
        // (the hidden parent the child would hang under, or the new node would take the source's place under, may be held by a range call or a walk that began in
        // the window, the memory-pressure drop's: the call waits for its end like any other, the need posted, and nothing has changed, so the call made again is right)
        if let Some(h) = self.held_parent(source) {
            return Err(self.held_refused(h));
        }
        if let Some(l) = self.snapshot_reuse(source, offset, pages) {
            let mut h = Self::vmo_in(&mut self.slots, l.id.get()).ok_or(VmoError::Gone)?;
            return h.children.reserve(1).map_err(|_| VmoError::NoMemory);
        }
        // (a shallow plan pays nothing for a node: `snapshot_shallow` gives back what was paid)
        let unpaid = self
            .vmo(child)
            .is_some_and(|c| c.hidden_floor_paid.get() == 0);
        if !unpaid || self.shallow_plan(child, source, offset, pages).is_some() {
            return Ok(());
        }
        let (job, floor) = self
            .vmo(source)
            .map(|v| (v.job, v.pages.div_ceil(crate::pagemap::CHUNK)))
            .ok_or(VmoError::Gone)?;
        Self::charge_whole(jobs, job, 0, floor, 1)?;
        if let Some(mut c) = Self::vmo_in(&mut self.slots, child) {
            c.hidden_floor_paid = Cnt::new(floor);
        }
        Ok(())
    }

    /// Step two: make `child` (from `child_prepare` with the same arguments) part of the family. Cannot fail. SNAPSHOT: the source's
    /// committed pages move to a hidden node that the source and the child hang under (or the source's parent is used, see
    /// `snapshot_reuse`), so each sees the contents as they were and writes after that are private to the writer; the caller write-protects
    /// the source's mappings and shoots the translations down before anything runs. PRIVATE: the child hangs under the source, which
    /// stays as it is.
    pub fn child_attach(
        &mut self,
        jobs: &mut dyn JobsAt,
        child: u64,
        source: u64,
        offset: u64,
        pages: u64,
        mode: ChildMode,
    ) {
        // (T384: the source's family was let go between the prepare and here: a write under the policy in that window marked the source, and the child shows its bytes)
        self.inherit_code_mark(source, child);
        let link = match mode {
            ChildMode::Private => {
                let place = self.vmo(child).map_or(0, |c| c.uid);
                if let Some(mut v) = Self::vmo_in(&mut self.slots, source) {
                    // (room was reserved by `child_prepare`: the insert does not allocate)
                    v.children.insert(place, child).reserved();
                    v.refs = v.refs.saturating_add(1);
                }
                // (a source that is no node: the caller found it)
                let Some(l) = Link::new(source, offset) else {
                    return;
                };
                l
            }
            ChildMode::Snapshot => {
                let Some(l) = self.snapshot_link(jobs, (child, source), (offset, pages)) else {
                    return;
                };
                l
            }
        };
        // (a child of a node with a pager, or below one, has a pager above it: a PRIVATE child of the pager's VMO or of a copy, and a SNAPSHOT of a copy, which `child_check` allows
        // below a pager but never of the pager's own VMO. The hidden node it hangs under took the same bit in `place_hidden`)
        let pager_above = self
            .vmo(source)
            .is_some_and(|v| v.pager.is_some() || v.pager_above);
        if let Some(mut c) = Self::vmo_in(&mut self.slots, child) {
            c.set_parent(Some(link));
            c.had_parent = Lineage::Child;
            c.set_inherit(pages);
            c.pager_above = pager_above;
        }
        if mode == ChildMode::Snapshot {
            // (T390: a SNAPSHOT of a copy counted in a file shows the file's pages, so it is counted in the same file)
            self.snapshot_outside(child, source);
        }
    }

    /// The link a SNAPSHOT child gets: under the source's own hidden parent when it can be reused (`snapshot_reuse`), under it with copies of the source's few own pages
    /// (the shallow plan, VID5), else under a new hidden node. `None`: the source is gone. A frame of its own (KT13).
    #[inline(never)]
    fn snapshot_link(
        &mut self,
        jobs: &mut dyn JobsAt,
        (child, source): (u64, u64),
        (offset, pages): (u64, u64),
    ) -> Option<Link> {
        if let Some(l) = self.snapshot_reuse(source, offset, pages) {
            let place = self.vmo(child).map_or(0, |c| c.uid);
            if let Some(mut h) = Self::vmo_in(&mut self.slots, l.id.get()) {
                h.children.insert(place, child).reserved();
                h.refs = h.refs.saturating_add(1);
            }
            // (NR4: what the prepare paid ahead for the new node it might have needed goes back: the floor, and the frames if it had chosen the node)
            self.refund_node(jobs, child);
            Some(l)
        } else if let Some(l) = self.shallow_plan(child, source, offset, pages) {
            // (VID5: copies of the few pages the source holds of its own, and no hidden node)
            self.snapshot_shallow(jobs, (child, source), l);
            Some(l)
        } else {
            debug_assert!(
                self.vmo(child)
                    .is_none_or(|c| c.committed.next_entry_at_or_after(0).is_none()),
                "a staged child reached the hidden path (`child_settle` goes first)"
            );
            let hidden = self.snapshot_hidden(jobs, child, source)?;
            Link::new(hidden, offset)
        }
    }

    /// A SNAPSHOT that makes a new hidden node: it takes the source's pages and the source's place under its old parent (that link keeps its
    /// reference), and the source and the child hang under it. The node's id (`None`: the source is gone). A frame of its own (KT13).
    #[inline(never)]
    fn snapshot_hidden(&mut self, jobs: &mut dyn JobsAt, child: u64, source: u64) -> Option<u64> {
        // (the child's uid is the first of the two its creation took; the node's is the second, so this cannot fail: OD415 (1))
        let child_place = self.vmo(child)?.uid;
        let uid = child_place.wrapping_add(1);
        let (src_job, src_pages, old_parent, src_place) =
            Self::vmo_in(&mut self.slots, source).map(|v| (v.job, v.pages, v.parent, v.place))?;
        jobs.ledger().retain(src_job);
        // (the two children of the new node, inline: the source keeps its own seat, which is its place in the node's set, and the child's is its uid)
        let kids = crate::kids::Kids::of_two((src_place, source), (child_place, child));
        // the hidden node takes the source's pages and the source's place under its old parent (that link keeps its
        // reference); the source and the child each hold one reference on it
        let (floor, paid) = self.take_paid(child);
        let charge = self.settle_frames_paid(jobs, source, paid);
        // (a read-only source is charged for the frames it holds, and they move to the node, which the child paid for: its charge goes back)
        // (and the index leaves it was charged one by one, its floor being 0: the node's own floor, which the child paid, covers them now)
        self.give_back_read_only(jobs, source);
        let hidden = self.place_hidden(source, kids, (floor, charge), uid);
        self.hang_under(source, hidden, old_parent, src_pages);
        Some(hidden)
    }

    /// A read-only source's charge for the frames it holds goes back (they move to the hidden node, which the child paid for), and its index leaves too. A
    /// frame of its own (KT13).
    #[inline(never)]
    fn give_back_read_only(&mut self, jobs: &mut dyn JobsAt, source: u64) {
        if let Some(mut v) = Self::vmo_in(&mut self.slots, source).filter(|v| v.read_only) {
            let gave = core::mem::take(&mut v.charge);
            jobs.ledger().credit(v.job, Resource::Pages, gave);
            let leaves = v.leaves_charged();
            jobs.ledger().credit(
                v.job,
                Resource::KernelBytes,
                leaves.saturating_mul(crate::pagemap::LEAF_BYTES),
            );
        }
    }

    /// The source of a SNAPSHOT hangs under its new hidden node (offset 0, all its pages), which stands where the source stood under its old parent.
    #[inline(never)]
    fn hang_under(&mut self, source: u64, hidden: u64, old_parent: Option<Link>, pages: u64) {
        if let Some(l) = old_parent {
            // (the hidden node takes the source's seat among its siblings, `place_hidden` having given it the source's place: a walk's cursor that is at a sibling
            // before the seat finds the node there, and one that is in the source's subtree goes on to the siblings after the seat)
            let place = self.vmo(source).map_or(0, |v| v.place);
            if let Some(mut p) = Self::vmo_in(&mut self.slots, l.id.get()) {
                p.children.replace(place, hidden);
            }
        }
        if let Some(mut v) = Self::vmo_in(&mut self.slots, source) {
            v.set_parent(Link::new(hidden, 0));
            if v.had_parent == Lineage::Root {
                v.had_parent = Lineage::Hung;
            }
            v.set_inherit(pages);
        }
    }

    /// What an unattached SNAPSHOT child paid ahead for its hidden node: the index leaves, and the pages for the frames (taken out of it).
    #[inline(never)]
    fn take_paid(&mut self, child: u64) -> (u64, u64) {
        Self::vmo_in(&mut self.slots, child).map_or((0, 0), |mut c| {
            (c.hidden_floor_paid.take(), c.hidden_frames_paid.take())
        })
    }

    /// The pages the hidden node is charged for the frames it takes from `source`, one each: what the child paid at `child_prepare` (`paid`), less a
    /// surplus given back (frames the source lost between the two), or plus a shortfall charged now (frames it gained: an ordinary VMO's commit is
    /// free). The kernel attaches through `child_attach_paid`, which charges a shortfall first in the attach's hold (the source may gain frames
    /// while the object is made, OSP4 part 2), so none is expected here; the node is charged for the frames it holds (a shortfall that the job's
    /// limit refuses leaves it short by the difference in a release kernel and stops a debug one: T297 review).
    #[inline(never)]
    fn settle_frames_paid(&mut self, jobs: &mut dyn JobsAt, source: u64, paid: u64) -> u64 {
        let Some(v) = self.vmo(source) else {
            return 0;
        };
        let held = (v.committed.len() as u64).saturating_add(v.committed.swapped() as u64);
        if held > paid {
            // (the node's frames are all charged: the shortfall now, which fits unless the job's limit was reached since the prepare)
            let extra = held.saturating_sub(paid);
            if jobs.ledger().charge(v.job, Resource::Pages, extra).is_ok() {
                return held;
            }
            debug_assert!(false, "the shortfall of a hidden node's frames was refused");
            return paid;
        }
        jobs.ledger()
            .credit(v.job, Resource::Pages, paid.saturating_sub(held));
        held
    }

    /// What the hidden node of `snapshot_hidden` takes from `source`: its job, size, parent link, `inherit`, place and committed pages (the source's index is left empty).
    /// A frame of its own (KT13).
    #[inline(never)]
    #[allow(clippy::type_complexity)]
    fn hidden_take(
        &mut self,
        source: u64,
    ) -> Option<(JobId, u64, Option<Link>, u64, u64, crate::pagemap::PageMap)> {
        let mut v = Self::vmo_in(&mut self.slots, source)?;
        let (job, pages, parent, inherit, seat) = (v.job, v.pages, v.parent, v.inherit, v.place);
        let mut committed = v.committed.take_all();
        let anon = v.pager.is_none();
        drop(v);
        if anon {
            // (T324: a SNAPSHOT ends the write-out of every page of the source: the frames are the hidden node's now, which no write-out is for. They are the
            // swap-out sweep's in the hidden node (a round that found them all in transit may have cleared the bit))
            committed.cancel_all_transit();
            if !committed.is_empty() && crate::swap::on() {
                self.set_bit(F_SWAP_DUE, true);
            }
        }
        Some((job, pages, parent, inherit, seat, committed))
    }

    /// Place the hidden node of `snapshot_hidden`: it takes the source's job, size, parent link, `inherit` and committed pages (the source's
    /// index is left empty), and `children`. The `Vmo` is built in a frame of its own (KT13).
    #[inline(never)]
    fn place_hidden(
        &mut self,
        source: u64,
        children: crate::kids::Kids,
        (floor, charge): (u64, u64),
        uid: u64,
    ) -> u64 {
        // (STR23: the node takes the source's place under the source's parent, so a pager above the source is above the node, and the bit is the source's)
        let pager_above = self.vmo(source).is_some_and(|v| v.pager_above);
        let Some((job, pages, parent, inherit, seat, committed)) = self.hidden_take(source) else {
            return 0; // (not reached: the caller found the source)
        };
        // (built by `place_plain`, whose frame holds the one literal; the rest of what makes it a hidden node is set in the slot)
        let id = self
            .place_plain(
                VmoKind::Plain,
                job,
                pages,
                committed,
                (false, charge, floor),
                (uid, (pages.saturating_mul(PAGE_SIZE), 0)),
            )
            .id;
        if let Some(mut h) = Self::vmo_in(&mut self.slots, id) {
            h.refs = 2;
            h.set_parent(parent);
            h.place = seat;
            h.children = children;
            h.hidden = true;
            h.pager_above = pager_above;
            h.had_parent = if parent.is_some() {
                Lineage::Hung
            } else {
                Lineage::Root
            };
            h.set_inherit(inherit);
        }
        id
    }

    /// Pages of a hidden node's last child: when a hidden node has one child left, the node is merged into it: its pages move to the child
    /// (the child's own win; what the child cannot see is freed), the child takes the node's place under the node's parent, and the node
    /// goes. Nothing changes if the bookkeeping for a move cannot be had (the node stays and the next release tries again).
    #[allow(clippy::arithmetic_side_effects)]
    // INVARIANT: page numbers are below the VMO limit and offsets were checked when the links were made
    fn try_merge<M: PhysMem>(&mut self, mm: &mut Mm<M>, jobs: &mut dyn JobsAt, p: u64) {
        let Some((c, pjob, pparent, pinherit, off_c, c_inherit)) = self.merge_target(p) else {
            return;
        };
        let mut at = 0u64;
        while let Some((pg, entry)) = self
            .vmo(p)
            .and_then(|v| v.committed.next_entry_at_or_after(at))
        {
            at = pg + 1;
            if !self.merge_page(mm, jobs, (p, c), pg, entry, (off_c, c_inherit)) {
                return;
            }
        }
        self.merge_relink(mm, jobs, (p, pjob, pparent, pinherit), c, off_c, c_inherit);
    }

    /// Whether hidden node `p` is to be merged into its last child: (the child, the node's job, parent link and `inherit`, the child's offset
    /// into it and `inherit`), or `None` (it is not hidden, has more than one child, or the child is not linked to it in the same job).
    #[inline(never)]
    fn merge_target(&self, p: u64) -> Option<(u64, JobId, Option<Link>, u64, u64, u64)> {
        let pv = self.vmo(p)?;
        if !pv.hidden || pv.children.len() != 1 {
            return None;
        }
        let (_, c) = pv.children.first()?;
        let cv = self.vmo(c)?;
        let link = cv.parent?;
        if link.id.get() != p || cv.job != pv.job {
            return None;
        }
        Some((c, pv.job, pv.parent, pv.inherit, link.offset, cv.inherit))
    }

    /// One page `pg` of `try_merge`: the entry moves to child `c` (at `pg - off_c`) when the child can see it and has nothing there itself, or
    /// is freed; then it leaves node `p`'s index. `false`: a move, or the room to hold a frame
    /// back (`merged_held_room`), could not have its bookkeeping (nothing changed for this page; stop).
    #[inline(never)]
    fn merge_page<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        jobs: &mut dyn JobsAt,
        (p, c): (u64, u64),
        pg: u64,
        entry: Entry,
        (off_c, c_inherit): (u64, u64),
    ) -> bool {
        let q = pg.checked_sub(off_c).filter(|&q| q < c_inherit);
        let mut transferred = false;
        let mut frame_moved = false;
        let Some(hold) = self.merge_holds_back(c, q, entry) else {
            return false;
        };
        match q {
            Some(q) => {
                let Some(mut g_cvm) = Self::vmo_in(&mut self.slots, c) else {
                    return false;
                };
                let cvm = &mut *g_cvm;
                if cvm.committed.entry(q) != Entry::None {
                    // (shadowed by the child's own page or hole)
                    drop(g_cvm);
                    self.merge_drop(mm, jobs, entry, hold);
                } else {
                    let moved = match entry {
                        Entry::Frame(_) | Entry::Swap(_) => cvm.put_entry(jobs, q, entry),
                        _ => cvm.put(jobs, q, None),
                    };
                    if moved.is_err() {
                        return false;
                    }
                    frame_moved = matches!(entry, Entry::Frame(_));
                    // (a frame that moves into a hidden node takes its page with it: that node is charged for the frames it holds; so is a
                    // read-only child, which paid nothing for its size, OD213 (9))
                    if (cvm.hidden || cvm.read_only)
                        && matches!(entry, Entry::Frame(_) | Entry::Swap(_))
                    {
                        cvm.charge = cvm.charge.saturating_add(1);
                        transferred = true;
                    }
                }
            }
            None => self.merge_drop(mm, jobs, entry, hold),
        }
        // (the frame is the child's, resident and clean: the move leaves no transit (`PageMap::put` forgets it), and a write-out of it under way ends at its answer
        // with the hidden node gone, which `swap_cancel` does not see. The swap-out sweep may have cleared the bit on a round that found the node's pages in transit)
        if frame_moved && crate::swap::on() {
            self.set_bit(F_SWAP_DUE, true);
        }
        if let Some(mut g_pvm) = Self::vmo_in(&mut self.slots, p) {
            let pvm = &mut *g_pvm;
            pvm.clear_page(jobs, pg);
            // (a page out on swap is still committed: its charge moves like a frame's)
            if matches!(entry, Entry::Frame(_) | Entry::Swap(_)) {
                // (the frame is the child's now, or gone: the hidden node's page for it goes back, or passes to a hidden child with it)
                pvm.charge = pvm.charge.saturating_sub(1);
                if !transferred {
                    jobs.ledger().credit(pvm.job, Resource::Pages, 1);
                }
            }
        }
        true
    }

    /// Whether the frame a merge is about to drop (child `c` has its own at `q`, or cannot see the page) is to be held back (T349, TLB2): while the
    /// invalidation of a copy is pending a mapping may still name it, or one just taken away may not be flushed yet, so it is not freed before every
    /// copy walk has ended. The room is made here, before anything changes; `None`: there is none.
    #[inline(never)]
    fn merge_holds_back(&mut self, c: u64, q: Option<u64>, entry: Entry) -> Option<bool> {
        let Entry::Frame(_) = entry else {
            return Some(false);
        };
        let dropped = q.is_none_or(|q| {
            self.vmo(c)
                .is_some_and(|cv| cv.committed.entry(q) != Entry::None)
        });
        let hold = dropped && self.copies_pending();
        (!hold || self.merged_held_room()).then_some(hold)
    }

    /// What a merge drops: a frame the child cannot see goes back, or is held (`hold`: no page's any more and still this store's, counted as a
    /// detached frame); the charge stays where it was (nobody was charged for the hidden node's pages but their owners). A swap slot that goes the
    /// same way goes back to its area (T324).
    #[inline(never)]
    fn merge_drop<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        jobs: &mut dyn JobsAt,
        entry: Entry,
        hold: bool,
    ) {
        match entry {
            Entry::Frame(pfn) if hold => {
                if let Some(l) = self.stranger_looks.as_mut() {
                    l.merged_held.push(pfn);
                    self.detached = self.detached.saturating_add(1);
                }
            }
            Entry::Frame(pfn) => {
                mm.db.dec(pfn).ok();
            }
            Entry::Swap(slot) => {
                jobs.machine().swap().free(slot);
            }
            _ => {}
        }
    }

    /// Room for one more frame in `merged_held`; `false` when the heap has none.
    fn merged_held_room(&mut self) -> bool {
        if self.stranger_looks.is_none() {
            self.stranger_looks = StrangerLooks::made();
        }
        self.stranger_looks
            .as_mut()
            .is_some_and(|l| l.merged_held.try_reserve(1).is_ok())
    }

    /// The end of `try_merge`: the child takes the node's place under the node's parent, and the node goes (a frame of its own: KT13).
    #[inline(never)]
    fn merge_relink<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        jobs: &mut dyn JobsAt,
        (p, pjob, pparent, pinherit): (u64, JobId, Option<Link>, u64),
        c: u64,
        off_c: u64,
        c_inherit: u64,
    ) {
        let new_parent = pparent.map(|l| Link {
            id: l.id,
            offset: l.offset.saturating_add(off_c),
        });
        // (the child takes the node's seat among the node's siblings, as it takes its place under its parent: a walk's cursor at a sibling or at either node
        // finds the next sibling after the seat, `kids`)
        let seat = self.vmo(p).map_or(0, |v| v.place);
        if let Some(mut cvm) = Self::vmo_in(&mut self.slots, c) {
            cvm.set_parent(new_parent);
            cvm.place = seat;
            if pparent.is_some() {
                cvm.set_inherit(c_inherit.min(pinherit.saturating_sub(off_c)));
            }
        }
        if let Some(l) = pparent {
            if let Some(mut pp) = Self::vmo_in(&mut self.slots, l.id.get()) {
                pp.children.replace(seat, c);
            }
        }
        // the node's reference on its parent passes to the child with the link; its job use goes
        debug_assert!(
            self.vmo(p)
                .is_none_or(|v| v.committed.next_entry_at_or_after(0).is_none()),
            "a merged node leaves nothing in its index (but the empty leaves of its floor, OD229)"
        );
        let (floor, handed) = self
            .vmo(p)
            .map_or((0, 0), |v| (v.leaf_floor.get(), v.charge));
        if self.discard(p) {
            // (what the children that left handed it: the frames it held are the last child's now, or gone)
            jobs.ledger().credit(pjob, Resource::Pages, handed);
            // (the hidden node's leaves were paid ahead: every one of its entries has gone, so only the floor is charged)
            jobs.ledger().credit(
                pjob,
                Resource::KernelBytes,
                floor.saturating_mul(crate::pagemap::LEAF_BYTES),
            );
            jobs.ledger().release(pjob);
        }
        if self.live == 0 {
            self.free_zero(mm);
        }
    }

    fn free_zero<M: PhysMem>(&mut self, mm: &mut Mm<M>) {
        if self.bit(F_ZERO_PINNED) {
            return;
        }
        if let Some(z) = self.zero.take() {
            let _ = mm.db.dec(z);
        }
    }

    /// The frame a read of a page nobody has committed maps read-only in a VMO that inherits (allocated on first use, freed with the last VMO).
    fn zero_frame<M: PhysMem>(&mut self, mm: &mut Mm<M>) -> Result<Pfn, FaultError> {
        if let Some(z) = self.zero {
            return Ok(z);
        }
        let pfn = mm.db.alloc().ok_or(FaultError::NoMemory)?;
        mm.mem.zero_frame(pfn);
        self.zero = Some(pfn);
        Ok(pfn)
    }

    /// Frames the store holds outside any VMO's pages (the shared zero frame): 0 or 1.
    pub fn zero_frames(&self) -> u64 {
        // (a family's store shows the holder's shared frame, which the holder counts once)
        u64::from(self.zero.is_some() && !self.is_family())
    }

    /// What a family publishes for the ledger's audit (T305 B, J6): read under its lock, summed by the audit with no family lock held. From the
    /// running totals, brought up to date over the slots changed since the last call (`SlotTable::settle`), so a section's end costs what the
    /// section changed, not the family's size. `recount` is the same from scratch; a debug build compares the two for a small store.
    pub fn totals(&mut self) -> VmoTotals {
        self.slots.settle();
        let t = VmoTotals {
            live: self.live as u64,
            frames: self.slots.frames.saturating_add(self.detached),
            charged: self.slots.charged,
            dma: self.dma.pages,
            promised: self.slots.promised,
        };
        debug_assert!(
            self.slots.len() > 64 || t == self.recount(),
            "the running totals agree with a recount"
        );
        t
    }

    /// `totals` counted from scratch, a walk of every slot (the host checks and audits: `totals` must always equal it).
    pub fn recount(&self) -> VmoTotals {
        // (one walk for the three sums, each as `frames_held`, `charged_pages` and `promised_bytes` count it: a debug kernel recounts a small
        // store at every section's end, so five walks were a cost of every fault, KT5; `vmofamily_model` holds it to `recount_by_walks`)
        let (mut frames, mut charged, mut promised) = (0u64, 0u64, 0u64);
        for s in self.slots.iter() {
            if let Some(v) = s.vmo.as_ref() {
                if v.kind == VmoKind::Plain {
                    frames = frames.saturating_add(v.committed.len() as u64);
                    charged = charged
                        .saturating_add(v.charge)
                        .saturating_add(v.hidden_frames_paid.get());
                }
                promised = promised.saturating_add(v.promised_bytes());
            }
            // (not a dying DMA VMO's frames: they are in `dma.pages` until `drain_dying` frees them, J6 L1 counts them there)
            if let Some(d) = s.dying.as_ref().filter(|d| !d.dma()) {
                frames = frames.saturating_add(d.committed.len() as u64);
                charged = charged.saturating_add(d.charge);
            }
        }
        VmoTotals {
            live: self.live as u64,
            frames: frames.saturating_add(self.detached),
            charged,
            dma: self.dma.pages,
            promised,
        }
    }

    /// `recount` as three walks of their own (`frames_held`, `charged_pages`, `promised_bytes`): the host tests hold the one walk to them.
    pub fn recount_by_walks(&self) -> VmoTotals {
        VmoTotals {
            live: self.live as u64,
            frames: self.frames_held(),
            charged: self.charged_pages(),
            dma: self.dma.pages,
            promised: self.promised_bytes(),
        }
    }

    /// The heap's bytes of index promised to every live VMO and not built yet (OD228, `Vmo::promised_bytes`; tests and audits).
    pub fn promised_bytes(&self) -> u64 {
        self.slots
            .iter()
            .filter_map(|s| s.vmo.as_ref())
            .map(Vmo::promised_bytes)
            .sum()
    }

    /// Does a VMO of this store wait to be given back in batches (`drain_dying`)?
    pub fn has_dying(&self) -> bool {
        self.dying_head != 0
    }

    /// Has the copy log entries (some thread owes a sync)?
    pub fn has_copies(&self) -> bool {
        !self.copy_log.is_empty()
    }

    /// Has thread `tid` entries in the copy log? One search of the map of threads.
    pub fn has_copies_of(&self, tid: u64) -> bool {
        self.copy_log.run(tid).is_some()
    }

    /// The thread whose fault or call this section runs: what the section logs is that thread's to sync (T335 (5)). The holder of the families sets it
    /// as it opens a section; a section nobody sets it for logs as thread 0.
    pub fn set_logger(&mut self, tid: u64) {
        self.logger = tid;
        self.copy_state &= !OWE_REFUSED;
    }

    /// The logger cannot remember this family (it has no room for one more, OD285 (3)): until the next `set_logger`, a change that would be logged is
    /// refused with `FaultError::NoMemory` (nothing taken), as one is when the log has no room.
    pub fn refuse_logging(&mut self) {
        self.copy_state |= OWE_REFUSED;
    }

    /// What this section left its logger owing, since the last call: (an entry was logged in this family, a fault took translations away from its own
    /// space). The holder of the families reads it as the section ends and keeps it with the thread (`cowsync::Owed`).
    pub fn take_owed(&mut self) -> (bool, bool) {
        let owed = (
            self.copy_state & OWE_LOGGED != 0,
            self.copy_state & OWE_REPLACED != 0,
        );
        self.copy_state &= !(OWE_LOGGED | OWE_REPLACED);
        owed
    }

    /// A fault of this section took translations away from its space (`take_owed`).
    fn note_replaced(&mut self) {
        self.copy_state |= OWE_REPLACED;
    }

    /// Take one of thread `tid`'s entries out of the log, `(node, first, count)`; `None` when it has none left. Another thread's entries stay for it. **The
    /// node comes back as a bare id** (the host tests' and models' form; the kernel's sync takes `take_copy`'s `VmoRef`).
    #[doc(hidden)]
    pub fn take_copy_of(&mut self, tid: u64) -> Option<(u64, u64, u64)> {
        self.take_copy(tid).map(|(n, f, c)| (n.id, f, c))
    }

    /// Take one of thread `tid`'s entries out of the log: the node as the entry logged it (it may be gone: the `VmoRef`'s uid says), the first page and
    /// the count; `None`: the thread has none left in this family. **Looks at no entry of another thread**: one search of the map of threads (O(log threads)),
    /// then the run's newest entry (KW1: the cost of a sync does not grow with the log). Sound across sections because only thread `tid` logs entries of
    /// `tid` (and it is the thread that is syncing).
    pub fn take_copy(&mut self, tid: u64) -> Option<(VmoRef, u64, u64)> {
        let e = self.copy_log.take(tid)?;
        Some((
            VmoRef {
                id: e.node,
                uid: e.uid,
            },
            e.first,
            e.count,
        ))
    }

    /// Take one of thread `tid`'s entries and begin, in this same hold, its walk over the mappings of the node and every node below it (the bound read
    /// now, after the change the entry records was committed: T335 (5)). `None`: the thread has nothing left to sync in this family.
    pub fn copy_sync_begin(&mut self, tid: u64) -> Option<crate::mapwalk::MapperWalk> {
        let (node, first, count) = self.take_copy(tid)?;
        Some(self.copy_walk_begin(node, first, count))
    }

    /// The walk of an entry taken (`copy_sync_begin`'s second half).
    fn copy_walk_begin(
        &mut self,
        node: VmoRef,
        first: u64,
        count: u64,
    ) -> crate::mapwalk::MapperWalk {
        // (until `copy_sync_end`: the walk is under way, and the family keeps a pending invalidation)
        if self.syncing() < u32::MAX >> SYNCING_SHIFT {
            self.copy_state = self.copy_state.saturating_add(1 << SYNCING_SHIFT);
        }
        // (a node that is not the one the entry logged has gone, and its pages with it: the walk is empty but still ends as a copy walk does)
        crate::mapwalk::MapperWalk::new_of(self, node, first, count)
    }

    /// The end of a walk `copy_sync_begin` began, its last visit done (`WalkEnd::Copy`'s last section): the family is no longer being synced by it.
    /// The last walk with no copy left pending first gives back what the merges kept for one (`merged_held`), [`MERGED_HELD_SLICE`] frames a call
    /// (KW1): **`true`: not done, call again** in a section of its own (the walk stays under way, so what a merge drops meanwhile is kept too).
    pub fn copy_sync_end<M: PhysMem>(&mut self, mm: &mut Mm<M>) -> bool {
        debug_assert!(self.syncing() > 0, "a copy walk ends that began");
        if !self.has_copies() && self.syncing() == 1 && self.merged_free_slice(mm) {
            return true;
        }
        if self.syncing() > 0 {
            self.copy_state = self.copy_state.saturating_sub(1 << SYNCING_SHIFT);
        }
        false
    }

    /// Give back a slice of the frames the merges kept; `true` when some are left.
    #[inline(never)]
    fn merged_free_slice<M: PhysMem>(&mut self, mm: &mut Mm<M>) -> bool {
        let Some(l) = self.stranger_looks.as_mut() else {
            return false;
        };
        let mut held = core::mem::take(&mut l.merged_held);
        let from = held.len().saturating_sub(MERGED_HELD_SLICE);
        self.range_free(mm, held.get(from..).unwrap_or_default());
        held.truncate(from);
        let left = !held.is_empty();
        if let Some(l) = self.stranger_looks.as_mut().filter(|_| left) {
            l.merged_held = held;
        }
        self.drop_looks_if_empty();
        left
    }

    /// Is a copy invalidation pending in this family: an entry in the log, or one taken whose walk is under way (a space it has not reached may
    /// still read the frame the copy replaced). A takeover waits for neither (COW1, OD285 (10)).
    pub fn copies_pending(&self) -> bool {
        self.has_copies() || self.syncing() > 0
    }

    /// The copy walks under way in this family (`copy_state`).
    fn syncing(&self) -> u32 {
        self.copy_state >> SYNCING_SHIFT
    }

    /// The entries of the copy log, thread by thread (a model test reads who logged what). Walks every entry: tests and audits.
    #[doc(hidden)]
    pub fn copy_entries(&self) -> alloc::vec::Vec<CopyEntry> {
        let mut out = alloc::vec::Vec::new();
        for (tid, run) in self.copy_log.runs() {
            out.extend(run.entries().map(|e| CopyEntry {
                tid,
                node: e.node,
                uid: e.uid,
                first: e.first,
                count: e.count,
            }));
        }
        out
    }

    /// The shared zero frame a read of a page nobody committed maps, if there is one (a model test tells such a translation from a stale one).
    pub fn zero_pfn(&self) -> Option<Pfn> {
        self.zero
    }

    /// Is a dirty notice owed to some pager (`take_notice`), or a pager VMO's going to be told to its pager's waiters (`take_gone`)?
    pub fn has_notices(&self) -> bool {
        self.notices_due != 0
            || !self.gone.is_empty()
            || !self.released.is_empty()
            || !self.retired.is_empty()
    }

    /// Is the store empty: no VMO, none dying, nothing logged, no need posted (a family's store can then go)?
    pub fn is_empty(&self) -> bool {
        self.live == 0
            && self.dying_head == 0
            && !self.copies_pending()
            && self.need.is_none()
            && self.detached == 0
            && self.dma.pages == 0
            && self.gone.is_empty()
            && self.released.is_empty()
            && self.retired.is_empty()
    }

    /// The shared zero frame, made now (the kernel does it at boot so that a leak check that counts frames sees it in its baseline).
    pub fn ensure_zero<M: PhysMem>(&mut self, mm: &mut Mm<M>) {
        if self.zero_frame(mm).is_ok() {
            self.set_bit(F_ZERO_PINNED, true);
        }
    }

    /// Does process `owner` have a **writable** mapping that covers byte `offset` of VMO `vmo`? (NR7, F5: the owner of a shared PI futex is a thread of a process that
    /// has, and a thread that holds no such mapping is not lent a priority by the lock: OF4.) Read from the VMO's list of mappings, which is kept in (owner, base)
    /// order: one range lookup, over the owner's mappings of **this VMO** only, not over the regions of its space. The caller holds the VMO's family.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: a region's pages and the VMO's offsets were checked when it was inserted
    pub fn maps_writable_by(&self, vmo: VmoRef, owner: u64, offset: u64) -> bool {
        self.uid(vmo.id) == Some(vmo.uid)
            && self.vmo(vmo.id).is_some_and(|v| {
                v.maps.range((owner, 0)..=(owner, u64::MAX)).any(|(_, m)| {
                    m.writable()
                        && offset >= m.vmo_page() * PAGE_SIZE
                        && offset < (m.vmo_page() + m.pages()) * PAGE_SIZE
                })
            })
    }

    /// The frame of page `page` of VMO `id` when the VMO itself owns it (in its own index: not inherited, not out on swap, no walk over the VMO's
    /// mappings under way): where a dead PI owner's word is found when no mapping of it is left (F5, T335 slice D). A caller that then writes it
    /// through the kernel's map says so first (`word_written`). `None`: the VMO does not own a frame there.
    pub fn owned_word_frame(&self, id: u64, page: u64) -> Option<Pfn> {
        self.vmo(id)
            .filter(|v| !v.hidden && !Self::walking(v))?
            .committed
            .get(page)
    }

    /// The kernel is about to write page `page` of VMO `id` through its own map (a dead PI owner's word that `owned_word_frame` found): a write-out of it to
    /// swap that is under way ends, and a pager's page is dirty, as for a `vmo_write`.
    pub fn word_written(&mut self, id: u64, page: u64) {
        self.mark_written(id, page.saturating_mul(PAGE_SIZE), 1);
    }

    /// How many entries the copy log holds (a model test sees whether a store logged a copy). Walks every run: tests and audits.
    #[doc(hidden)]
    pub fn copy_log_len(&self) -> usize {
        self.copy_log.runs().map(|(_, r)| r.len()).sum()
    }

    /// How many threads have a run in the copy log (a test of the log's shape).
    #[doc(hidden)]
    pub fn copy_log_threads(&self) -> usize {
        self.copy_log.runs().count()
    }

    /// Check the shape of every family: children lists and parent links agree, a hidden node has two or more children (`strict`; one
    /// is tolerated otherwise: a merge that could not get memory is retried at the next release), every node reaches a root by its parent links within the family's
    /// node count (no cycle: a climb up a corrupt chain would never end, VID4), a node's references cover its handle-less holders (tests and audits).
    pub fn audit_families(&self, strict: bool) -> Result<(), &'static str> {
        for i in 0..self.slots.len() {
            let Some(slot) = self.slots.get(i) else {
                continue;
            };
            let Some(v) = slot.vmo.as_ref() else {
                continue;
            };
            let id = self.id_at(i, slot.gen);
            if v.hidden && v.children.len() < if strict { 2 } else { 1 } {
                return Err("a hidden node has fewer than two children");
            }
            self.audit_children(v, id)?;
            if let Some(l) = v.parent {
                let pv = self.vmo(l.id.get()).ok_or("a parent that does not exist")?;
                if pv.children.get(v.place) != Some(id) {
                    return Err("a parent that does not list its child");
                }
                // (STR23: a node's pager bit is its parent's pager or its parent's own bit, a hidden node's included: nothing under a pager forgets it)
                if v.pager_above != (pv.pager.is_some() || pv.pager_above) {
                    return Err("a node's pager bit does not follow its parent's");
                }
            } else if v.pager_above {
                return Err("a root with a pager above it");
            }
            // (STR16: the marks of what a pager holds are on the pager's own VMO only: a copy, hidden or not, holds the pages it wrote, which are never the pager's)
            if v.pager.is_none() && Self::marks_on(v) {
                return Err("a node with no pager of its own holds a mark of a pager");
            }
            if !self.reaches_root(id) {
                return Err("a chain that does not reach a root within the family's nodes");
            }
            // (VID5: a shallow SNAPSHOT's pending copy is owed only while its fence is up: the fence's end makes the copies and clears the mark in one section)
            if v.pend != Pend::None && v.holder.walk & WALK_SNAPSHOT == 0 {
                return Err("a shallow SNAPSHOT's copy is pending outside its fence");
            }
            let holders = u32::try_from(v.children.len()).unwrap_or(u32::MAX);
            if v.refs < holders {
                return Err("fewer references than children");
            }
        }
        self.audit_copy_log()
    }

    /// Does any entry of `v`'s index carry a pager's mark (`PAGER_HAS` on a frame) or stand for a page the pager holds (`Entry::Owed`)? (An audit: it walks the index.) A frame of its own (KT13).
    #[inline(never)]
    fn marks_on(v: &Vmo) -> bool {
        let mut at = 0u64;
        while let Some((page, entry)) = v.committed.next_entry_at_or_after(at) {
            if matches!(entry, Entry::Owed(_)) || v.committed.mark(page).is_some() {
                return true;
            }
            at = page.saturating_add(1);
        }
        false
    }

    /// Each child of `v` (id `id`) exists, names `v` as its parent and is at its own place. A frame of its own (KT13).
    #[inline(never)]
    fn audit_children(&self, v: &Vmo, id: u64) -> Result<(), &'static str> {
        let bad = v.children.try_each(|place, c| {
            let Some(cv) = self.vmo(c) else {
                return core::ops::ControlFlow::Break("a child that does not exist");
            };
            if cv.parent.map(|l| l.id.get()) != Some(id) {
                return core::ops::ControlFlow::Break("a child that does not name its parent");
            }
            if cv.place != place {
                return core::ops::ControlFlow::Break("a child that is not at its own place");
            }
            core::ops::ControlFlow::Continue(())
        });
        bad.map_or(Ok(()), Err)
    }

    /// OD285 (5): an entry of the copy log names a VMO a fault or a write was made in, never a hidden node, which is neither mapped nor written, and no node
    /// becomes hidden; a node that went, and an id another VMO has now, is not what the entry names. A frame of its own (KT13).
    #[inline(never)]
    fn audit_copy_log(&self) -> Result<(), &'static str> {
        for (_, run) in self.copy_log.runs() {
            for e in run.entries() {
                if self.vmo(e.node).is_some_and(|v| v.uid == e.uid && v.hidden) {
                    return Err("a copy-log entry names a hidden node");
                }
            }
        }
        Ok(())
    }

    /// Take one more reference on a VMO (a region maps it). `Err` if the id is not a live VMO.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: a VMO has one reference per region plus its creator's: bounded by the region and object limits, far below u32::MAX
    pub fn retain(&mut self, id: u64) -> Result<(), VmoGone> {
        let mut v = Self::vmo_in(&mut self.slots, id).ok_or(VmoGone)?;
        v.refs += 1;
        Ok(())
    }

    /// How many holders a live VMO has (its creator and the regions that map it).
    pub fn refs(&self, id: u64) -> Option<u32> {
        self.vmo(id).map(|v| v.refs)
    }

    /// Is `id` a plain VMO that only one reference holds and that has no parent and no children (L19: its pages can be given back in chunks before
    /// the last reference goes, because nothing else maps or inherits them)?
    pub fn is_unshared_plain(&self, id: u64) -> bool {
        self.vmo(id).is_some_and(|v| {
            v.refs == 1 && v.kind == VmoKind::Plain && v.parent.is_none() && v.children.is_empty()
        })
    }

    /// Drop one reference on a VMO; the last one frees it: its pages go back and its job is credited. The creator's reference is dropped when the
    /// object a handle names is destroyed (or by the kernel for its own VMOs), a mapping's when the region goes (L15: no scan for VMOs that
    /// nothing maps any more). Frames still mapped somewhere hold references of their own.
    #[allow(clippy::arithmetic_side_effects)]
    // INVARIANT: refs >= 1 for a live VMO
    pub fn release<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        jobs: &mut dyn JobsAt,
        id: u64,
    ) -> Result<(), VmoGone> {
        // (a child holds a reference on its parent: when it goes, the parent loses one, and so on up the family, without recursion)
        let mut cur = id;
        let mut first = true;
        loop {
            let left = {
                let Some(mut v) = Self::vmo_in(&mut self.slots, cur) else {
                    return if first { Err(VmoGone) } else { Ok(()) };
                };
                v.refs -= 1;
                v.refs
            };
            if left > 0 {
                if !first {
                    // a hidden node whose other child went has one left: fold it into that child
                    self.try_merge(mm, jobs, cur);
                }
                return Ok(());
            }
            match self.release_last(mm, jobs, cur) {
                Err(gone) => return if first { Err(gone) } else { Ok(()) },
                Ok(None) => return Ok(()),
                Ok(Some(parent)) => {
                    cur = parent;
                    first = false;
                }
            }
        }
    }

    /// A pager VMO's last reference went (`release_last`): it is no longer counted among the room made for notes, and its note ("gone") is left for the memory worker, which
    /// ends the waits for its pages BAD_HANDLE after the family's section (the room was made when the VMO was). A frame of its own (KT13).
    #[inline(never)]
    fn pager_vmo_left(&mut self, slot_i: usize) {
        // (a file VMO a pager allows the growth of (STR2) leaves its note as a pager VMO does: its room was made at the attach)
        let gone = self
            .slots
            .get(slot_i)
            .and_then(|s| s.vmo.as_ref())
            .and_then(|v| {
                v.pager
                    .or_else(|| v.file.as_deref().and_then(|f| f.granter))
                    .map(|t| (v.uid, t.obj()))
            });
        if let Some((uid, obj)) = gone {
            self.pager_vmos = self.pager_vmos.saturating_sub(1);
            // (negative control `fault-aread-no-gone-note`: no note is left, and the waits for the VMO's pages are never ended)
            if let (Some(obj), false) = (obj, cfg!(feature = "fault-aread-no-gone-note")) {
                self.note_gone(uid, obj);
            }
        }
    }

    /// The last reference on VMO `cur` went (`release`): it leaves its slot, its pages go back (at once, or in batches by `drain_dying`) with
    /// their credits, and its parent loses it as a child. The parent, which loses the reference the VMO held on it (`Ok(None)`: none, or a
    /// device VMO; `Err`: the VMO is not there). A frame of its own, the one that holds the `Vmo` (KT13).
    #[allow(clippy::arithmetic_side_effects)]
    // INVARIANT: dma.pages was increased by exactly vmo.pages when the VMO was created, so it is at least vmo.pages
    #[inline(never)]
    fn release_last<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        jobs: &mut dyn JobsAt,
        cur: u64,
    ) -> Result<Option<u64>, VmoGone> {
        let Some(slot_i) = self.end_slot(cur) else {
            return Err(VmoGone);
        };
        // (the VMO is not moved out of its slot: what is needed of it is taken, and the rest is dropped in place, KT13)
        let Some(v) = self.slots.get_mut(slot_i).and_then(|s| s.vmo.as_mut()) else {
            return Err(VmoGone); // (not reached: `end_slot` found the VMO there)
        };
        let (kind, job, pages, parent, place) = (v.kind, v.job, v.pages, v.parent, v.place);
        let (charge, floor, hidden_paid) =
            (v.charge, v.leaf_floor.get(), v.hidden_floor_paid.get());
        let (frames_paid, large_pages) =
            (v.hidden_frames_paid.get(), if v.large { pages } else { 0 });
        let unlisted = v.maps.is_empty();
        let batched = v.committed.len() > crate::aspace::RANGE_STEP;
        if v.notice_due {
            // (a pager's VMO that goes owes its pager nothing: the notice is not delivered)
            self.notices_due = self.notices_due.saturating_sub(1);
        }
        self.pager_vmo_left(slot_i);
        self.file_released(slot_i);
        self.image_released(mm, cur);
        if self.live == 0 {
            self.free_zero(mm);
        }
        if kind == VmoKind::Device {
            self.release_device(jobs, job, slot_i);
            return Ok(None);
        }
        debug_assert!(unlisted, "ML1: a VMO went with a region still listed on it");
        // (T318: a LARGE VMO's pages are not the job's large pages any more; the frames go back with the batches below, and the pages' charge with them)
        Self::credit_released(jobs, job, (hidden_paid, frames_paid, large_pages));
        // A DMA VMO, decided here and not by the size test (IOMMU3): its last holder has gone (a handle, a region, or a device
        // mapping whose fence has completed), so neither a hart nor a device can reach its frames. `create_dma_in` has no
        // per-object limit (IOMMU-SPEC 4.7), so a large one goes back in
        // batches like any other VMO, and its pages leave the DMA backstop as `drain_dying` frees them; a small one, at once.
        let dma = kind == VmoKind::Dma;
        if dma && !batched {
            self.dma.give_back(pages);
        }
        if batched {
            // a big one: its pages go back in batches (`drain_dying`), with the credits; nothing of it is reachable by id any more
            self.stash_dying(slot_i, job, kind != VmoKind::Device, dma, (charge, floor));
        } else {
            self.free_committed(mm, jobs, job, slot_i, (charge, floor));
            self.free_slot(slot_i);
        }
        Ok(self.leave_parent(parent, place, cur))
    }

    /// The VMO in slot `slot_i`, which is going, had a file record, or is a PRIVATE child made from a File of its source (STR7: `source` has one outside holder fewer, and its maker is told if it was the last).
    #[inline(never)]
    fn file_released(&mut self, slot_i: usize) {
        let Some(v) = self.slots.get(slot_i).and_then(|s| s.vmo.as_ref()) else {
            return;
        };
        let (file_node, source, exec) = (
            v.file.as_deref().map(|f| f.append.st.node()),
            v.out_file,
            v.out_exec,
        );
        if let Some(node) = file_node {
            self.file_recs = self.file_recs.saturating_sub(1);
            self.node_retired(node);
        }
        if let Some(src) = source {
            debug_assert!(
                self.vmo(src.get()).is_some_and(|f| f.file.is_some()),
                "the file of a counted copy is gone or has no record"
            );
            self.file_out_drop(src.get(), Hold { exec, write: false });
        }
    }

    /// Put the note of a pager VMO that went on the queue. The room is there (`reserve_pager_note`); a store whose room was not made (a host test's) makes it here.
    #[inline(never)]
    fn note_gone(&mut self, uid: u64, obj: crate::object::ObjId) {
        if self.gone.len() == self.gone.capacity() && self.gone.try_reserve(1).is_err() {
            debug_assert!(
                false,
                "a pager VMO's note has no room: its creation made it"
            );
            return;
        }
        self.gone.push((uid, obj));
    }

    /// A device VMO goes (`release_last`): its frames are not ours, so nothing was charged and nothing is freed. A frame of its own (KT13).
    #[inline(never)]
    fn release_device(&mut self, jobs: &mut dyn JobsAt, job: JobId, slot_i: usize) {
        jobs.ledger().release(job);
        drop(self.take_index(slot_i));
        self.free_slot(slot_i);
    }

    /// VMO `child` is gone: its parent (if it had one) no longer lists it. The parent, which loses the reference the child held on it.
    #[inline(never)]
    fn leave_parent(&mut self, parent: Option<Link>, place: u64, child: u64) -> Option<u64> {
        let l = parent?;
        if let Some(mut p) = Self::vmo_in(&mut self.slots, l.id.get()) {
            // (the seat is the child's own: a seat another node took, a merge's, is not removed)
            if p.children.get(place) == Some(child) {
                p.children.remove(place);
            }
        }
        Some(l.id.get())
    }

    /// What a VMO that goes gives back besides its pages: `credit_unattached`, and the large pages of a LARGE one (T318). A frame of its own (KT13).
    #[inline(never)]
    fn credit_released(jobs: &mut dyn JobsAt, job: JobId, (floor, frames, large): (u64, u64, u64)) {
        Self::credit_unattached(jobs, job, (floor, frames));
        if large > 0 {
            jobs.ledger().credit(job, Resource::LargePages, large);
        }
    }

    /// A SNAPSHOT child that never joined its family goes: what it paid ahead for the hidden node (its leaves, and a page for each frame it would have taken
    /// over) is credited.
    #[inline(never)]
    fn credit_unattached(jobs: &mut dyn JobsAt, job: JobId, (floor, frames): (u64, u64)) {
        if frames > 0 {
            jobs.ledger().credit(job, Resource::Pages, frames);
        }
        if floor > 0 {
            jobs.ledger().credit(
                job,
                Resource::KernelBytes,
                floor.saturating_mul(crate::pagemap::LEAF_BYTES),
            );
        }
    }

    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: slot_i came from `end_slot`; slot indices fit u32 (the free list holds u32)
    fn stash_dying(
        &mut self,
        slot_i: usize,
        job: JobId,
        charged: bool,
        dma: bool,
        (charge, floor): (u64, u64),
    ) {
        let committed = self.take_index(slot_i);
        let head = self.dying_head;
        let slot = &mut self.slots[slot_i];
        let flags = u32::try_from(floor)
            .unwrap_or(DYING_DMA - 1)
            .min(DYING_DMA - 1)
            | if charged { DYING_CHARGED } else { 0 }
            | if dma { DYING_DMA } else { 0 };
        slot.dying = Some(DyingVmo {
            job,
            floor_flags: flags,
            committed,
            charge,
        });
        slot.dying_next = head;
        self.dying_head = slot_i as u32 + 1;
        // (OMM4: a dying VMO is a range of the drain; a call refused for room helps the drain until as many have ended as had begun when it was refused)
        DRAINS_QUEUED.fetch_add(1, core::sync::atomic::Ordering::SeqCst);
        self.flag(&DRAIN_PENDING, true);
    }

    /// Give back up to `budget` pages of the VMOs that are dying (T207 PR 3c): the frames' references go, the job is credited as they do, and a VMO
    /// that has nothing left releases its job and frees its slot (counted in [`DRAINS_DONE`]). Returns whether work is left. The kernel runs it on its memory
    /// worker, a step of `RANGE_STEP` pages at a time, and a call refused for room helps it (OMM4): a close returns before its pages are back.
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: dying_head - 1 is a slot with a dying VMO; the leaf count only falls
    pub fn drain_dying<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        jobs: &mut dyn JobsAt,
        budget: usize,
    ) -> bool {
        let head = self.dying_head;
        if head == 0 {
            self.flag(&DRAIN_PENDING, false);
            return false;
        }
        let i = head as usize - 1;
        let slot = &mut self.slots[i];
        let next = slot.dying_next;
        let Some(d) = slot.dying.as_mut() else {
            self.dying_head = next;
            return self.dying_head != 0;
        };
        let leaves = (d.committed.leaf_count() as u64).max(d.leaf_floor());
        // (STR4: nobody will store to a dying VMO: its grants go, and the leaves that held only them are credited below with the others)
        d.committed.drop_grants();
        // (the ledger first, T311: the frames go back while it is held, so the audit, which takes it, does not see them gone from the leaf while
        // the family still counts them; a DMA VMO's are counted as DMA, not as the family's published frames, until the section's end)
        let _ = jobs.ledger();
        let (freed, elsewhere) = Self::drain_pages(&mut d.committed, (mm, jobs), budget);
        // (the charge goes back as the frames do, so that the machine cannot commit what is still held; a hidden node, which holds the source's frames
        // and is charged nothing, credits none; whatever of the charge no frame was held for goes with the last)
        let now = freed.min(d.charge);
        d.charge -= now;
        let ledger = jobs.ledger();
        ledger.credit(d.job, Resource::Pages, now.saturating_sub(elsewhere));
        if d.dma() {
            // (its frames leave the DMA backstop as they go back: D4)
            self.dma.give_back(freed);
        }
        if d.charged() {
            ledger.credit(
                d.job,
                Resource::KernelBytes,
                (leaves - (d.committed.leaf_count() as u64).max(d.leaf_floor()))
                    .saturating_mul(crate::pagemap::LEAF_BYTES),
            );
        }
        if d.committed.next_entry_at_or_after(0).is_none() {
            ledger.credit(d.job, Resource::Pages, d.charge);
            if d.charged() {
                ledger.credit(
                    d.job,
                    Resource::KernelBytes,
                    d.leaf_floor().saturating_mul(crate::pagemap::LEAF_BYTES),
                );
            }
            ledger.release(d.job);
            note_drained();
            slot.dying = None;
            slot.dying_next = 0;
            self.dying_head = next;
            self.free_slot(i);
        }
        let more = self.dying_head != 0;
        if !more {
            self.flag(&DRAIN_PENDING, false);
        }
        more
    }

    /// Take up to `budget` pages out of a dying VMO's index: the frames' references go (and the swap slots), a page a writer pays for is credited to the writer first (STR5, `payer::drain_unpay`).
    /// Returns the frames freed and the pages a writer paid for. A frame of its own (KT13).
    #[inline(never)]
    fn drain_pages<M: PhysMem>(
        committed: &mut crate::pagemap::PageMap,
        (mm, jobs): (&mut Mm<M>, &mut dyn JobsAt),
        budget: usize,
    ) -> (u64, u64) {
        let (mut n, mut freed, mut elsewhere) = (0usize, 0u64, 0u64);
        let mut run = payer::DirtyRun::new();
        while n < budget {
            let Some((pg, _)) = committed.next_entry_at_or_after(0) else {
                break;
            };
            // (STR5: a page a writer pays for is credited to the writer first)
            elsewhere = elsewhere.saturating_add(payer::drain_unpay(committed, jobs, pg, &mut run));
            match committed.clear(pg) {
                Entry::Frame(pfn) => {
                    let dropped = mm.db.dec(pfn);
                    debug_assert!(
                        dropped.is_ok(),
                        "a committed page holds the VMO's reference"
                    );
                    freed = freed.saturating_add(1);
                }
                // (T324: the slot goes back to its area)
                Entry::Swap(slot) => {
                    jobs.machine().swap().free(slot);
                }
                _ => {}
            }
            n = n.saturating_add(1);
        }
        // (STR6: the count of the writers' pages that went, and their uses, once the credits are all made)
        run.settle(jobs.ledger());
        (freed, elsewhere)
    }

    /// Drain every dying VMO (the host tests, which have no switch points to run it between).
    pub fn drain_all<M: PhysMem>(&mut self, mm: &mut Mm<M>, jobs: &mut dyn JobsAt) {
        while self.drain_dying(mm, jobs, usize::MAX) {}
    }

    /// Write bytes into a VMO at `offset`, committing pages as needed (loading a program image, filling a buffer before it is shared). Nothing is written if the range does
    /// not fit inside the VMO. **In one hold**, plan and apply together (the host tests' and the kernel's own writes of a VMO that has no chain); `vmo_write` slices the plan
    /// (`write_step`).
    pub fn write<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        jobs: &mut dyn JobsAt,
        id: u64,
        offset: u64,
        data: &[u8],
    ) -> Result<(), VmoError> {
        let mut at = PlanAt::one_hold();
        if !self.write_step(mm, jobs, id, offset, data, &mut at)? {
            debug_assert!(false, "a plan that holds ends in one slice");
            return Err(VmoError::NoMemory);
        }
        Ok(())
    }

    /// One section of a write (VID4, the plan/apply split, OD418 (3)): **plan** the pages of the range a slice at a time (at most `WALK_BUDGET` links of the chains and
    /// children of hidden nodes in all, each page a climb and, for an inherited frame, the scan of the hidden node's children, both kept in `at`), and when every page is
    /// planned **apply** the plan in this same section: no climb and no scan, a constant for each page (an index insert, a frame copied or zeroed, a frame moved). `Ok(false)`:
    /// the budget ended, nothing was changed, and the caller ends its section, opens it again by the VMO's `VmoRef` and calls again with the same `at` and the same arguments
    /// (`ksys`'s `vmo_write`). A call that finds the family's shape moved since its last slice throws the plan away and begins again (`PlanAt`); after two restarts plan and
    /// apply are one hold (the family's nodes bound it: OD418's backstop). **All or nothing, and the write happens at the apply**: its effect is what an unsliced write at that
    /// moment would have done (V2). `Ok(true)`: written.
    #[allow(clippy::arithmetic_side_effects)]
    // INVARIANT: the range is checked first (`write_range`), against the VMO's size, and is not empty, so end - 1 does not underflow
    pub fn write_step<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        jobs: &mut dyn JobsAt,
        id: u64,
        offset: u64,
        data: &[u8],
        at: &mut PlanAt,
    ) -> Result<bool, VmoError> {
        // (STR3: only a stream write makes pages past the end of a file a pager made, in the section that moves the length (`write_step_any`): a write by handle is bounded by the end as
        // it is now, in this section, so a cut that came since the call's own check cannot be followed by a page past the new end)
        if let Some(end) = self.vmo(id).filter(|v| v.has_pager()).map(Vmo::file_end) {
            if offset.saturating_add(data.len() as u64) > end.saturating_mul(PAGE_SIZE) {
                return Err(VmoError::OutOfRange);
            }
        }
        self.write_step_any(mm, jobs, id, offset, data, at)
    }

    /// `write_step` with no bound at the end of a file a pager made: the stream write's own (`file_write_step`) and the zeroing it does.
    #[allow(clippy::arithmetic_side_effects)]
    // INVARIANT: as `write_step`
    pub(crate) fn write_step_any<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        jobs: &mut dyn JobsAt,
        id: u64,
        offset: u64,
        data: &[u8],
        at: &mut PlanAt,
    ) -> Result<bool, VmoError> {
        let Some((first, end)) = self.write_range(id, offset, data.len())? else {
            return Ok(true);
        };
        if !self.plan_range(id, (first, end), PlanFor::Write, at)? {
            return Ok(false);
        }
        // (STR4: in the section that applies the plan, a write through a File of a trapped VMO finds every page it dirties dirty or granted: the server's grant is spent by the write, and a
        // revoke cannot come between this look and the marks below)
        if at.trap && self.trap_wants(id, (first, end)) {
            return Err(VmoError::NeedPager);
        }
        self.write_apply(mm, jobs, id, first, at)?;
        self.write_copy(mm, id, offset, data);
        // (T317: the pages of a pager's VMO that were written are dirty, whether or not a mapping exists)
        self.mark_written(id, offset, data.len() as u64);
        Ok(true)
    }

    /// The checks of a write: the VMO is there, not device memory, not read-only, and the range is inside it. The pages `first .. end` it touches; `None`: nothing to write. A
    /// frame of its own (KT13).
    #[allow(clippy::arithmetic_side_effects)]
    // INVARIANT: as `write_step`: the range is checked with checked_add against the VMO's size before any sum
    #[inline(never)]
    fn write_range(
        &self,
        id: u64,
        offset: u64,
        len: usize,
    ) -> Result<Option<(u64, u64)>, VmoError> {
        let vmo = self.vmo(id).ok_or(VmoError::Gone)?;
        if vmo.kind == VmoKind::Device {
            return Err(VmoError::Device);
        }
        if vmo.read_only {
            return Err(VmoError::ReadOnly);
        }
        Self::sealed_by(vmo, abi::vmo_seals::WRITE)?;
        let end = offset.checked_add(len as u64).ok_or(VmoError::OutOfRange)?;
        if end > vmo.pages * PAGE_SIZE {
            return Err(VmoError::OutOfRange);
        }
        if len == 0 {
            return Ok(None);
        }
        Ok(Some((offset / PAGE_SIZE, (end - 1) / PAGE_SIZE + 1)))
    }

    /// The bytes into the frames the apply made sure the VMO holds. A frame of its own (KT13).
    #[allow(
        clippy::arithmetic_side_effects,
        clippy::expect_used,
        clippy::indexing_slicing
    )]
    // INVARIANT: the range was checked by `write_range` and every page of it holds a frame after the apply; `done < len` bounds every slice
    #[inline(never)]
    fn write_copy<M: PhysMem>(&mut self, mm: &mut Mm<M>, id: u64, offset: u64, data: &[u8]) {
        let vmo = self.vmo(id).expect("exists");
        let mut done = 0;
        while done < data.len() {
            let at = offset + done as u64;
            let (page, inner) = (at / PAGE_SIZE, at % PAGE_SIZE);
            let n = ((PAGE_SIZE - inner) as usize).min(data.len() - done);
            let pfn = vmo.committed.get(page).expect("committed above");
            mm.mem
                .write_bytes((pfn << 12) + inner, &data[done..done + n]);
            done += n;
        }
    }

    /// The apply of a write's plan, in the section where the plan ended: all or nothing (T307 B, V2): a refused write leaves the VMO, the frames and the ledger exactly as they
    /// were. The plan (`plan_range`, which changed nothing but a posted pager need) said for each page: a page the VMO owns is done; a RESERVE page nobody committed is
    /// `NotCommitted` and a page nobody has in a family with a pager is `NeedPager` (those two end the plan); an inherited frame nobody else sees is a takeover; every other page
    /// needs a new frame. The steps, in an order in which only the undoable ones can fail:
    ///
    /// 1. The facts the shape does not cover are looked at again, each in a constant (`plan_recheck`): in a debug build, the plan against a fresh one (`plan_oracle`), and that
    ///    no takeover is planned beside a pending copy (the shape covers it: a copy is logged only with a change of an index, which moves the shape and ends the plan).
    /// 2. The new frames (a zeroed page, or a copy of the inherited one), each recorded; a refusal (the frames, the index's memory, the job's kernel bytes for a leaf, or a walk's
    ///    fence) gives back exactly what this call made (`write_undo`).
    /// 3. A hole for each takeover whose leaf is not there yet (the leaf's memory and charge, undone the same way), so that step 4 needs nothing.
    /// 4. The takeovers, which cannot fail now: a takeover moves a frame and its charge, and freeing it would lose the family's data, so it comes after everything that could
    ///    fail. (Step 2 logs only this VMO's own other pages, so a takeover's frame has no stale translation outside this VMO: the condition is the one-page touch's empty log,
    ///    taken at the plan.)
    #[inline(never)]
    fn write_apply<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        jobs: &mut dyn JobsAt,
        id: u64,
        first: u64,
        at: &mut PlanAt,
    ) -> Result<(), VmoError> {
        self.plan_recheck(id, first, PlanFor::Write, at);
        self.write_held_off(id, first, &at.pages)?;
        self.write_make(mm, jobs, id, first, (&at.pages, at.actor()))?;
        // (4) the takeovers: the leaf is there, so the index needs no memory and no charge, and nothing touched the node or its other children since the plan
        for (page, p) in (first..).zip(at.pages.iter()) {
            let Planned::Take {
                node,
                page: op,
                pfn,
            } = *p
            else {
                continue;
            };
            if !self.take_over_from(jobs, (id, page), pfn, (node, op)) {
                // (not reached, as above; a copy would keep the write correct, and its failure is reported as any other)
                debug_assert!(false, "a planned takeover failed after its leaf was made");
                self.plan_make(mm, jobs, id, page, Some(Hit::Frame(pfn, false)))
                    .map_err(Self::fault_error)?;
            }
        }
        Ok(())
    }

    /// VID5: a write is held off while a shallow SNAPSHOT's copies are owed (the source's own pages are the ones to copy, and a frame staged in the child holds nothing yet):
    /// `Busy` and the need posted, nothing changed. Not in the shape (the mark is the fence's), so the apply looks at it, each page in a constant. A frame of its own (KT13).
    #[inline(never)]
    fn write_held_off(&mut self, id: u64, first: u64, pages: &[Planned]) -> Result<(), VmoError> {
        let held = self.vmo(id).is_some_and(|v| {
            (first..).zip(pages.iter()).any(|(page, p)| {
                matches!(p, Planned::Own) && (Self::source_fenced(v) || Self::pending_page(v, page))
            })
        });
        if held {
            self.post_fence(id);
            return Err(VmoError::Busy);
        }
        Ok(())
    }

    /// Steps 2 and 3 of a write's apply: the new frames for the `Make` pages and the leaves for the `Take` pages, all undone on a refusal (`write_undo`). A frame of its own
    /// (KT13).
    #[inline(never)]
    fn write_make<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        jobs: &mut dyn JobsAt,
        id: u64,
        first: u64,
        (pages, actor): (&[Planned], Option<JobId>),
    ) -> Result<(), VmoError> {
        let (mut done, mut holes) = Self::write_rooms(pages)?;
        // (STR3: a file VMO a pager made was charged nothing for its size, and a page the pager supplies is charged as it comes: the page a write makes is charged now, and given
        // back by the undo as it goes with the VMO's other frames)
        let paid = self.file_pages_charge(jobs, id, pages, actor)?;
        let made = self.write_made(
            mm,
            jobs,
            (id, first),
            (pages, actor),
            (&mut done, &mut holes),
        );
        if made.is_err() {
            self.file_pages_credit(jobs, id, paid);
        }
        made
    }

    /// The frames and leaves of a write's apply and the writer's payment, all undone on a refusal (`write_undo`; the charge of the pages a file made is given back by the caller). A frame of its own (KT13).
    #[inline(never)]
    fn write_made<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        jobs: &mut dyn JobsAt,
        (id, first): (u64, u64),
        (pages, actor): (&[Planned], Option<JobId>),
        (done, holes): (&mut alloc::vec::Vec<(u64, bool)>, &mut alloc::vec::Vec<u64>),
    ) -> Result<(), VmoError> {
        // (2) the new frames, (3) a leaf for every takeover; the copy log as it was, for the undo
        let log = self.log_mark();
        let made = match self.write_fresh(mm, jobs, (id, first), pages, done) {
            Ok(()) => self.write_leaves(jobs, (id, first), pages, holes),
            Err(e) => Err(e),
        };
        // (STR5: the writer pays for the pages it dirties: the last step that can be refused, so that a refusal is undone with the frames this call made and the charge it took)
        let made = if made.is_ok() {
            self.write_pay(jobs, id, first, (pages, actor))
        } else {
            made
        };
        if made.is_err() {
            self.write_undo(mm, jobs, id, (done, holes), log);
        }
        made
    }

    /// The two vectors a write's apply fills (the frames it makes, the leaves it takes over), with their room reserved: `NoMemory` and nothing taken otherwise. A frame of its own (KT13).
    #[inline(never)]
    fn write_rooms(pages: &[Planned]) -> Result<Rooms, VmoError> {
        let fresh = pages
            .iter()
            .filter(|p| matches!(p, Planned::Make(_)))
            .count();
        let takes = pages
            .iter()
            .filter(|p| matches!(p, Planned::Take { .. }))
            .count();
        let mut done: alloc::vec::Vec<(u64, bool)> = alloc::vec::Vec::new();
        done.try_reserve_exact(fresh)
            .map_err(|_| VmoError::NoMemory)?;
        let mut holes: alloc::vec::Vec<u64> = alloc::vec::Vec::new();
        holes
            .try_reserve_exact(takes)
            .map_err(|_| VmoError::NoMemory)?;
        Ok((done, holes))
    }

    /// The writer's payment for the pages of a write (`pay_core`). A frame of its own (KT13).
    #[inline(never)]
    fn write_pay(
        &mut self,
        jobs: &mut dyn JobsAt,
        id: u64,
        first: u64,
        (pages, actor): (&[Planned], Option<JobId>),
    ) -> Result<(), VmoError> {
        self.pay_core(jobs, id, first, (Some(pages), pages.len(), actor))
    }

    /// STR3: the pages a write makes in a file VMO a pager made are charged to its job before they are made (`Quota` or `NoMemory`, nothing changed), and counted in the VMO's
    /// `charge` as the pages a pager supplies are, so that they go back as the frames go. Returns what was charged (0 for any other VMO). A frame of its own (KT13).
    #[inline(never)]
    fn file_pages_charge(
        &mut self,
        jobs: &mut dyn JobsAt,
        id: u64,
        pages: &[Planned],
        actor: Option<JobId>,
    ) -> Result<(u64, JobId), VmoError> {
        let Some(v) = self.vmo(id) else {
            return Err(VmoError::Gone);
        };
        if !v.has_pager() {
            return Ok((0, v.job));
        }
        // (STR5: the pages a write grows are the writer's to pay for, `charge(writer, 1)` for each: the server's job is not asked for what a client wrote)
        let job = v.writer(actor).unwrap_or(v.job);
        let fresh = pages
            .iter()
            .filter(|p| matches!(p, Planned::Make(hit) if !matches!(hit, Some(Hit::Frame(..) | Hit::Swapped))))
            .count() as u64;
        if fresh == 0 {
            return Ok((0, job));
        }
        // (STR6: a refusal at a job's limit is noted, for the `a2` of a stream write refused at it: `Jobs::take_refusal`)
        jobs.ledger()
            .charge_pages_lvl(job, fresh)
            .map_err(Self::refusal)?;
        if let Some(mut v) = Self::vmo_in(&mut self.slots, id) {
            v.charge = v.charge.saturating_add(fresh);
        }
        Ok((fresh, job))
    }

    /// Give back what `file_pages_charge` charged, for a write that was undone.
    #[inline(never)]
    fn file_pages_credit(&mut self, jobs: &mut dyn JobsAt, id: u64, (paid, job): (u64, JobId)) {
        if paid == 0 {
            return;
        }
        if let Some(mut v) = Self::vmo_in(&mut self.slots, id) {
            v.charge = v.charge.saturating_sub(paid);
            jobs.ledger().credit(job, Resource::Pages, paid);
        }
    }

    /// Step 2 of a write's apply: a new frame for each `Make` page, each recorded in `done` (the page, and whether it was a hole) for the undo. A frame of its own (KT13).
    #[inline(never)]
    fn write_fresh<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        jobs: &mut dyn JobsAt,
        (id, first): (u64, u64),
        pages: &[Planned],
        done: &mut alloc::vec::Vec<(u64, bool)>,
    ) -> Result<(), VmoError> {
        for (page, p) in (first..).zip(pages.iter()) {
            let Planned::Make(hit) = *p else { continue };
            let was_hole = self
                .vmo(id)
                .is_some_and(|v| v.committed.entry(page) == Entry::Hole);
            self.plan_make(mm, jobs, id, page, hit)
                .map_err(Self::fault_error)?;
            done.push((page, was_hole));
        }
        Ok(())
    }

    /// Step 3 of a write's apply: a hole for each `Take` page whose leaf is not there yet, each recorded in `holes` for the undo. A frame of its own (KT13).
    #[inline(never)]
    fn write_leaves(
        &mut self,
        jobs: &mut dyn JobsAt,
        (id, first): (u64, u64),
        pages: &[Planned],
        holes: &mut alloc::vec::Vec<u64>,
    ) -> Result<(), VmoError> {
        for (page, p) in (first..).zip(pages.iter()) {
            if matches!(p, Planned::Take { .. }) && self.write_leaf(jobs, id, page)? {
                holes.push(page);
            }
        }
        Ok(())
    }

    /// Step 3 of a write's apply for `page` of VMO `id`: a hole, when the leaf that will hold the page is not there yet (`true`: one was made, for the undo). A frame of its
    /// own (KT13).
    #[inline(never)]
    fn write_leaf(&mut self, jobs: &mut dyn JobsAt, id: u64, page: u64) -> Result<bool, VmoError> {
        let mut v = Self::vmo_in(&mut self.slots, id).ok_or(VmoError::Gone)?;
        if v.committed.has_leaf(page) {
            return Ok(false);
        }
        v.put(jobs, page, None).map_err(VmoError::from_status)?;
        Ok(true)
    }

    /// The fault a refusal of the writer's payment ends in (`pay_core`): the job's limit, or no memory for the record.
    fn fault_error_of(e: VmoError) -> FaultError {
        match e {
            VmoError::Quota => FaultError::Quota,
            _ => FaultError::NoMemory,
        }
    }

    /// The status of a fault the apply of a plan met: what a write or commit answers (`Fenced` is `Busy`, the SNAPSHOT or supply fence: the caller waits and calls again).
    fn fault_error(e: FaultError) -> VmoError {
        match e {
            FaultError::Quota => VmoError::Quota,
            FaultError::NeedPager(_) => VmoError::NeedPager,
            FaultError::Fenced => VmoError::Busy,
            _ => VmoError::NoMemory,
        }
    }

    /// A new frame of its own for `page` of VMO `id`, as the plan decided (`hit`: what the family showed there): a copy of the frame it showed, or zeros. The apply's only way to
    /// make a page: the fence a walk puts up (`fenced`, not covered by the shape) is looked at here, and nothing is climbed. A frame of its own (KT13).
    #[inline(never)]
    fn plan_make<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        jobs: &mut dyn JobsAt,
        id: u64,
        page: u64,
        hit: Option<Hit>,
    ) -> Result<Pfn, FaultError> {
        if self.fenced(id, page, true) {
            self.post_fence(id);
            return Err(FaultError::Fenced);
        }
        let inherits = self.vmo(id).ok_or(FaultError::VmoGone)?.parent.is_some();
        self.page_make(mm, jobs, id, page, hit, inherits)
            .map(|(pfn, _)| pfn)
    }

    /// Plan pages `first .. end` of VMO `id` (VID4, the plan/apply split): from where `at` left off if the family's shape is as the last slice left it, else from the first
    /// page, **a slice at a time**, each page one climb (and, for an inherited frame, the scan of the hidden node's children) in the budget of the section, and `Ok(false)`
    /// when the budget ended. Changes nothing but a posted pager need. An error ends the plan (`NeedPager`, `NotCommitted`, `Gone`). A frame of its own (KT13).
    #[allow(clippy::arithmetic_side_effects)]
    // INVARIANT: first <= end, and both are page numbers of one VMO, which is below the user limit
    #[inline(never)]
    fn plan_range(
        &mut self,
        id: u64,
        (first, end): (u64, u64),
        kind: PlanFor,
        at: &mut PlanAt,
    ) -> Result<bool, VmoError> {
        at.sync(self.slots.shape);
        let want = (end - first) as usize;
        if at.pages.capacity() < want {
            at.pages
                .try_reserve_exact(want - at.pages.len())
                .map_err(|_| VmoError::NoMemory)?;
        }
        let may_take = !self.copies_pending();
        let mut left = if at.holds() {
            self.slots.len().saturating_add(1)
        } else {
            crate::mapwalk::WALK_BUDGET as usize
        };
        while at.pages.len() < want {
            let page = first + at.pages.len() as u64;
            let end_page = first + want as u64;
            let planned = self.plan_page_run(
                id,
                (page, end_page),
                (kind, may_take),
                (&mut at.rs, &mut left),
            )?;
            let Some(p) = planned else {
                at.shape = self.slots.shape;
                return Ok(false);
            };
            at.pages.push(p);
            // (the next page's climb is its own; the restarts are the plan's)
            at.rs = Resume {
                restarts: at.rs.restarts,
                ..Resume::NEW
            };
        }
        at.shape = self.slots.shape;
        Ok(true)
    }

    /// A page an ancestor holds a frame for: a takeover when the hidden node's only reader may take it (the scan of its children, a slice at a time), else a copy of the frame.
    /// `None`: the scan ended its slice. A frame of its own (KT13).
    #[inline(never)]
    fn plan_inherited(
        &self,
        id: u64,
        page: u64,
        (found, pfn): (&ChainStep, Pfn),
        may_take: bool,
        rs: &mut Resume,
        left: &mut usize,
    ) -> Option<Planned> {
        if may_take {
            match self.takeover_scan(id, page, rs, left) {
                Takeover::Source(node, op) => {
                    return Some(Planned::Take {
                        node,
                        page: op,
                        pfn,
                    })
                }
                Takeover::No => {}
                // (the scan ended its slice: the climb that came before it waits with it, and the shape says whether both still hold)
                Takeover::More => {
                    if let ChainStep::Found { node, page, .. } = *found {
                        rs.found = Some((node, page, pfn));
                    }
                    return None;
                }
            }
        }
        Some(Planned::Make(Some(Hit::Frame(pfn, false))))
    }

    /// `plan_page` for the page `page` of a call over `page .. end`: a page that needs a pager posts the need of the **run** it starts (`extend_need_run`). A frame of its own
    /// (KT13).
    #[inline(never)]
    fn plan_page_run(
        &mut self,
        id: u64,
        (page, end): (u64, u64),
        (kind, may_take): (PlanFor, bool),
        (rs, left): (&mut Resume, &mut usize),
    ) -> Result<Option<Planned>, VmoError> {
        let planned = self.plan_page(id, page, (kind, may_take), rs, left);
        if matches!(planned, Err(VmoError::NeedPager)) {
            self.extend_need_run(id, (page, end), left);
        }
        planned
    }

    /// NR1: a call over the pages `page .. end` of VMO `id` met the absent page `page` of a pager's VMO, and its need is posted: make the need the **run** of absent pages
    /// from there that the same pager owes, as far as the call's range goes (and `MAX_PAGER_RANGE_PAGES`), so the pager is asked for them in one request and the call is
    /// made again once. Each page after the first is one climb in the call's slice (`left`); the run ends at the first page that is present, is out on swap or is another
    /// pager's, or when the slice ends. Changes nothing but the posted need's `pages`. A frame of its own (KT13).
    #[allow(clippy::arithmetic_side_effects)]
    // INVARIANT: page < end, both are page numbers of one VMO (below the user limit), and the run is at most `MAX_PAGER_RANGE_PAGES`
    #[inline(never)]
    fn extend_need_run(&mut self, id: u64, (page, end): (u64, u64), left: &mut usize) {
        let Some(posted) = self
            .need
            .filter(|n| n.pages == 1 && n.kind() == NeedKind::Page)
        else {
            return;
        };
        let mut run = 1u64;
        let mut rs = Resume::NEW;
        while page + run < end && run < abi::limits::MAX_PAGER_RANGE_PAGES {
            let Ok(Some(found)) = self.climb_page(id, page + run, &mut rs, left) else {
                break;
            };
            // (a page the same pager owes, in the same node, the next page of it: Entry::None with the pager's node; a swapped page, a frame or a hole ends the run)
            match self.need_of(&found) {
                Some(n)
                    if n.pager == posted.pager
                        && n.vmo == posted.vmo
                        && n.page == posted.page + run => {}
                _ => break,
            }
            run += 1;
            rs = Resume::NEW;
        }
        if run > 1 {
            // (the posted need is still the first page's: nothing above posted another)
            if let Some(n) = self
                .need
                .as_mut()
                .filter(|n| n.page == posted.page && n.vmo == posted.vmo)
            {
                n.pages = u32::try_from(run).unwrap_or(u32::MAX);
            }
        }
    }

    /// What the plan decides for a page by what the climb found (`plan_page`). A frame of its own (KT13).
    #[inline(never)]
    fn plan_hit(
        &mut self,
        id: u64,
        page: u64,
        (kind, may_take, reserve): (PlanFor, bool, bool),
        found: &ChainStep,
        rs: &mut Resume,
        left: &mut usize,
    ) -> Result<Option<Planned>, VmoError> {
        let hit = Self::hit_of(found);
        // (STR3: a page at or past the end of a file is no page of the pager's. A write makes a zero page of its own, or keeps one it owns (the pages a stream write adds are the
        // kernel's zeros, and the pager is not asked for them); a read or a commit is refused)
        if self.found_past_end(found, (false, 0)) {
            return match (kind, hit) {
                (PlanFor::Write, Some(Hit::Frame(_, true))) => Ok(Some(Planned::Own)),
                (PlanFor::Write, _) => Ok(Some(Planned::Make(None))),
                _ => Err(VmoError::OutOfRange),
            };
        }
        match hit {
            Some(Hit::Frame(_, true)) => Ok(Some(Planned::Own)),
            Some(Hit::Frame(pfn, false)) => {
                Ok(self.plan_inherited(id, page, (found, pfn), may_take, rs, left))
            }
            // (T324) out on swap: the slot is the page's only copy (a RESERVE VMO's page that is out on swap was committed): the swap pager is asked
            Some(Hit::Swapped) => {
                self.post_swap_need_for(found);
                Err(VmoError::NeedPager)
            }
            // (OD192 point 3) a RESERVE page nobody committed is not there to be written
            _ if reserve && kind == PlanFor::Write => Err(VmoError::NotCommitted),
            // (MM9) a page nobody has, in a family with a pager: asked for, not zero
            None => {
                if self.post_need_for(found).is_some() {
                    return Err(VmoError::NeedPager);
                }
                Ok(Some(Planned::Make(None)))
            }
            Some(Hit::Zero) => Ok(Some(Planned::Make(hit))),
        }
    }

    /// What the plan decides for `page` of VMO `id` (`plan_range`): `None` when the slice ended (`rs` holds the climb, or the scan and the climb before it). A frame of its own
    /// (KT13).
    #[inline(never)]
    fn plan_page(
        &mut self,
        id: u64,
        page: u64,
        (kind, may_take): (PlanFor, bool),
        rs: &mut Resume,
        left: &mut usize,
    ) -> Result<Option<Planned>, VmoError> {
        let reserve = self.vmo(id).ok_or(VmoError::Gone)?.reserve;
        // (a commit leaves a page that holds a frame of its own alone, and for a stack's growth a page out on swap that is its own)
        if let PlanFor::Commit { skip_swapped } = kind {
            let held = self.vmo(id).is_some_and(|v| {
                v.committed.contains(page)
                    || (skip_swapped && matches!(v.committed.entry(page), Entry::Swap(_)))
            });
            if held {
                return Ok(Some(Planned::Own));
            }
        }
        let found = match self.found_of(id, page, rs, left) {
            Ok(Some(f)) => f,
            Ok(None) => return Ok(None),
            Err(_) => return Err(VmoError::Gone),
        };
        self.plan_hit(id, page, (kind, may_take, reserve), &found, rs, left)
    }

    /// The oracle of a step's plan (a debug build only): a plan made in slices whose shape did not move is the plan one hold makes now; a plan that is not this step's, or whose
    /// shape moved, is a bug (the plan's last slice ended in this section). The units the fresh plan counts are not counted (`HOLD_UNITS`). A frame of its own (KT13).
    #[cfg(debug_assertions)]
    #[inline(never)]
    fn plan_oracle_step(&self, id: u64, out_len: usize, plan: &StepPlan) {
        let units = HOLD_UNITS.load(core::sync::atomic::Ordering::Relaxed);
        let mut fresh = StepPlan::one_hold();
        let r = self.range_plan(id, out_len, &mut fresh);
        HOLD_UNITS.store(units, core::sync::atomic::Ordering::Relaxed);
        debug_assert!(
            r == Ok(true)
                && plan.complete
                && plan.shape == self.slots.shape
                && fresh.shown == plan.shown
                && fresh.anc == plan.anc,
            "a step's plan differs from a fresh one: a change to the family was not counted by its shape"
        );
    }

    #[cfg(not(debug_assertions))]
    fn plan_oracle_step(&self, _: u64, _: usize, _: &StepPlan) {}

    /// What the apply checks of a plan in a debug build: that no takeover is planned while a copy is pending (the shape covers it: see below), and the plan itself against a
    /// fresh plan made in one hold (`plan_oracle`). A frame of its own (KT13).
    #[inline(never)]
    fn plan_recheck(&mut self, id: u64, first: u64, kind: PlanFor, at: &mut PlanAt) {
        // (a takeover is planned only while no copy is logged or being synced; a copy is logged only by an insert into a family's index, which moves the shape and so
        // throws the plan away: a planned takeover with a copy pending is a bug, no mover reaches it, `plan_apply.rs`)
        debug_assert!(
            !self.copies_pending() || !at.pages.iter().any(|p| matches!(p, Planned::Take { .. })),
            "a takeover was planned and a copy is pending: a change was not counted by the shape"
        );
        self.plan_oracle(id, first, kind, at);
    }

    /// The oracle of the plan (a debug build only): a plan made in slices, whose shape did not move, is the plan one hold makes now, page by page (a planned takeover and a copy
    /// of the frame it would move are the same here: whether a takeover is allowed is not the shape's). Allocates nothing (a fresh plan would, and a test that makes the
    /// N-th allocation fail would meet the oracle's). The units the fresh climbs count are not counted (`HOLD_UNITS`).
    #[cfg(debug_assertions)]
    #[allow(clippy::arithmetic_side_effects)]
    // INVARIANT: the plan has a page for each page of the range, which is not empty
    #[inline(never)]
    fn plan_oracle(&mut self, id: u64, first: u64, kind: PlanFor, at: &PlanAt) {
        let units = HOLD_UNITS.load(core::sync::atomic::Ordering::Relaxed);
        let need = self.need;
        let may_take = !self.copies_pending();
        let same = |p: Planned| match p {
            Planned::Take { pfn, .. } => Planned::Make(Some(Hit::Frame(pfn, false))),
            other => other,
        };
        let mut agree = true;
        for (page, p) in (first..).zip(at.pages.iter()) {
            let mut rs = Resume::one_hold();
            let fresh = self.plan_page(id, page, (kind, may_take), &mut rs, &mut 0);
            agree &= matches!(fresh, Ok(Some(f)) if same(f) == same(*p));
        }
        HOLD_UNITS.store(units, core::sync::atomic::Ordering::Relaxed);
        self.need = need;
        debug_assert!(
            agree,
            "a plan whose shape did not move differs from a fresh one: a change to the family was not counted by its shape"
        );
    }

    #[cfg(not(debug_assertions))]
    fn plan_oracle(&mut self, _: u64, _: u64, _: PlanFor, _: &PlanAt) {}

    /// The bytes `offset .. offset + len` of VMO `id` were written (a `vmo_write`): the pages of a pager's VMO they touch are dirty. A frame of its
    /// own (KT13).
    #[allow(clippy::arithmetic_side_effects)]
    // INVARIANT: `write_range` checked offset + len against the VMO's size, and len is not 0 when a page is marked
    #[inline(never)]
    fn mark_written(&mut self, id: u64, offset: u64, len: u64) {
        if len == 0 {
            return;
        }
        let pager = self.vmo(id).is_some_and(|v| v.pager.is_some());
        for page in offset / PAGE_SIZE..=(offset + len - 1) / PAGE_SIZE {
            if pager {
                self.mark_dirty(id, page);
            } else {
                // (T324: a write to a page that is on its way to swap ends the transit: the copy written out is stale. The page is resident and the
                // swap-out sweep's again, as `swap_cancel` says)
                let ended = Self::vmo_in(&mut self.slots, id)
                    .is_some_and(|mut v| v.committed.cancel_transit(page));
                if ended {
                    self.set_bit(F_SWAP_DUE, true);
                }
            }
        }
    }

    /// Read bytes out of a VMO (uncommitted pages read as zeros and stay uncommitted). **In one hold**, whatever the chain (the host tests', and the kernel's own
    /// reads); `vmo_read` slices (`read_step`).
    pub fn read<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        id: u64,
        offset: u64,
        out: &mut [u8],
    ) -> Result<(), VmoError> {
        let mut at = ReadAt::one_hold();
        while !self.read_step(mm, id, offset, out, &mut at)? {}
        Ok(())
    }

    /// One slice of a read (VID4, OD418 (3), KW1): the pages from where `at` left off, **at most `WALK_BUDGET` links of the chains in all** in this hold, and then `Ok(false)`: the
    /// caller ends its section, opens it again by the VMO's `VmoRef` and calls again with the same `at` (`ksys`'s `vmo_read`). Each page's climb is one `chain_find` whose
    /// answer is used at once: the bytes of the frame (or zeros), the pager's need, the swap need, and the use of the page that tells the reclaim sweep (`touch_at`, T321: no
    /// second climb). A climb the family's changes made start again twice finishes in one hold (`Resume`). **A read of a deep chain is not one atomic look at its pages**:
    /// a write that lands between two slices is seen by the pages after it (a single hold sees them all). `Ok(true)`: every page is read. `NeedPager`: a page nobody has, in a
    /// family with a pager, or out on swap, was posted, and the bytes of the pages before it were copied (the caller drops them).
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
    // INVARIANT: offset + len was checked with checked_add against the VMO's size (a VMO is at most the user half, so the product is small); `done < len` bounds every slice
    pub fn read_step<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        id: u64,
        offset: u64,
        out: &mut [u8],
        at: &mut ReadAt,
    ) -> Result<bool, VmoError> {
        let len = out.len();
        self.read_step_into(mm, id, offset, len, out, at)
    }

    /// [`Vmos::read_step`] for `len` bytes into any [`ReadDest`].
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: as `read_step`
    pub fn read_step_into<M: PhysMem, D: ReadDest + ?Sized>(
        &mut self,
        mm: &mut Mm<M>,
        id: u64,
        offset: u64,
        len: usize,
        out: &mut D,
        at: &mut ReadAt,
    ) -> Result<bool, VmoError> {
        let vmo = self.vmo(id).ok_or(VmoError::Gone)?;
        if vmo.kind == VmoKind::Device {
            return Err(VmoError::Device);
        }
        let end = offset.checked_add(len as u64).ok_or(VmoError::OutOfRange)?;
        if end > vmo.pages * PAGE_SIZE {
            return Err(VmoError::OutOfRange);
        }
        // (T321: a page that was read is a page the reclaim sweep leaves its second chance)
        let touches = vmo.pager.is_some() || vmo.parent.is_some();
        let mut left = if at.rs.holds() {
            self.slots.len().saturating_add(1)
        } else {
            crate::mapwalk::WALK_BUDGET as usize
        };
        while at.done < len {
            let byte = offset + at.done as u64;
            let (page, inner) = (byte / PAGE_SIZE, (byte % PAGE_SIZE) as usize);
            let n = (PAGE_SIZE as usize - inner).min(len - at.done);
            let read = self.read_page(
                mm,
                (id, page, inner as u64),
                (out, n),
                (at, &mut left),
                touches,
            );
            if read == Err(VmoError::NeedPager) {
                let last = (end - 1) / PAGE_SIZE + 1;
                self.extend_need_run(id, (page, last), &mut left);
            }
            if !read? {
                return Ok(false);
            }
            at.done += n;
            if !at.one {
                // (each page's climb has its own restarts, VID4: a read whose first page was started over twice is not in one hold for every page after it; a page that
                // finished in one hold ends the slice, so that the next begins with a section of its own)
                let held = at.rs.holds();
                at.rs = Resume::NEW;
                if held && at.done < len {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    /// The climb for `page` of VMO `id` as a sliced read makes it: the answer, or `None` when the slice ended. A frame of its own (KT13).
    #[inline(never)]
    fn climb_page(
        &self,
        id: u64,
        page: u64,
        rs: &mut Resume,
        left: &mut usize,
    ) -> Result<Option<ChainStep>, VmoError> {
        let start = self.chain_start(id, page, None).ok_or(VmoError::Gone)?;
        Ok(self.climb_within(&start, ChainGoal::Entry, rs, left))
    }

    /// One page of `read_step`: the bytes `dest` (from `inner` in page `page` of VMO `id`) as the climb finds them, with what the page needs said (a pager's need, a swap
    /// need: `NeedPager`). `false`: the climb spent its slice (`at.rs` has the cursor). A frame of its own (KT13).
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: the caller bounded the range by the VMO's size
    #[inline(never)]
    fn read_page<M: PhysMem, D: ReadDest + ?Sized>(
        &mut self,
        mm: &mut Mm<M>,
        (id, page, inner): (u64, u64, u64),
        (dest, n): (&mut D, usize),
        (at, left): (&mut ReadAt, &mut usize),
        touches: bool,
    ) -> Result<bool, VmoError> {
        let Some(found) = self.climb_page(id, page, &mut at.rs, left)? else {
            return Ok(false);
        };
        // (VID5: a frame staged for a shallow SNAPSHOT's copy holds nothing until the fence's end: the read is held off as a fault on it is)
        if let ChainStep::Found {
            node,
            page: held,
            entry: Entry::Frame(_),
            ..
        } = found
        {
            if self.vmo(node).is_some_and(|v| Self::pending_page(v, held)) {
                self.post_fence(node);
                return Err(VmoError::Busy);
            }
        }
        // (STR3: a read at or past the end of a file is refused, and asks nothing)
        if self.found_past_end(&found, (false, 0)) {
            return Err(VmoError::OutOfRange);
        }
        // (MM9) a page of a pager's VMO that nobody has supplied is asked for, not read as zeros; (T324) out on swap: the page is asked of the swap pager (the need
        // names the area), and it is not zeros: the caller waits as for a pager's page
        match Self::hit_of(&found) {
            Some(Hit::Swapped) => {
                self.post_swap_need_for(&found);
                return Err(VmoError::NeedPager);
            }
            None if self.post_need_for(&found).is_some() => return Err(VmoError::NeedPager),
            _ => {}
        }
        match found {
            ChainStep::Found {
                node,
                page: held,
                entry: Entry::Frame(pfn),
                ..
            } => {
                dest.put_frame(&mm.mem, at.done, (pfn << 12) + inner, n);
                if touches {
                    self.touch_at(node, held);
                }
            }
            _ => dest.put_zero(at.done, n),
        }
        Ok(true)
    }

    /// Undo a refused write: the new frames back (a page that was a hole is one again, in the leaf it never left, so this needs no memory),
    /// the holes made for takeovers cleared, with the leaves they made and their charge, and the copy log as it was (`log`: the logger's run's length and
    /// newest entry, which a copy may have extended): no translation changed, so nothing is owed. A frame of its own (KT13).
    #[inline(never)]
    fn write_undo<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        jobs: &mut dyn JobsAt,
        id: u64,
        (done, holes): (&[(u64, bool)], &[u64]),
        log: LogMark,
    ) {
        self.log_unwind(log);
        let Some(mut vmo) = Self::vmo_in(&mut self.slots, id) else {
            return;
        };
        for &(p, was_hole) in done.iter().rev() {
            let pfn = if was_hole {
                vmo.committed.make_hole(p)
            } else {
                vmo.take_frame(jobs, p)
            };
            if let Some(pfn) = pfn {
                let _ = mm.db.dec(pfn);
            }
        }
        for &p in holes.iter().rev() {
            vmo.clear_page(jobs, p);
        }
    }

    /// Commit pages `first .. first + pages` of VMO `id` now: take the frames, so that nothing later is needed. An ordinary VMO was charged its whole size
    /// when it was made, so this only takes frames; in a RESERVE VMO it is the commit itself: the pages not committed yet are charged to the VMO's job
    /// (and the machine's commit) first, and a refusal is `Quota` (the job) or `NoMemory` (the machine). All or nothing: if the job's limit or the frames
    /// run out, everything this call committed is given back and the VMO and the ledger are exactly as before. Pages already committed are left as they
    /// are. Device memory is never committed this way. **In one hold** (the kernel's own commits); `vmo_commit` slices the plan (`commit_step`).
    pub fn commit<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        jobs: &mut dyn JobsAt,
        id: u64,
        first: u64,
        pages: u64,
    ) -> Result<(), VmoError> {
        self.commit_whole(mm, jobs, id, (first, pages), false)
    }

    /// `commit` for a grow-down stack's batch (KLIM4): a page out on swap is committed and charged already, and is left alone, where `vmo_commit` of it posts the
    /// need for the page (`NeedPager`, SYSCALLS "A page out on swap"): a batch that asked the pager for a page would end the process.
    pub fn commit_growth<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        jobs: &mut dyn JobsAt,
        id: u64,
        first: u64,
        pages: u64,
    ) -> Result<(), VmoError> {
        self.commit_whole(mm, jobs, id, (first, pages), true)
    }

    /// `commit` and `commit_growth` in one hold. A frame of its own (KT13).
    #[inline(never)]
    fn commit_whole<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        jobs: &mut dyn JobsAt,
        id: u64,
        range: (u64, u64),
        skip_swapped: bool,
    ) -> Result<(), VmoError> {
        let mut at = PlanAt::one_hold();
        if !self.commit_step(mm, jobs, id, range, skip_swapped, &mut at)? {
            debug_assert!(false, "a plan that holds ends in one slice");
            return Err(VmoError::NoMemory);
        }
        Ok(())
    }

    /// One section of a commit (VID4, the plan/apply split, as `write_step`): plan the pages a slice at a time, and when every page is planned apply the plan in the same section
    /// (`Ok(true)`), with no climb and no scan: at most one frame made or moved for each page. `Ok(false)`: the budget ended, nothing was changed; the caller ends its section,
    /// opens it again and calls again with the same `at` and arguments (`vmo_commit`). `skip_swapped`: `commit_growth`.
    pub fn commit_step<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        jobs: &mut dyn JobsAt,
        id: u64,
        (first, pages): (u64, u64),
        skip_swapped: bool,
        at: &mut PlanAt,
    ) -> Result<bool, VmoError> {
        let end = self.commit_checks(id, first, pages)?;
        let kind = PlanFor::Commit { skip_swapped };
        if !self.plan_range(id, (first, end), kind, at)? {
            return Ok(false);
        }
        self.plan_recheck(id, first, kind, at);
        self.commit_apply(mm, jobs, id, first, at)?;
        Ok(true)
    }

    /// One page of a commit's apply: `Some((page, was a hole))` when a frame was made for it, `None` when it was its own or taken over. A frame of its own (KT13).
    #[inline(never)]
    fn commit_page<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        jobs: &mut dyn JobsAt,
        id: u64,
        page: u64,
        p: Planned,
    ) -> Result<Option<(u64, bool)>, VmoError> {
        let hit = match p {
            Planned::Own => return Ok(None),
            Planned::Take {
                node,
                page: op,
                pfn,
            } => {
                if self.fenced(id, page, true) {
                    self.post_fence(id);
                    return Err(VmoError::Busy);
                }
                if self.take_over_from(jobs, (id, page), pfn, (node, op)) {
                    return Ok(None);
                }
                Some(Hit::Frame(pfn, false))
            }
            Planned::Make(hit) => hit,
        };
        let was_hole = self
            .vmo(id)
            .is_some_and(|v| matches!(v.committed.entry(page), Entry::Hole));
        match self.plan_make(mm, jobs, id, page, hit) {
            Ok(_) => Ok(Some((page, was_hole))),
            Err(e) => Err(Self::fault_error(e)),
        }
    }

    /// The apply of a commit's plan: the commit a RESERVE VMO's new pages are charged (the pages nobody shows a frame for, `paid`), the list for this call's commits (room
    /// for every page it would commit, allocated before the first frame is taken: KT9), and then the pages in order, a frame made (`done`, for the undo) or an inherited frame
    /// no other node sees taken over (a takeover takes no frame and is not undone: it only moves the frame to the VMO that is the one to see it, so a hidden node does not
    /// keep a frame nobody sees, or a page would hold more frames than its owners are charged for, OD192). A refusal gives back what this call made (a takeover already made stays, as before). Whether a takeover is allowed is read once, in `plan_recheck`, not for each page. A frame of its own (KT13).
    #[inline(never)]
    fn commit_apply<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        jobs: &mut dyn JobsAt,
        id: u64,
        first: u64,
        at: &PlanAt,
    ) -> Result<(), VmoError> {
        let (mut done, paid) = self.commit_plan(mm, jobs, id, &at.pages)?;
        for (page, p) in (first..).zip(at.pages.iter()) {
            match self.commit_page(mm, jobs, id, page, *p) {
                Ok(Some(made)) => done.push(made),
                Ok(None) => {}
                Err(e) => {
                    self.commit_undo(mm, jobs, id, done, paid);
                    return Err(e);
                }
            }
        }
        Ok(())
    }

    /// The checks of `commit`: the VMO is not the source of a supply under way (the call waits for the supply's walk, lending, and is made again: `held_refused`), not
    /// device memory, not read-only, and the range is inside it. The end of the range. A frame of its own (KT13).
    #[inline(never)]
    fn commit_checks(&mut self, id: u64, first: u64, pages: u64) -> Result<u64, VmoError> {
        if let Some(v) = self.vmo(id) {
            // (DSC4: a commit changes the VMO's pages, so it is a write; looked at before the wait for a supply, which the seal would end in a refusal)
            Self::sealed_by(v, abi::vmo_seals::WRITE)?;
        }
        if self.vmo(id).is_some_and(|v| {
            v.kind != VmoKind::Device && !v.read_only && v.holder.walk & WALK_SUPPLYING != 0
        }) {
            return Err(self.held_refused(id));
        }
        let vmo = self.vmo(id).ok_or(VmoError::Gone)?;
        if vmo.kind == VmoKind::Device {
            return Err(VmoError::Device);
        }
        if vmo.read_only {
            return Err(VmoError::ReadOnly);
        }
        let end = first.checked_add(pages).ok_or(VmoError::OutOfRange)?;
        if end > vmo.pages {
            return Err(VmoError::OutOfRange);
        }
        Ok(end)
    }

    /// The charge of a commit, from its plan: refuse at once what cannot fit (no frames taken and given back for nothing: the pages this call would take frames for against
    /// the free frames), the commit a RESERVE VMO's new pages are charged (made now: the pages nobody showed a frame for, `paid`), and the list for this call's commits (room
    /// for every page it would commit, allocated before the first frame is taken: KT9). A frame of its own (KT13).
    #[inline(never)]
    fn commit_plan<M: PhysMem>(
        &mut self,
        mm: &Mm<M>,
        jobs: &mut dyn JobsAt,
        id: u64,
        pages: &[Planned],
    ) -> Result<(alloc::vec::Vec<(u64, bool)>, u64), VmoError> {
        let vmo = self.vmo(id).ok_or(VmoError::Gone)?;
        let needed = pages.iter().filter(|p| **p != Planned::Own).count() as u64;
        if needed > mm.db.free_count() as u64 {
            return Err(VmoError::NoMemory);
        }
        // (a RESERVE VMO: the pages nobody shows a frame for are the ones committed now; one that is inherited is committed already)
        // (STR16: so is a page of a file a pager made that the kernel zero-fills: a page the VMO's job pays for as a zero-filled fault's is)
        let fresh = if vmo.reserve || vmo.has_pager() {
            pages
                .iter()
                .filter(|p| {
                    matches!(p, Planned::Make(hit)
                        if !matches!(hit, Some(Hit::Frame(..) | Hit::Swapped)))
                })
                .count() as u64
        } else {
            0
        };
        let job = vmo.job;
        let mut done: alloc::vec::Vec<(u64, bool)> = alloc::vec::Vec::new();
        done.try_reserve_exact(needed as usize)
            .map_err(|_| VmoError::NoMemory)?;
        if fresh > 0 {
            jobs.ledger()
                .charge(job, Resource::Pages, fresh)
                .map_err(Self::refusal)?;
            if let Some(mut v) = Self::vmo_in(&mut self.slots, id) {
                v.charge = v.charge.saturating_add(fresh);
            }
        }
        Ok((done, fresh))
    }

    /// Undo a failed `commit`'s commits: frames back, the commit it charged back.
    #[allow(clippy::expect_used)] // INVARIANT: `commit` looked the id up at the top, and nothing between frees a VMO
    #[inline(never)]
    fn commit_undo<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        jobs: &mut dyn JobsAt,
        id: u64,
        done: alloc::vec::Vec<(u64, bool)>,
        paid: u64,
    ) {
        let mut vmo = Self::vmo_in(&mut self.slots, id).expect("checked above");
        for (p, was_hole) in done {
            // (a page that was an explicit hole is one again, not the ancestor's page, in the leaf it never left, so this needs no memory: taking the
            // frame out first could free the leaf, and the hole would then need a new one)
            let pfn = if was_hole {
                vmo.committed.make_hole(p)
            } else {
                vmo.take_frame(jobs, p)
            };
            if let Some(pfn) = pfn {
                let _ = mm.db.dec(pfn);
            }
        }
        if paid > 0 {
            vmo.charge = vmo.charge.saturating_sub(paid);
            jobs.ledger().credit(vmo.job, Resource::Pages, paid);
        }
    }

    /// Are all pages `first .. first + pages` of VMO `id` committed? (Device memory counts as
    /// committed: it is fixed.) False for an unknown VMO or a range past its end.
    pub fn is_committed(&self, id: u64, first: u64, pages: u64) -> bool {
        let Some(vmo) = self.vmo(id) else {
            return false;
        };
        let Some(end) = first.checked_add(pages) else {
            return false;
        };
        if end > vmo.pages {
            return false;
        }
        // (an ordinary VMO is paid for whole: its every page can be touched, so it counts as committed; a RESERVE VMO's page is committed when a frame is
        // shown there, its own or inherited; a pager's, when it has been supplied)
        if vmo.kind == VmoKind::Device || !vmo.tracked() {
            return true;
        }
        if vmo.reserve && vmo.parent.is_some() {
            return (first..end)
                .all(|p| matches!(self.lookup_hit(id, p), Some(Hit::Frame(..) | Hit::Swapped)));
        }
        // (a page out on swap is committed: it is charged and its slot is its copy, T323)
        vmo.committed
            .count_frames_in(first, end)
            .saturating_add(vmo.committed.count_swapped_in(first, end))
            == pages
        // (leaves, not pages: a 2 GiB VMO costs what it holds)
    }

    /// May a process of a job that is neither the VMO's nor the mapper's own map pages `first .. first + pages` of VMO `id` (V1, OD234)? When they are
    /// all committed (a stranger's touch then never charges the VMO's job or fails on its quota), and whatever is committed for a **pager's** VMO: its
    /// pages are charged one by one as `pager_supply` delivers them to the pager's own job, and a touch of a missing page is a request to the pager,
    /// never a charge to the mapper (a page that does not come is the pager's failure, a PAGER exception). A **read-only child** needs no case of its
    /// own: it is not tracked (its charge is its record), so it counts as committed whatever its parent holds, and a touch of it maps its parent's page
    /// or the shared zero frame. False for an unknown VMO or a range past its end.
    pub fn stranger_may_map(&self, id: u64, first: u64, pages: u64) -> bool {
        let Some(vmo) = self.vmo(id) else {
            return false;
        };
        let in_range = first.checked_add(pages).is_some_and(|end| end <= vmo.pages);
        if in_range && vmo.pager.is_some() {
            return true;
        }
        self.is_committed(id, first, pages)
    }

    /// Was VMO `id` made as a child (`vmo_create_child`, `file_copy`, a clone of a region), and not merely hung under a hidden node as the source of a SNAPSHOT (STR21, the VMO topic's CHILD)?
    pub fn is_child(&self, id: u64) -> bool {
        self.vmo(id).is_some_and(|v| v.had_parent == Lineage::Child)
    }

    /// Is the VMO one whose pages a pager supplies (made by `create_pager_in`)?
    pub fn is_pager(&self, id: u64) -> bool {
        self.vmo(id).is_some_and(|v| v.pager.is_some())
    }

    /// The display name of VMO `id` (OF6; `None`: no such VMO). **For display only (NM1).**
    pub fn name(&self, id: u64) -> Option<crate::name::DisplayName> {
        self.vmo(id)
            .map(|v| v.name.as_deref().copied().unwrap_or_default())
    }

    /// Replace the display name of VMO `id` whole (OF6; `Ok(false)`: no such VMO). The empty name frees the VMO's name cell; a longer name is written in place in the cell
    /// the VMO has, or in one made now (`NoMemory`, and the old name stays: nothing is changed on a refusal). The cell is heap the VMO's record pays for
    /// (`job::VMO_RECORD_BYTES` has the room, held by `kcore/tests/record_bytes.rs`, which names every VMO it measures).
    pub fn set_name(
        &mut self,
        id: u64,
        name: crate::name::DisplayName,
    ) -> Result<bool, abi::status::Status> {
        let Some(mut v) = Self::vmo_in(&mut self.slots, id) else {
            return Ok(false);
        };
        if name.as_bytes().is_empty() {
            v.name = None;
        } else if let Some(cell) = v.name.as_deref_mut() {
            *cell = name;
        } else {
            v.name =
                Some(crate::fbox::FBox::try_new(name).map_err(|_| abi::status::Status::NoMemory)?);
        }
        Ok(true)
    }

    /// Is the VMO a RESERVE one (made with the flag: its pages are committed by `vmo_commit`)?
    pub fn is_reserve(&self, id: u64) -> bool {
        self.vmo(id).is_some_and(|v| v.reserve)
    }

    /// Is the VMO one whose charge follows the pages committed in it (a RESERVE VMO, or a pager's) and not its whole size?
    pub fn is_tracked(&self, id: u64) -> bool {
        self.vmo(id).is_some_and(|v| v.tracked())
    }

    /// The pages charged for VMO `id` now (see `Vmo::charge`).
    pub fn charge_of(&self, id: u64) -> Option<u64> {
        self.vmo(id).map(|v| v.charge)
    }

    /// The pages every live and dying ordinary VMO is charged (what the jobs' page usage must hold for them; DMA VMOs, whose frames are the charge, are
    /// counted by `dma_frames`): the audit's term for them (T294, T297).
    pub fn charged_pages(&self) -> u64 {
        self.slots
            .iter()
            .filter_map(|s| s.vmo.as_ref())
            .filter(|v| v.kind == VmoKind::Plain)
            .map(|v| v.charge.saturating_add(v.hidden_frames_paid.get()))
            .sum::<u64>()
            .saturating_add(
                self.slots
                    .iter()
                    .filter_map(|s| s.dying.as_ref())
                    .filter(|d| !d.dma())
                    .map(|d| d.charge)
                    .sum::<u64>(),
            )
    }

    /// Frames held by the pages of every live VMO, hidden nodes included (tests and audits): what the jobs' page usage must add up to.
    pub fn frames_held(&self) -> u64 {
        self.slots
            .iter()
            .filter_map(|s| s.vmo.as_ref())
            .filter(|v| v.kind == VmoKind::Plain)
            .map(|v| v.committed.len() as u64)
            .sum::<u64>()
            .saturating_add(
                // (not a dying DMA VMO's: its frames are in `dma.pages` until `drain_dying` frees them, J6 L1 counts them there)
                self.slots
                    .iter()
                    .filter_map(|s| s.dying.as_ref())
                    .filter(|d| !d.dma())
                    .map(|d| d.committed.len() as u64)
                    .sum::<u64>(),
            )
            .saturating_add(self.detached)
    }

    /// Leaves the index of VMO `id` is charged to its job as `KernelBytes` (`LEAF_BYTES` each) for, unless it is a device VMO (T249): the leaves it holds, and
    /// never fewer than the floor paid ahead (`Vmo::leaf_floor`).
    pub fn index_leaves(&self, id: u64) -> Option<u64> {
        self.vmo(id).map(|v| {
            if v.index_charged() {
                v.leaves_charged()
            } else {
                0
            }
        })
    }

    /// The `KernelBytes` the indexes of all live VMOs of `job` hold (hidden nodes included): what the job's usage must contain for them (tests
    /// and audits).
    pub fn index_bytes_of_job(&self, job: JobId) -> u64 {
        // (STR5: the blocks of payers that were charged to `job`, in whichever VMO their leaves are)
        let owner = job.index().saturating_add(1);
        let blocks: u64 = self
            .slots
            .iter()
            .map(|s| {
                s.vmo
                    .as_ref()
                    .map_or(0, |v| v.committed.payer_blocks_of(owner))
                    .saturating_add(
                        s.dying
                            .as_ref()
                            .map_or(0, |d| d.committed.payer_blocks_of(owner)),
                    )
            })
            .sum();
        let blocks = blocks.saturating_mul(crate::pagemap::PAYER_BYTES);
        self.slots
            .iter()
            .filter_map(|s| s.vmo.as_ref())
            .filter(|v| v.job == job && v.index_charged())
            .map(|v| {
                v.leaves_charged()
                    .saturating_add(v.hidden_floor_paid.get())
                    .saturating_mul(crate::pagemap::LEAF_BYTES)
            })
            .sum::<u64>()
            .saturating_add(
                self.slots
                    .iter()
                    .filter_map(|s| s.dying.as_ref())
                    .filter(|d| d.job == job && d.charged())
                    .map(|d| {
                        (d.committed.leaf_count() as u64)
                            .max(d.leaf_floor())
                            .saturating_mul(crate::pagemap::LEAF_BYTES)
                    })
                    .sum::<u64>(),
            )
            .saturating_add(blocks)
    }

    /// Pages of VMO `id` that have a frame now (committed by a fault, a write or `commit`).
    pub fn committed_pages(&self, id: u64) -> Option<u64> {
        self.vmo(id).map(|v| v.committed.len() as u64)
    }

    /// The pages of VMO `id`'s own index that have a frame in `first .. end`, from at most `max_leaves` leaves, and the page to go on from (`end` when the range
    /// is done): one slice of a count a caller makes with the locks let go between slices (T208, `process_map_info`'s committed pages; KW1). The VMO's own
    /// pages, as the VMO topic's `committed_pages` counts them: a page a child sees through an ancestor is the ancestor's. `None`: the VMO is gone (its id names no
    /// VMO of this uid again: CNT1, VID2), so a count that began while it was mapped ends with what it had.
    pub fn committed_slice(
        &self,
        id: u64,
        (first, end): (u64, u64),
        max_leaves: usize,
    ) -> Option<(u64, u64)> {
        let v = self.vmo(id)?;
        // (a shrink since the count began took the tail: nothing there is committed, and the count is done)
        let (n, next) = v
            .committed
            .count_frames_slice(first, end.min(v.pages), max_leaves);
        Some((n, if next >= end.min(v.pages) { end } else { next }))
    }

    /// Mark a new VMO resizable (`vmo_create` with the RESIZABLE flag, MM6): `set_size` may then change its size. Plain VMOs only.
    pub fn set_resizable(&mut self, id: u64) {
        if let Some(mut v) = Self::vmo_in(&mut self.slots, id) {
            if v.kind == VmoKind::Plain {
                v.resizable = true;
            }
        }
    }

    /// Was the VMO made resizable?
    pub fn is_resizable(&self, id: u64) -> bool {
        self.vmo(id).is_some_and(|v| v.resizable)
    }

    /// A call on VMO `id` is refused `Busy` (a range call, or a walk over its mappings, holds it): whichever holds it (T335 C, OD284, NR2), the fence's need is
    /// posted, so the kernel sleeps the caller until the hold ends, lending the holder its priority, and makes the call again, never handing RETRY
    /// to a caller whose loop could keep a holder of lower priority off its hart. Nothing is posted for a VMO nobody holds (it ended meanwhile: the call
    /// is made again at once, or the VMO went).
    #[inline(never)]
    #[cold]
    fn held_refused(&mut self, id: u64) -> VmoError {
        // (posted for any VMO that exists: a hold that ended since the check is seen by the join, which answers at once, and the call is made again)
        if self.vmo(id).is_some() {
            self.post_fence(id);
        }
        VmoError::Busy
    }

    /// The fence's need for a call that was refused `Busy` in an earlier hold of the family than this one (a supply's sides are judged in one hold and posted in
    /// another): posted whether or not the hold is still up, for a VMO that exists. A hold that ended between is seen by the join (`Ended`, or `NoWalk`), and the
    /// call is made again once, never handed to the user as RETRY (NR2). The refusal came only from a hold, so this cannot spin.
    pub fn post_for_call(&mut self, id: u64) {
        if self.vmo(id).is_some() {
            self.post_fence(id);
        }
    }

    /// `is_busy`, for a call it refuses: a walk's fence need is posted (`held_refused`).
    pub fn busy_for_call(&mut self, id: u64) -> bool {
        let busy = self.is_busy(id);
        if busy {
            let _ = self.held_refused(id);
        }
        busy
    }

    /// Is a chunked decommit or shrink of the VMO under way, or a walk over its mappings (a supply, a SNAPSHOT, a writeback's begin: T335 C)?
    pub fn is_busy(&self, id: u64) -> bool {
        self.vmo(id).is_some_and(Self::held_off)
    }

    /// Start taking the pages `first .. end` from a plain VMO (a decommit), or, with `shrink_to`, change its size to that and take the tail
    /// `first .. end` (`first` is the new size, `end` the old). Checks everything a call can be refused for and changes nothing on a refusal;
    /// then, when there are pages to take, the VMO is **busy** until `range_end`. Growing (`first == end`) changes the size and takes nothing.
    /// Returns whether there are pages to take. `Busy` when another such call is under way.
    pub fn range_begin(
        &mut self,
        jobs: &mut dyn JobsAt,
        id: u64,
        first: u64,
        end: u64,
        shrink_to: Option<u64>,
    ) -> Result<bool, VmoError> {
        self.range_check(id, first, end, shrink_to)?;
        // (NR2: the thread that runs the call is named in the VMO's holder, so that a call it refuses lends it its priority; none when nobody set the section's)
        let holder = self.section_thread();
        let Some(mut g_v) = Self::vmo_in(&mut self.slots, id) else {
            return Err(VmoError::Gone);
        };
        let v = &mut *g_v;
        if let Some(new) = shrink_to {
            // (an ordinary VMO that grows is charged for what it gains, and its index leaves with it, before anything changes: `Quota` or `NoMemory`,
            // and it stays as it was; a RESERVE VMO commits nothing by growing)
            if new > v.pages && !v.tracked() {
                let floor = new.div_ceil(crate::pagemap::CHUNK);
                let leaves = v.leaf_floor.get().max(v.committed.leaf_count() as u64);
                let more = (v.committed.leaf_count() as u64)
                    .max(floor)
                    .saturating_sub(leaves);
                // (a node with no leaf left to build promises its map's blocks again, as far as it has not built them)
                let maps = u64::from(v.promised_bytes() == 0 && more > 0);
                Self::charge_whole(jobs, v.job, new.saturating_sub(v.pages), more, maps)?;
                v.charge = v.charge.saturating_add(new.saturating_sub(v.pages));
                v.leaf_floor = Cnt::new(floor.max(v.leaf_floor.get()));
            }
            // (a shrink sheds the leaves past the new end at its end, built ones among them, and its floor is cut to the new size: what the VMO
            // promises then, which can be more than now, is granted here, where the call can still be refused: NO_MEMORY, and nothing changes; OD230)
            if new < v.pages && first < end {
                let rise = v.shrink_rise(new);
                if rise > 0 {
                    jobs.ledger()
                        .charge_heap_grant(crate::pagemap::promise_frames(rise))
                        .map_err(Self::refusal)?;
                }
            }
            // (the new size is in force at once: a touch past it is refused; the pages past it go in the steps)
            if first < end {
                v.restore = Restore::of(v.pages, v.inherit);
            }
            v.pages = new;
            v.set_inherit(v.inherit.min(new));
            // (STR1: the content is never longer than the VMO; a shrink with no steps cuts it in the hold that cuts the size, one with steps when it ends, `range_end`: a shrink
            // that is rolled back leaves it alone, and the file calls read it clamped to the size meanwhile, `Vmos::file_content`)
            if first >= end {
                v.cut_content();
            }
        }
        if first < end {
            v.kept = false;
            v.holder.at = first;
            v.holder.end = end;
            v.holder.range = true;
            v.holder.tid = holder.unwrap_or(0);
            // the call holds the VMO until `range_end`: the locks drop between the steps, and a close on another hart may take the last handle in
            // the gap, which would free the frames the call has taken with no VMO left to credit (J1)
            v.refs = v.refs.saturating_add(1);
        }
        Ok(first < end)
    }

    /// What `range_begin` refuses before it changes anything: the kinds of VMO a range of pages cannot be taken from, a size change that is not allowed, a range outside the VMO,
    /// a VMO held off (a bare `Busy`: it posts no need, as the callers differ: `ksys::range_begin` posts it for the call with `busy_for_call`, the reclaim pass, which has
    /// no call to make again, posts none). A frame of its own (KT13).
    #[inline(never)]
    fn range_check(
        &self,
        id: u64,
        first: u64,
        end: u64,
        shrink_to: Option<u64>,
    ) -> Result<(), VmoError> {
        let vmo = self.vmo(id).ok_or(VmoError::Gone)?;
        match vmo.kind {
            VmoKind::Device => return Err(VmoError::Device),
            VmoKind::Dma => return Err(VmoError::Fixed),
            VmoKind::Plain => {}
        }
        if vmo.large {
            return Err(VmoError::Fixed); // (T318: its blocks are fixed for its life)
        }
        if vmo.read_only {
            return Err(VmoError::ReadOnly);
        }
        // (DSC4: a decommit is a write; a resize is the shrink seal's or the grow seal's, as on Linux, where the write seal does not stop `ftruncate`)
        match shrink_to {
            None => Self::sealed_by(vmo, abi::vmo_seals::WRITE)?,
            Some(new) if new < vmo.pages => Self::sealed_by(vmo, abi::vmo_seals::SHRINK)?,
            Some(new) if new > vmo.pages => Self::sealed_by(vmo, abi::vmo_seals::GROW)?,
            Some(_) => {}
        }
        if shrink_to.is_some() {
            if !vmo.resizable {
                return Err(VmoError::NotResizable);
            }
            // (T324: a swap area's window is pinned for the area's life: the frames stay the VMO's)
            if vmo.swap_windows > 0 && shrink_to.is_some_and(|new| new < vmo.pages) {
                return Err(VmoError::HasChildren); // (as a VMO with children: BAD_STATE, the pages are not the VMO's to give up)
            }
            // (T326: a VMO with children may grow, a child's window being fixed when it was made; it may not shrink, a child may read the pages that
            // would go)
            if !vmo.children.is_empty() && shrink_to.is_some_and(|new| new < vmo.pages) {
                return Err(VmoError::HasChildren);
            }
        } else if end > vmo.pages || first > end {
            return Err(VmoError::OutOfRange);
        }
        if Self::held_off(vmo) {
            return Err(VmoError::Busy);
        }
        Ok(())
    }

    /// One step of the call `range_begin` started: take at most `out.len()` of the pages from the cursor on. The frames the VMO held there leave
    /// its index (and the leaves they emptied are credited) into `out`; **they are still allocated**: the caller unmaps `lo .. next` from every
    /// address space, has every hart drop its translations, and then `range_free`s them, all before it lets go of its locks. A page of a VMO that
    /// inherits, inside the window it inherits, becomes an explicit hole (it reads zeros whatever the parent shows now or later); any other page
    /// goes with its slot. A hole that needs a new leaf may find no memory: the step stops there (`err`), with what it did.
    ///
    /// The commit (OD192): an ordinary VMO keeps what it was charged (its pages read as zeros and can be touched again); a RESERVE VMO, or a pager's,
    /// gives back one page of its charge for each page it had committed, in this section, as the frames are detached.
    /// **In one hold**, plan and apply together (the host tests', and the kernel's own decommits that cannot end their section); the kernel's call slices the plan
    /// (`range_plan`, then `range_step_planned` in the section where it ended).
    pub fn range_step(
        &mut self,
        jobs: &mut dyn JobsAt,
        id: u64,
        out: &mut [Pfn],
        pinned: &dyn Fn(Pfn, u32) -> bool,
    ) -> Result<RangeStep, VmoError> {
        if !self.range_needs_plan(id) {
            return self.range_step_planned(jobs, id, out, pinned, None);
        }
        self.range_step_held(jobs, id, out, pinned)
    }

    /// `range_step` for a step that needs a plan, made and applied in one hold. A frame of its own (KT13).
    #[inline(never)]
    fn range_step_held(
        &mut self,
        jobs: &mut dyn JobsAt,
        id: u64,
        out: &mut [Pfn],
        pinned: &dyn Fn(Pfn, u32) -> bool,
    ) -> Result<RangeStep, VmoError> {
        let mut plan = StepPlan::one_hold();
        if !self.range_plan(id, out.len(), &mut plan)? {
            debug_assert!(false, "a plan that holds ends in one slice");
            return Err(VmoError::NoMemory);
        }
        self.range_step_planned(jobs, id, out, pinned, Some(&plan))
    }

    /// Does a step of VMO `id` need a plan (a RESERVE VMO that has a parent: what it credits depends on what the chain above it shows)? Every other step is applied with
    /// none (`range_step_planned` with `None`), so a batch holds a plan's memory only for the steps that need one.
    pub fn range_needs_plan(&self, id: u64) -> bool {
        self.vmo(id)
            .is_some_and(|v| v.reserve && v.parent.is_some())
    }

    /// One page of a range step's plan: the climb for the page `plan.next`, a slice of it at most. `false`: the slice ended (the climb waits in the plan). A frame of its own (KT13).
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: the page is below the user limit
    #[inline(never)]
    fn plan_step_page(
        &self,
        id: u64,
        (parent, windowed): (Option<Link>, bool),
        plan: &mut StepPlan,
        left: &mut usize,
    ) -> bool {
        let pg = plan.next;
        // (a window page: from the VMO itself; outside it: from the parent, the VMO's own entry having gone with the step)
        let start = match parent {
            Some(l) if !windowed => pg
                .checked_add(l.offset)
                .and_then(|up| self.chain_start(l.id.get(), up, None)),
            _ => self.chain_start(id, pg, None),
        };
        if let Some(start) = start {
            let Some(step) = self.climb_within(&start, ChainGoal::Entry, &mut plan.rs, left) else {
                plan.shape = self.slots.shape;
                plan.began = true;
                return false;
            };
            if matches!(Self::hit_of(&step), Some(Hit::Frame(..) | Hit::Swapped)) {
                plan.set(windowed, pg - plan.lo);
            }
        }
        plan.rs = Resume {
            restarts: plan.rs.restarts,
            ..Resume::NEW
        };
        plan.next = pg + 1;
        plan.began = true;
        true
    }

    /// The plan of a step (VID4, the plan/apply split): what a RESERVE VMO that inherits needs of the family to credit the pages the step takes, found **a slice at a time**
    /// (at most `WALK_BUDGET` links of the chains in all in this section; `Ok(false)`: the budget ended, nothing was changed, and the caller ends its section, opens it again
    /// and calls again with the same `plan`). A plan whose last slice left the family's shape as it is is applied in that section by `range_step_planned`. A VMO that needs
    /// nothing of the family (not RESERVE, or nothing it inherits) is planned at once. A frame of its own (KT13).
    #[allow(clippy::arithmetic_side_effects)]
    // INVARIANT: pages are below the user limit, so lo + 64 and lo + RANGE_SPAN do not overflow
    #[inline(never)]
    pub fn range_plan(
        &self,
        id: u64,
        out_len: usize,
        plan: &mut StepPlan,
    ) -> Result<bool, VmoError> {
        let v = self.vmo(id).ok_or(VmoError::Gone)?;
        let Some((lo, end)) = v.holder.span() else {
            return Err(VmoError::OutOfRange);
        };
        plan.sync(self.slots.shape, lo);
        if plan.complete {
            return Ok(true);
        }
        let (parent, inherit, reserve) = (v.parent, v.inherit, v.reserve);
        let was = v.restore.get().map(|(_, i)| i);
        let windowed = parent.is_some() && lo < inherit;
        // (the pages of the window a RESERVE VMO shows a frame for before the step turns them into holes; and, outside it, the pages of the window a shrink cut that an
        // ancestor shows a frame for: what `credit_step` and `shadowing_own` count)
        let stop = match (reserve, windowed, was, parent) {
            (true, true, _, _) => end.min(inherit).min(lo + out_len.min(64) as u64),
            (true, false, Some(w), Some(_)) => end.min(lo + RANGE_SPAN).min(w),
            _ => lo,
        };
        let mut left = if plan.rs.holds() {
            self.slots.len().saturating_add(1)
        } else {
            crate::mapwalk::WALK_BUDGET as usize
        };
        if !plan.began {
            plan.next = lo;
        }
        while plan.next < stop {
            if !self.plan_step_page(id, (parent, windowed), plan, &mut left) {
                return Ok(false);
            }
        }
        plan.shape = self.slots.shape;
        plan.complete = true;
        Ok(true)
    }

    /// The apply of a step: take the pages, as `range_step` says, with what the plan found (and nothing climbed). The plan is the one whose last slice ended in this section; a
    /// debug build compares it with a fresh one made in one hold, and a plan that is not this step's (or whose shape moved: not reached) is made again here in one hold.
    pub fn range_step_planned(
        &mut self,
        jobs: &mut dyn JobsAt,
        id: u64,
        out: &mut [Pfn],
        pinned: &dyn Fn(Pfn, u32) -> bool,
        plan: Option<&StepPlan>,
    ) -> Result<RangeStep, VmoError> {
        // (at most 64 pages a step: the mask below says which of them a RESERVE VMO had committed)
        let out_len = out.len().min(64);
        let out = out.get_mut(..out_len).unwrap_or_default();
        let v = self.vmo(id).ok_or(VmoError::Gone)?;
        let Some((lo, end)) = v.holder.span() else {
            return Err(VmoError::OutOfRange);
        };
        // (read again at every step: a merge between two of them can change what the VMO inherits)
        let (has_parent, inherit, reserve) = (v.parent.is_some(), v.inherit, v.reserve);
        let windowed = has_parent && lo < inherit;
        // the pages of the window a RESERVE VMO shows a frame for (its own or an ancestor's), before the step turns them into holes
        // (a shrink has cut the window already: the pages it cut, which a RESERVE VMO showed through its parent, are still charged to it, and are
        // credited by the steps that take the range)
        // (a plan that is not this step's, or whose shape moved since its last slice, is never applied: the caller applies it in the section where it ended)
        // (a step that needs nothing of the family has no plan: `range_needs_plan`)
        let plan = match plan {
            Some(p) => {
                if !(p.complete && p.lo == lo && p.shape == self.slots.shape) {
                    debug_assert!(false, "a step's plan is stale");
                    // (never reached: the plan is applied in the section where it ended; a BAD_STATE for the call that gets here, nothing is waited for)
                    return Err(VmoError::Unclean);
                }
                self.plan_oracle_step(id, out_len, p);
                p
            }
            None => {
                debug_assert!(!(reserve && has_parent), "a step with no plan needs none");
                &NO_PLAN
            }
        };
        self.step_apply(
            jobs,
            id,
            (lo, end, inherit),
            (reserve, windowed),
            (out, pinned),
            plan,
        )
    }

    /// The apply of a planned step: the credit, the pages taken. A frame of its own (KT13).
    #[inline(never)]
    fn step_apply(
        &mut self,
        jobs: &mut dyn JobsAt,
        id: u64,
        (lo, end, inherit): (u64, u64, u64),
        (reserve, windowed): (bool, bool),
        (out, pinned): (&mut [Pfn], &dyn Fn(Pfn, u32) -> bool),
        plan: &StepPlan,
    ) -> Result<RangeStep, VmoError> {
        let out_len = out.len();
        let (shown, was) = self.step_view(
            id,
            (lo, end, inherit),
            (reserve && windowed, out_len as u64, reserve && !windowed),
            plan,
        );
        let (at, n, err) = self.step_take_credit(
            jobs,
            id,
            (lo, end, inherit),
            (windowed, out, pinned),
            (reserve, shown, was, plan),
        )?;
        let done = err.is_none() && at >= end;
        self.detached = self.detached.saturating_add(n as u64);
        Ok(RangeStep {
            lo,
            next: at,
            n,
            done,
            err,
        })
    }

    /// `step_take`, then `credit_step` for a VMO whose charge is tracked (one call from `range_step`, whose frame stays under KT13's bound with
    /// the ledger a wide reference since T311): the cursor after the step, how many frames went to `out`, and a refusal.
    #[inline(never)]
    fn step_take_credit(
        &mut self,
        jobs: &mut dyn JobsAt,
        id: u64,
        at: (u64, u64, u64),
        how: (bool, &mut [Pfn], &dyn Fn(Pfn, u32) -> bool),
        credit: (bool, u64, Option<u64>, &StepPlan),
    ) -> Result<(u64, usize, Option<VmoError>), VmoError> {
        let (lo, windowed) = (at.0, how.0);
        let (next, n, err, tracked, kept) = self.step_take(jobs, id, at, how)?;
        if tracked {
            let (reserve, shown, was, plan) = credit;
            // (pages the step kept because their frames are pinned are still committed: nothing is given back for them)
            // (outside the window `kept` counts the swap slots the step cleared: each was a committed page that goes, as a frame does)
            let (gone, shown) = if windowed {
                (n as u64, shown & !kept)
            } else {
                ((n as u64).saturating_add(kept), shown)
            };
            self.credit_step(
                jobs,
                id,
                (lo, next, gone),
                (reserve, windowed, shown, was),
                plan,
            );
        }
        Ok((next, n, err))
    }

    /// The part of a step that takes the pages: the cursor after it, how many frames went to `out`, a refusal, and whether the VMO's charge is tracked.
    #[inline(never)]
    fn step_take(
        &mut self,
        jobs: &mut dyn JobsAt,
        id: u64,
        (lo, end, inherit): (u64, u64, u64),
        (windowed, out, pinned): (bool, &mut [Pfn], &dyn Fn(Pfn, u32) -> bool),
    ) -> Result<(u64, usize, Option<VmoError>, bool, u64), VmoError> {
        let mut g_v = Self::vmo_in(&mut self.slots, id).ok_or(VmoError::Gone)?;
        let v = &mut *g_v;
        // (a decommit, not a shrink, keeps the pages whose frames are pinned, T323; a shrink takes them: the pin holds the frame, not the page)
        let pinned = v.restore.get().is_none().then_some(pinned);
        let (at, n, err, kept) = if windowed {
            v.hole_step(jobs, lo, end.min(inherit), out, pinned)
        } else {
            // (a pager's VMO that is decommitted, not shrunk, keeps the pages that are not written back, T317)
            let keep = v.pager.is_some() && v.restore.get().is_none();
            let (at, n, swaps) = v.clear_step(jobs, lo, end, out, keep, pinned);
            (at, n, None, swaps)
        };
        v.holder.at = at;
        Ok((at, n, err, v.tracked(), kept))
    }

    /// What a step of VMO `id` must see before it changes anything: the mask of the pages of the window that show a frame (when `masked`), and the window
    /// a shrink has cut (`restore`). `at` is (the cursor, the end of the range, the window the VMO inherits now).
    #[inline(never)]
    fn step_view(
        &self,
        id: u64,
        at: (u64, u64, u64),
        mask: (bool, u64, bool),
        plan: &StepPlan,
    ) -> (u64, Option<u64>) {
        let (lo, end, _) = at;
        let was = self.vmo(id).and_then(|v| v.restore.get()).map(|(_, i)| i);
        let shown = if mask.0 {
            plan.shown
        } else if let (true, Some(w)) = (mask.2, was) {
            // (outside the window of a shrunk RESERVE VMO: the pages the step is about to clear that hold a frame of the VMO's own and also show one of an ancestor's
            // are one charged page each, which `credit_step` would count twice, once as the VMO's own and once as inherited: their number goes in `shown`)
            self.shadowing_own(id, (lo, end, mask.1, w), plan)
        } else {
            0
        };
        (shown, was)
    }

    /// How many of the first `entries` index entries of VMO `id` from `lo` (below `end`, within one step's span) are a frame or a swap slot of its own on a
    /// page below `was` that an ancestor shows a frame for too (the entries `clear_step` clears next).
    #[inline(never)]
    fn shadowing_own(
        &self,
        id: u64,
        (lo, end, entries, was): (u64, u64, u64, u64),
        plan: &StepPlan,
    ) -> u64 {
        let Some(v) = self.vmo(id) else { return 0 };
        if v.parent.is_none() {
            return 0;
        }
        let limit = end.min(lo.saturating_add(RANGE_SPAN));
        let (mut at, mut seen, mut n) = (lo, 0u64, 0u64);
        while at < limit && seen < entries {
            let Some((pg, e)) = v.committed.next_entry_at_or_after(at) else {
                break;
            };
            if pg >= limit {
                break;
            }
            seen = seen.saturating_add(1);
            at = pg.saturating_add(1);
            let own = matches!(e, Entry::Frame(_) | Entry::Swap(_));
            // (what an ancestor shows there is in the plan: no climb)
            if own && pg < was && plan.anc_bit(pg.saturating_sub(lo)) {
                n = n.saturating_add(1);
            }
        }
        n
    }

    /// The charge a step of a RESERVE or pager VMO gives back: one page for each page it had committed (`shown`: the mask of the window, `was`: the
    /// window a shrink has cut). `span` is (the cursor before the step, after it, the frames it took); `how` is (RESERVE, windowed, mask, cut window).
    #[inline(never)]
    fn credit_step(
        &mut self,
        jobs: &mut dyn JobsAt,
        id: u64,
        span: (u64, u64, u64),
        how: (bool, bool, u64, Option<u64>),
        plan: &StepPlan,
    ) {
        let ((lo, at, n), (reserve, windowed, shown, was)) = (span, how);
        let mut gave = if reserve && windowed {
            Self::shown_taken(shown, at.saturating_sub(lo))
        } else {
            n
        };
        if reserve && !windowed {
            if let Some(w) = was {
                // (`shown` is the number of pages counted in both: see `step_view`)
                gave = gave
                    .saturating_add(plan.anc_count(lo, at.min(w)))
                    .saturating_sub(shown);
            }
        }
        if let Some(mut v) = Self::vmo_in(&mut self.slots, id) {
            v.credit_tracked(jobs, gave);
        }
    }

    /// How many of the pages `shown` marks lie in the first `span` pages a step took.
    fn shown_taken(shown: u64, span: u64) -> u64 {
        let keep = 1u64
            .checked_shl(span as u32)
            .map_or(u64::MAX, |b| b.saturating_sub(1));
        u64::from((shown & keep).count_ones())
    }

    /// Give back the frames a step took (the caller has unmapped them everywhere and shot the translations down). The VMO's charge was dealt with in
    /// the step (`range_step`): frames and commit are different things now.
    pub fn range_free<M: PhysMem>(&mut self, mm: &mut Mm<M>, frames: &[Pfn]) {
        for &pfn in frames {
            let _ = mm.db.dec(pfn);
        }
        self.detached = self.detached.saturating_sub(frames.len() as u64);
    }

    /// The call is over: the VMO is free for the next. `finished` is false when it stopped short (an error): a shrink then gives the size back
    /// (the pages it took stay gone, and read as the VMO showed them before or as zeros), so that no page past the size is left committed and mapped.
    /// Harmless when the VMO is gone. Returns whether a decommit kept pages of a pager's VMO that were dirty or in transit (T317: the call is BAD_STATE).
    pub fn range_end<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        jobs: &mut dyn JobsAt,
        id: u64,
        finished: bool,
    ) -> bool {
        let mut held = false;
        let mut kept = false;
        if let Some(mut v) = Self::vmo_in(&mut self.slots, id) {
            held = v.holder.range;
            let progress = v.holder.at;
            if held {
                v.holder = Holder::NONE;
                v.ended = v.ended.wrapping_add(1);
            }
            kept = core::mem::take(&mut v.kept);
            if !finished {
                v.roll_back_shrink(progress);
            } else if v.restore.take().is_some() {
                {
                    v.cut_content();
                    // a shrink that ran to its end gives back the pages and the index leaves the tail was charged for: the leaves a removal
                    // kept, empty, past the new end go (counted before, so each is credited), and the floor is cut to the leaves the VMO can
                    // still have (a RESERVE VMO's, which a SNAPSHOT may have raised, to no fewer than it holds), so it promises none it cannot
                    // build; what it promises again was granted at `range_begin` (OD229, OD230)
                    let leaves = v.pages.div_ceil(crate::pagemap::CHUNK);
                    let before = v.leaves_charged();
                    if v.committed.shed_empty_from(leaves) > 0 {
                        v.committed.trim();
                    }
                    if v.tracked() {
                        v.leaf_floor = Cnt::new(
                            v.leaf_floor
                                .get()
                                .min(leaves.max(v.committed.leaf_count() as u64)),
                        );
                    } else {
                        let give = v.charge.saturating_sub(v.pages);
                        v.charge = v.charge.saturating_sub(give);
                        jobs.ledger().credit(v.job, Resource::Pages, give);
                        v.leaf_floor = Cnt::new(leaves);
                    }
                    let back = before.saturating_sub(v.leaves_charged());
                    jobs.ledger().credit(
                        v.job,
                        Resource::KernelBytes,
                        back.saturating_mul(crate::pagemap::LEAF_BYTES),
                    );
                }
            }
        }
        if held {
            self.hold_ended(id);
            // (the reference `range_begin` took: if it was the last, the VMO goes now, its remaining frames in batches by `drain_dying`)
            let _ = self.release(mm, jobs, id);
        }
        kept
    }

    /// Give back the committed pages of `first .. first + pages` (MM6): the VMO drops its reference on each frame and its job is credited.
    /// **The caller has already unmapped the range from every address space** (`AddressSpace::unmap_vmo_pages`) and shot the other harts'
    /// translations down: a frame a mapping still holds would otherwise stay readable and survive. The pages read as zeros afterwards (a
    /// fresh page is committed on the next touch). Returns how many pages were freed. Plain VMOs only (device memory and DMA frames are
    /// fixed). Done in steps of `RANGE_STEP` pages; a hole that finds no memory stops the call with `NoMemory`, the pages before it done.
    pub fn decommit<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        jobs: &mut dyn JobsAt,
        id: u64,
        first: u64,
        pages: u64,
    ) -> Result<u64, VmoError> {
        let end = first.checked_add(pages).ok_or(VmoError::OutOfRange)?;
        if !self.range_begin(jobs, id, first, end, None)? {
            return Ok(0);
        }
        self.range_run(mm, jobs, id)
    }

    /// Run the steps of a call `range_begin` started to the end (nothing to unmap: the caller did it, or the VMO is not mapped).
    pub fn range_run<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        jobs: &mut dyn JobsAt,
        id: u64,
    ) -> Result<u64, VmoError> {
        let r = self.range_steps(mm, jobs, id);
        let kept = self.range_end(mm, jobs, id, r.is_ok());
        match r {
            Ok(_) if kept => Err(VmoError::Unclean),
            r => r,
        }
    }

    /// `range_run`'s steps, to the end or the first error: how many frames went back. A frame of its own (KT13: the batch of frames).
    #[inline(never)]
    fn range_steps<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        jobs: &mut dyn JobsAt,
        id: u64,
    ) -> Result<u64, VmoError> {
        let mut freed = 0u64;
        let mut batch = [0 as Pfn; RANGE_STEP];
        loop {
            let (n, done) = self.range_step_free(mm, jobs, id, &mut batch)?;
            freed = freed.saturating_add(n as u64);
            if done {
                return Ok(freed);
            }
        }
    }

    /// One step of `range_steps` and the freeing of what it took, in a frame of its own (KT13: the batch is the caller's, so this frame holds the step's
    /// result and the pin predicate, not a second buffer): how many frames went, and whether the run is done. A step that failed after taking some still
    /// frees what it took.
    #[inline(never)]
    fn range_step_free<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        jobs: &mut dyn JobsAt,
        id: u64,
        batch: &mut [Pfn; RANGE_STEP],
    ) -> Result<(usize, bool), VmoError> {
        let st = self.range_step(jobs, id, batch, &|p, own| {
            mm.db.pins(p).is_some_and(|n| n > own)
        })?;
        let got = batch.get(..st.n).unwrap_or(&[]);
        self.range_free(mm, got);
        match st.err {
            Some(e) => Err(e),
            None => Ok((st.n, st.done)),
        }
    }

    /// Change the size of a resizable VMO to `pages` (MM6). Growing changes the size only (nothing is committed; what a grown child can
    /// see of its parent stays what it saw). Shrinking gives back the committed pages past the new end (the caller has unmapped that
    /// range, as for `decommit`); a mapping that reaches past the new end keeps its length, and a touch beyond it is refused at the
    /// fault. A shrink is refused for a VMO with children (`HasChildren`); a growth is not (T326): a child's window is fixed when it is made.
    pub fn set_size<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        jobs: &mut dyn JobsAt,
        id: u64,
        pages: u64,
    ) -> Result<(), VmoError> {
        let old = self.vmo(id).ok_or(VmoError::Gone)?.pages;
        if !self.range_begin(jobs, id, pages.min(old), old, Some(pages))? {
            return Ok(());
        }
        self.range_run(mm, jobs, id).map(|_| ())
    }

    /// The job a VMO's pages are charged to.
    pub fn job_of(&self, id: u64) -> Option<JobId> {
        self.vmo(id).map(|v| v.job)
    }

    /// "Give me a page for this offset": the frame the VMO sees there, with `true` when the VMO owns it. A page nobody in the family has is
    /// allocated zeroed on first touch (for a read in a VMO that inherits: the shared zero frame, read-only, nothing committed, so that a
    /// later change by the parent is seen). A page only inherited is returned as it is for a read; for a write (`write`) it is copied into a
    /// new frame of this VMO, charged to its job (MM8). The VMO keeps its own reference on the frames it owns. A page that becomes visible
    /// to mappings of other VMOs of the family is logged (`log_copy`: its logger syncs it). **The climb that finds the page is sliced** (VID4): `Pg::More` says the budget
    /// ended before anything was changed and `rs` holds the cursor: the caller ends its section, opens it again and asks again with the same `rs`. `Pg::Got` names the node
    /// and page that hold the frame (the caller's `touch` goes there: no second climb).
    #[allow(clippy::too_many_arguments)]
    // INVARIANT: one private function with every input of a page request: the store, the ledger, the page, the three flags and the walk's state
    fn page_for<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        jobs: &mut dyn JobsAt,
        id: u64,
        page: u64,
        (write, may_take, commit, viewed): (bool, bool, bool, bool),
        actor: Option<JobId>,
        rs: &mut Resume,
    ) -> Result<Pg, FaultError> {
        if let Some(r) = self.page_early(mm, jobs, (id, page), ((write, viewed), actor), rs) {
            return r;
        }
        let found = self.page_found(mm, jobs, (id, page), (write, may_take, commit, viewed), rs)?;
        self.page_done(mm, jobs, (id, page), found, (write, actor))
    }

    /// `page_for` with what the family showed: the frame to map, a new frame made for the VMO, or that the slice ended. A frame of its own (KT13).
    #[inline(never)]
    fn page_done<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        jobs: &mut dyn JobsAt,
        (id, page): (u64, u64),
        found: PageFound,
        (write, actor): (bool, Option<JobId>),
    ) -> Result<Pg, FaultError> {
        match found {
            PageFound::Zero => self.zero_fill_page(mm, jobs, (id, page), (write, actor)),
            PageFound::Done(pfn, own, holder) => Ok(Pg::Got { pfn, own, holder }),
            PageFound::Make(hit, inherits) => {
                let (pfn, own) = self.page_make(mm, jobs, id, page, hit, inherits)?;
                Ok(Pg::Got {
                    pfn,
                    own,
                    holder: Some((id, page)),
                })
            }
            PageFound::More => Ok(Pg::More),
        }
    }

    /// The first half of `page_for`: the accesses that are decided by what kind of VMO it is: held off by a walk (`fenced`), a read-only child's, a pager's page. `None`: the
    /// family's lookup decides. A frame of its own (KT13).
    #[inline(never)]
    fn page_early<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        jobs: &mut dyn JobsAt,
        (id, page): (u64, u64),
        ((write, viewed), actor): ((bool, bool), Option<JobId>),
        rs: &mut Resume,
    ) -> Option<Result<Pg, FaultError>> {
        if self.fenced(id, page, write) {
            self.post_fence(id);
            return Some(Err(FaultError::Fenced));
        }
        if let Some(r) = self.read_only_page(mm, id, page, (write, viewed), rs) {
            return Some(r);
        }
        let r = self.pager_page(jobs, id, page, (write, actor))?;
        Some(r.map(|(pfn, own)| Pg::Got {
            pfn,
            own,
            holder: Some((id, page)),
        }))
    }

    /// Does a walk over the mappings of VMO `id` hold this access to its page `page` off (T335 slice C, `FaultError::Fenced`)? The source of a supply
    /// under way, whole (a page mapped again now would keep its frame from moving); and, while a SNAPSHOT of the VMO walks, a **write** to a page the VMO
    /// does not own (the SNAPSHOT fence: a copy, a takeover or a fresh page waits for the walk that takes the write permission off the source's
    /// mappings, since until then a space not yet visited may still store into the frame the child now shares, and a copy made here would not see that
    /// store). **VID5**: while a shallow SNAPSHOT's copies are owed, every **write** to its source is held off too (its own pages are the ones to copy: a store after the
    /// protect walk made a space read-only would land before the copy), and any access to a page staged in its child (`pending_page`). A frame of its own (KT13).
    #[inline(never)]
    fn fenced(&self, id: u64, page: u64, write: bool) -> bool {
        self.vmo(id).is_some_and(|v| {
            v.holder.walk & WALK_SUPPLYING != 0
                || (write
                    && v.holder.walk & WALK_SNAPSHOT != 0
                    && (v.committed.get(page).is_none() || v.pend == Pend::Source))
                || Self::pending_page(v, page)
        })
    }

    /// Is `page` of `v` a frame staged for a shallow SNAPSHOT's copy that is not made yet (VID5)? Any access to it is held off: the child's index holds nothing
    /// there until `snapshot_unfence` fills it. A lookup that finds one with no fence up is a bug (the fence's end clears the mark in the section that fills the frames).
    /// A frame of its own (KT13).
    #[inline(never)]
    fn pending_page(v: &Vmo, page: u64) -> bool {
        if v.pend != Pend::Child || v.committed.get(page).is_none() {
            return false;
        }
        debug_assert!(
            v.holder.walk & WALK_SNAPSHOT != 0,
            "a lookup found a pending copy outside its fence"
        );
        v.holder.walk & WALK_SNAPSHOT != 0
    }

    /// A call in flight on an address space (a REPLACE, NR6) held an access to it off: the need the kernel waits on is posted (`SPACE_OP_PAGER`: process `pid`, operation
    /// `token`). A frame of its own (KT13).
    #[inline(never)]
    fn post_space_op(&mut self, pid: u64, token: u32) {
        self.need = Some(PagerNeed::space_op(pid, token));
        self.flag(&PAGER_NEED_PENDING, true);
    }

    /// A hold (a walk, or a range call, NR2) held an access or a call on VMO `id` off: the need the kernel waits on is posted (`FENCE_PAGER`, with the VMO's end
    /// counter as it is now, under the family's lock, which the hold's end takes too). A frame of its own (KT13).
    #[inline(never)]
    fn post_fence(&mut self, id: u64) {
        let ended = self.vmo(id).map_or(0, |v| u64::from(v.ended));
        self.need = Some(PagerNeed {
            pager: FENCE_PAGER,
            vmo: self.vr(id),
            page: ended,
            pages: 1,
        });
        self.flag(&PAGER_NEED_PENDING, true);
    }

    /// `found_of` with a slice's budget (the fault's). A frame of its own (KT13).
    #[inline(never)]
    fn found_in_a_slice(
        &self,
        id: u64,
        page: u64,
        rs: &mut Resume,
    ) -> Result<Option<ChainStep>, FaultError> {
        self.found_of(id, page, rs, &mut (crate::mapwalk::WALK_BUDGET as usize))
    }

    /// The first half of `page_for`: the page as the family has it (`Done`: the frame to map, and whether the VMO owns it, or an inherited
    /// frame taken over), or `Make`: a new frame of this VMO is needed (what the lookup found, and whether the VMO inherits), or `More`: the climb (or the
    /// scan of a takeover) ended its slice. A frame of its own (KT13).
    #[inline(never)]
    fn page_found<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        jobs: &mut dyn JobsAt,
        (id, page): (u64, u64),
        flags: (bool, bool, bool, bool),
        rs: &mut Resume,
    ) -> Result<PageFound, FaultError> {
        let v = self.vmo(id).ok_or(FaultError::VmoGone)?;
        let reserve = v.reserve;
        // (a VMO that was shrunk under a mapping: the page is past its end, the access is refused like one outside any region)
        if page >= v.pages {
            return Err(FaultError::NoRegion);
        }
        let inherits = v.parent.is_some();
        let Some(found) = self.found_in_a_slice(id, page, rs)? else {
            return Ok(PageFound::More);
        };
        self.page_decide(
            mm,
            jobs,
            (id, page),
            (flags, (reserve, inherits)),
            &found,
            rs,
        )
    }

    /// `page_found` once the climb has found what the family shows at the page: a frame the VMO may use as it is, the faults of a page out on swap, of an uncommitted page of
    /// a RESERVE VMO and of one a pager is asked for, else `page_found_rest`. A frame of its own (KT13).
    #[inline(never)]
    fn page_decide<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        jobs: &mut dyn JobsAt,
        (id, page): (u64, u64),
        (flags, (reserve, inherits)): ((bool, bool, bool, bool), (bool, bool)),
        found: &ChainStep,
        rs: &mut Resume,
    ) -> Result<PageFound, FaultError> {
        let (write, _, commit, viewed) = flags;
        let hit = Self::hit_of(found);
        // (STR3: a touch at or past the end of a file fails at once, whatever the family shows there, and asks the pager for nothing)
        if self.found_past_end(found, (viewed, id)) {
            return Err(FaultError::PastEnd);
        }
        if let (Some(Hit::Frame(pfn, own)), ChainStep::Found { node, page: at, .. }) = (hit, *found)
        {
            if own || !write {
                // (VID5: not writable while a shallow SNAPSHOT's copies of the source's pages are to be made: `source_fenced`)
                let own = own && !self.vmo(id).is_some_and(Self::source_fenced);
                return Ok(PageFound::Done(pfn, own, Some((node, at))));
            }
        }
        // (T324) out on swap: never a zero page in its place, and no frame of its own made for it: the swap pager is asked for the page
        if matches!(hit, Some(Hit::Swapped)) {
            return Err(self.swapped_fault(found));
        }
        // (OD192 point 3) a page of a RESERVE VMO that has not been committed is not there to be touched: only `vmo_commit` makes one
        if reserve && !commit && !matches!(hit, Some(Hit::Frame(..))) {
            return Err(FaultError::Uncommitted);
        }
        // (MM9) a page nobody has, in a family that has a pager: it is asked for, not zero
        if hit.is_none() {
            if let Some(e) = self.absent_page_answer(found, id) {
                return e;
            }
        }
        self.page_found_rest(mm, jobs, (id, page), (flags, found), (hit, inherits), rs)
    }

    /// What the climb for `page` of VMO `id` found: the one a takeover scan held across its slices when the family is as it was (`Resume::found`), else a climb (a slice of it: `None`
    /// says it did not end). A frame of its own (KT13).
    #[inline(never)]
    fn found_of(
        &self,
        id: u64,
        page: u64,
        rs: &mut Resume,
        left: &mut usize,
    ) -> Result<Option<ChainStep>, FaultError> {
        let resumed = rs.sync(self.slots.shape);
        if let Some((node, page, pfn)) = rs.found.take().filter(|_| resumed) {
            // (what a takeover scan holds is a frame an ancestor has: `own` is false, and no pager was asked)
            return Ok(Some(ChainStep::Found {
                node,
                page,
                entry: Entry::Frame(pfn),
                own: false,
                pager: (0, 0),
            }));
        }
        let start = self
            .chain_start(id, page, None)
            .ok_or(FaultError::VmoGone)?;
        Ok(self.climb_within(&start, ChainGoal::Entry, rs, left))
    }

    /// The second half of `page_found`: a read of a hole maps the zero frame, a write may take over the inherited frame, and else a frame is to be made. A
    /// frame of its own (KT13).
    #[allow(clippy::type_complexity)]
    #[inline(never)]
    fn page_found_rest<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        jobs: &mut dyn JobsAt,
        (id, page): (u64, u64),
        ((write, may_take, _, _), found): ((bool, bool, bool, bool), &ChainStep),
        (hit, inherits): (Option<Hit>, bool),
        rs: &mut Resume,
    ) -> Result<PageFound, FaultError> {
        // (a hole, or nothing in a VMO that inherits: a read maps the shared zero frame and commits nothing, so that a later change by the
        // parent is seen)
        if !write && (inherits || matches!(hit, Some(Hit::Zero))) {
            return self.zero_found(mm);
        }
        // No other node can see the inherited frame: take it over (nothing is allocated or charged; the writer's job already pays for it
        // as part of the hidden node's pages, and the node and the writer are charged to the same job)
        // (not while translations of an older version are still to be dropped: the kernel would write into a frame another address space
        // still reads through; a commit takes over like a write; whether a takeover is allowed is read once for the call (`plan_recheck`), where the one-hold commit read it again for each page: a copy a commit's own page logged did not stop its next takeover then and does not now, the log entries being this VMO's own pages)
        if let (true, true, Some(Hit::Frame(pfn, false))) = (may_take, !self.copies_pending(), hit)
        {
            match self.takeover_scan(id, page, rs, &mut (crate::mapwalk::WALK_BUDGET as usize)) {
                Takeover::Source(node, op) => {
                    if self.take_over_from(jobs, (id, page), pfn, (node, op)) {
                        return Ok(PageFound::Done(pfn, true, Some((id, page))));
                    }
                }
                Takeover::No => {}
                // (the scan of the hidden node's children ended its slice: the climb that came before it waits with it, and the shape says whether both still hold)
                Takeover::More => {
                    if let (ChainStep::Found { node, page, .. }, Some(Hit::Frame(pfn, _))) =
                        (*found, hit)
                    {
                        rs.found = Some((node, page, pfn));
                    }
                    return Ok(PageFound::More);
                }
            }
        }
        Ok(PageFound::Make(hit, inherits))
    }

    /// Whether the VMO owns the frame at `page` (it is not one it inherits, and, of a pager's VMO, the page is dirty: `frame_info`'s `own`). **No climb** (VID4): the VMO owns a
    /// frame there exactly when its own index has one (a hole or a slot is not one, and a read-only child owns nothing), whatever its chain. A frame of its own (KT13).
    #[inline(never)]
    fn frame_owned(vmos: &Vmos, id: u64, page: u64) -> bool {
        vmos.vmo(id)
            .is_some_and(|v| !v.read_only && matches!(v.committed.entry(page), Entry::Frame(_)))
            && vmos.writable_page(id, page)
    }

    /// `page_found`'s answer for a read of a page nobody has: the shared zero frame, read-only. A frame of its own (KT13).
    #[inline(never)]
    fn zero_found<M: PhysMem>(&mut self, mm: &mut Mm<M>) -> Result<PageFound, FaultError> {
        self.zero_frame(mm).map(|z| PageFound::Done(z, false, None))
    }

    /// The shared zero frame for a read, read-only. A frame of its own (KT13).
    #[inline(never)]
    fn zero_read<M: PhysMem>(&mut self, mm: &mut Mm<M>) -> Result<Pg, FaultError> {
        self.zero_frame(mm).map(|z| Pg::Got {
            pfn: z,
            own: false,
            holder: None,
        })
    }

    /// The fault of a page nobody has in a family that has a pager (MM9), from what the climb found: the request is posted, and the fault says so. `None`: no pager.
    /// A frame of its own (KT13).
    #[inline(never)]
    fn need_fault(&mut self, found: &ChainStep) -> Option<FaultError> {
        self.post_need_for(found).map(FaultError::NeedPager)
    }

    /// The fault of a store to page `page` of trapped VMO `id` that has no grant: the need of the grant is posted (`PagerNeed` with the key `GRANT_KEY + page`) and the fault says so. A frame of its own (KT13).
    #[inline(never)]
    fn grant_fault(&mut self, id: u64, page: u64) -> FaultError {
        match self.post_grant_need(id, page, 1) {
            Some(need) => FaultError::NeedPager(need),
            None => FaultError::NoMemory,
        }
    }

    /// Does a write through a File over pages `first .. end` of VMO `id` need a grant it does not have? The need of the first such page is posted for the `pages` the write covers from it.
    /// `false` for a VMO that is not trapped. A frame of its own (KT13).
    #[inline(never)]
    fn trap_wants(&mut self, id: u64, (first, end): (u64, u64)) -> bool {
        let Some(page) = self.first_ungranted(id, first, end) else {
            return false;
        };
        let _ = self.post_grant_need(id, page, end.saturating_sub(page));
        true
    }

    /// The fault of a touch of a page that is out on swap (T324): the swap pager is asked for it, and the access waits; `NoRegion` when the page is not on swap
    /// after all. A frame of its own (KT13).
    #[inline(never)]
    fn swapped_fault(&mut self, found: &ChainStep) -> FaultError {
        match self.post_swap_need_for(found) {
            Some(need) => FaultError::NeedPager(need),
            None => FaultError::NoRegion,
        }
    }

    /// `page_for` for a page a pager's VMO holds (T317): a page of the VMO's own that is supplied is never copied or taken over, whatever the
    /// access. A write makes it dirty (this is where a store through a mapping, and a kernel copy into one, find out), and then it may be mapped
    /// writable; a read finds it, owned (writable) only while it is dirty, and otherwise read-only, so the first store faults here. `None`: not a
    /// pager's VMO, or the page is not supplied (`page_found` asks the pager). A frame of its own (KT13).
    #[inline(never)]
    fn pager_page(
        &mut self,
        jobs: &mut dyn JobsAt,
        id: u64,
        page: u64,
        (write, actor): (bool, Option<JobId>),
    ) -> Option<Result<(Pfn, bool), FaultError>> {
        let v = self.vmo(id).filter(|v| v.pager.is_some() && !v.read_only)?;
        if page >= v.pages {
            return None;
        }
        // (STR3: a frame left at or past the end of the file is not shown)
        if page >= v.file_end() {
            return Some(Err(FaultError::PastEnd));
        }
        let pfn = v.committed.get(page)?;
        if write {
            // (STR4: a store, through a mapping or a kernel copy, to a page of a trapped VMO that is neither dirty nor granted waits for the server's grant; the server's own mapping is no exception)
            if v.has_pager() && !v.committed.admits_dirty(page) {
                return Some(Err(self.grant_fault(id, page)));
            }
            // (STR5: the job whose store this is pays for the page it makes dirty, before it is dirty: a job with no room for it takes the refusal, QUOTA, and the page stays clean)
            if let Err(e) = self.pay_core(jobs, id, page, (None, 1, actor)) {
                return Some(Err(Self::fault_error_of(e)));
            }
            self.mark_dirty(id, page);
            return Some(Ok((pfn, true)));
        }
        Some(Ok((pfn, self.writable_page(id, page))))
    }

    /// `page_for` for a read-only child (OD213 (9)): it is never written (a write is a denied access), and a read finds the frame the family shows, asks
    /// the pager for a page nobody has in a family that has one, and otherwise maps the shared zero frame, even after a merge made it a root, so it never
    /// takes a frame of its own. `None`: the VMO is not read-only. A frame of its own (KT13).
    #[inline(never)]
    fn read_only_page<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        id: u64,
        page: u64,
        (write, viewed): (bool, bool),
        rs: &mut Resume,
    ) -> Option<Result<Pg, FaultError>> {
        let v = self.vmo(id).filter(|v| v.read_only)?;
        if page >= v.pages {
            return Some(Err(FaultError::NoRegion));
        }
        if write {
            return Some(Err(FaultError::Denied));
        }
        let start = self.chain_start(id, page, None)?;
        let Some(found) = self.climb(&start, ChainGoal::Entry, rs) else {
            return Some(Ok(Pg::More));
        };
        Some(self.read_only_answer(mm, &found, (viewed, id)))
    }

    /// `read_only_page` once the climb has found what the family shows. A frame of its own (KT13).
    #[inline(never)]
    fn read_only_answer<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        found: &ChainStep,
        via: (bool, u64),
    ) -> Result<Pg, FaultError> {
        if self.found_past_end(found, via) {
            return Err(FaultError::PastEnd);
        }
        match (Self::hit_of(found), *found) {
            (Some(Hit::Frame(pfn, own)), ChainStep::Found { node, page: at, .. }) => Ok(Pg::Got {
                pfn,
                own,
                holder: Some((node, at)),
            }),
            (Some(Hit::Swapped), _) => Err(self.swapped_fault(found)),
            (None, _) if self.need_of(found).is_some() => match self.need_fault(found) {
                Some(e) => Err(e),
                None => self.zero_read(mm),
            },
            _ => self.zero_read(mm),
        }
    }

    /// `post_need` for what a climb found. A frame of its own (KT13).
    #[inline(never)]
    fn post_need_for(&mut self, found: &ChainStep) -> Option<PagerNeed> {
        let need = self.need_of(found)?;
        self.need = Some(need);
        self.flag(&PAGER_NEED_PENDING, true);
        Some(need)
    }

    /// `take_over` once the scan has found the node `node` and the page `op` in it that hold the frame. A frame of its own (KT13).
    #[inline(never)]
    fn take_over_from(
        &mut self,
        jobs: &mut dyn JobsAt,
        (id, page): (u64, u64),
        pfn: Pfn,
        (node, op): (u64, u64),
    ) -> bool {
        let inserted = Self::vmo_in(&mut self.slots, id)
            .is_some_and(|mut v| v.put(jobs, page, Some(pfn)).is_ok());
        let mut was_transit = false;
        if inserted {
            if let Some(mut o) = Self::vmo_in(&mut self.slots, node) {
                was_transit = o.committed.state(op) == Some(PageState::Transit);
                o.take_frame(jobs, op);
                // (the hidden node is charged a page for each frame it holds, and the VMO that has it now is charged its whole size already)
                o.charge = o.charge.saturating_sub(1);
                jobs.ledger().credit(o.job, Resource::Pages, 1);
            }
        }
        // (a frame taken over from a page in transit is resident and no write-out's now (its answer finds the node's page gone, which `swap_cancel` does not see): the
        // swap-out sweep may have cleared the bit on a round that found the node's pages in transit)
        if was_transit {
            self.set_bit(F_SWAP_DUE, true);
        }
        inserted
    }

    /// Room for the entry (or the coalescing) `log_copy` will make for this section's logger, before anything is taken (KT9): the first logger's cell, a map
    /// for a second thread, or more room in the run's vector. Allocates only the first time, and when a run outgrows its vector. A frame of its own (KT13).
    #[inline(never)]
    fn log_room(&mut self) -> Result<(), crate::fmap::NoMem> {
        self.copy_log.reserve(self.logger)
    }

    /// Log `page` of VMO `id` as replaced, for this section's logger (`set_logger`): it extends the logger's newest entry when it is the same node and
    /// follows it (room was made first, `log_room`).
    #[inline(never)]
    fn log_copy(&mut self, id: u64, page: u64) {
        let uid = self.uid(id).unwrap_or(0);
        self.copy_log.log(self.logger, (id, uid), page);
        self.copy_state |= OWE_LOGGED;
    }

    /// What the logger's run holds now, for `log_unwind`.
    #[inline(never)]
    fn log_mark(&self) -> LogMark {
        match self.copy_log.run(self.logger) {
            Some(run) => LogMark {
                len: run.len(),
                last: Some(run.last()),
            },
            None => LogMark { len: 0, last: None },
        }
    }

    /// Put the logger's run back as `log_mark` saw it: the entries a refused write added go (the run goes if it had none), and the newest one a copy
    /// extended is as it was.
    fn log_unwind(&mut self, mark: LogMark) {
        self.copy_log.unwind(self.logger, mark);
    }

    /// Whether other mappings may still show an older version of a page the VMO is about to make a frame for (`page_make`). A frame of its own (KT13).
    #[inline(never)]
    fn stale_possible(
        vmo: &Vmo,
        (no_hit, inherits): (bool, bool),
        (copies, holder_flushes): (bool, bool),
    ) -> bool {
        if no_hit && !inherits && !vmo.had_parent.any() {
            !vmo.children.is_empty()
        } else {
            (copies && !holder_flushes && !vmo.maps.is_empty())
                || vmo.refs > 1
                || !vmo.children.is_empty()
        }
    }

    /// Whether the copy `page_make` is about to make is logged (other mappings may still show what was here before), with the room made for its entry before
    /// anything is taken: `Ok(false)`: nothing to log, `NoMemory`: the logger cannot remember this family or the log has no room. A frame of its own (KT13).
    #[inline(never)]
    fn log_gate(
        &mut self,
        id: u64,
        (no_hit, inherits, copies): (bool, bool, bool),
    ) -> Result<bool, FaultError> {
        let holder_flushes = self.bit(F_HOLDER_FLUSHES);
        let vmo = self.vmo(id).ok_or(FaultError::VmoGone)?;
        // (the VMO's own mapping (a fault is about to make it) and those of the VMOs below it, in every address space, may show the older page or the zero frame;
        // nothing else can hold such a translation when the VMO has a single holder and no children. A page nobody had, in a VMO that inherits nothing, can have no
        // translation of an older version: only what is below it can. A copy of another node's page in a VMO that is mapped, whatever the holders: the writer's own
        // mapping may show it, and until that is flushed the invalidation is pending, so that no merge frees the node's frame under it, TLB2. A fault that flushes it
        // before this section ends needs no entry for that: a sole holder has no other mapping to sync)
        let stale_possible =
            Self::stale_possible(vmo, (no_hit, inherits), (copies, holder_flushes));
        // (OD285 (3): a logger that cannot remember this family is refused before anything is taken, as for no room in the log)
        if stale_possible && self.copy_state & OWE_REFUSED != 0 {
            return Err(FaultError::NoMemory);
        }
        // (room for the log entry before anything is taken: only a page that is logged needs it, so a family that never copies holds no log)
        if stale_possible {
            self.log_room().map_err(|_| FaultError::NoMemory)?;
        }
        Ok(stale_possible)
    }

    /// The new frame of `page_make` takes the inherited frame's contents, or is zeroed. A frame of its own (KT13).
    #[inline(never)]
    fn fill_page<M: PhysMem>(mm: &mut Mm<M>, copy_from: Option<Pfn>, pfn: Pfn) {
        match copy_from {
            Some(from) => copy_frame(mm, from, pfn),
            None => mm.mem.zero_frame(pfn),
        }
    }

    /// A page nobody has, in a family that has a pager: the pager is asked for it (`Some(Err)`), or, STR16, it is a page of the file VMO itself that the kernel zero-fills, made by the fault with the
    /// page's charge and not by `page_make` alone, which charges nothing (`Some(Ok(Zero))`); `None`: no pager is involved. A frame of its own (KT13).
    #[inline(never)]
    fn absent_page_answer(
        &mut self,
        found: &ChainStep,
        id: u64,
    ) -> Option<Result<PageFound, FaultError>> {
        if let Some(e) = self.need_fault(found) {
            return Some(Err(e));
        }
        self.zero_fills_here(found, id)
            .then_some(Ok(PageFound::Zero))
    }

    /// STR16: did the climb end at a page of VMO `id` itself (the file VMO a pager made, not a child that reads through it) that the kernel zero-fills? A frame of its own (KT13).
    #[inline(never)]
    fn zero_fills_here(&self, found: &ChainStep, id: u64) -> bool {
        let ChainStep::Found {
            entry: Entry::None,
            pager: (node, page),
            ..
        } = *found
        else {
            return false;
        };
        node == id && self.vmo(id).is_some_and(|v| v.zero_filled(page))
    }

    /// STR16: the fault (or kernel copy) on a page of a file VMO a pager made that the kernel zero-fills: **a page the kernel makes, charged and recorded like any other of a file**, in one section,
    /// and the pager is asked nothing. A load maps it read-only, a store owns it (dirty).
    #[inline(never)]
    fn zero_fill_page<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        jobs: &mut dyn JobsAt,
        (id, page): (u64, u64),
        (write, actor): (bool, Option<JobId>),
    ) -> Result<Pg, FaultError> {
        // (the charges of this section are made by design, amendment item 6 and the owner's ruling of STR16: a hole is a page the kernel makes, and the job of the VMO (or the writer) pays for it and for
        // its index leaf, as for a page a supply brings. They are counted with a stack's growth, not as a fault's charge (`debug_stat` 265, OD224 (2)): that counter is for a fault that charges by accident)
        // (a store that only waits for its grant makes nothing, and does not enter the ledger's gate: the bracket is opened after the grant check)
        if write {
            self.zero_fill_grant(id, page)?;
        }
        let mark = jobs.growth_begin();
        let made = if write {
            self.zero_fill_store(mm, jobs, (id, page), actor)
        } else {
            self.zero_fill_load(mm, jobs, (id, page))
        };
        jobs.growth_end(mark);
        let pfn = made?;
        Ok(Pg::Got {
            pfn,
            own: write,
            holder: Some((id, page)),
        })
    }

    /// A **read** of a page the kernel zero-fills: a kernel supply of a zero page, charged one page to the VMO's job as `supply_page` charges (amendment item 6: a clean page of a pager's VMO is the
    /// VMO's job's), clean, with no mark, mapped read-only. It goes through `page_make`, so a PRIVATE child that read the page before (the shared zero frame) is logged as a mapping of an older
    /// version. A refusal (`Quota`, `NoMemory`) changes nothing. A frame of its own (KT13).
    #[inline(never)]
    fn zero_fill_load<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        jobs: &mut dyn JobsAt,
        (id, page): (u64, u64),
    ) -> Result<Pfn, FaultError> {
        let v = self.vmo(id).ok_or(FaultError::VmoGone)?;
        let (job, inherits) = (v.job, v.parent.is_some());
        jobs.ledger()
            .charge(job, Resource::Pages, 1)
            .map_err(|e| Self::fault_error_of(Self::refusal(e)))?;
        match self.page_make(mm, jobs, id, page, None, inherits) {
            Ok((pfn, _)) => {
                if let Some(mut v) = Self::vmo_in(&mut self.slots, id) {
                    v.charge = v.charge.saturating_add(1);
                }
                Ok(pfn)
            }
            Err(e) => {
                jobs.ledger().credit(job, Resource::Pages, 1);
                Err(e)
            }
        }
    }

    /// A **store** into a page the kernel zero-fills, in this order: (1) the grant, for a trapped VMO (checked by `zero_fill_page` before this, `admits_dirty`, else the grant's need, as `pager_page` has it); (2) the charge, to the writer or
    /// to the VMO's job (`file_pages_charge`, as a page a write grows); (3) the zeroed frame; (4) the payer recorded (`pay_core`, with the page as made); (5) the page dirty. A refusal undoes what the
    /// section did. A frame of its own (KT13).
    #[inline(never)]
    fn zero_fill_store<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        jobs: &mut dyn JobsAt,
        (id, page): (u64, u64),
        actor: Option<JobId>,
    ) -> Result<Pfn, FaultError> {
        let paid = self.zero_fill_charge(jobs, id, actor)?;
        self.zero_fill_make(mm, jobs, (id, page), (actor, paid))
    }

    /// Steps 3 to 5 of `zero_fill_store`: the zeroed frame, the payer and the dirty page; a refusal gives back the frame and the charge. A frame of its own (KT13).
    #[inline(never)]
    fn zero_fill_make<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        jobs: &mut dyn JobsAt,
        (id, page): (u64, u64),
        (actor, paid): (Option<JobId>, (u64, JobId)),
    ) -> Result<Pfn, FaultError> {
        let log = self.log_mark();
        let pfn = match self.zero_fill_frame(mm, jobs, (id, page)) {
            Ok(pfn) => pfn,
            Err(e) => {
                self.file_pages_credit(jobs, id, paid);
                return Err(e);
            }
        };
        self.zero_fill_finish(mm, jobs, (id, page), (actor, paid, log))?;
        Ok(pfn)
    }

    /// Step 1 of `zero_fill_store`: a store to a page of a trapped VMO that is neither dirty nor granted waits for the server's grant. A frame of its own (KT13).
    #[inline(never)]
    fn zero_fill_grant(&mut self, id: u64, page: u64) -> Result<(), FaultError> {
        let v = self.vmo(id).ok_or(FaultError::VmoGone)?;
        if v.has_pager() && !v.committed.admits_dirty(page) {
            return Err(self.grant_fault(id, page));
        }
        Ok(())
    }

    /// Steps 4 and 5 of `zero_fill_store`: the payer recorded and the page dirty; on a refusal the frame and the charge are undone. A frame of its own (KT13).
    #[inline(never)]
    fn zero_fill_finish<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        jobs: &mut dyn JobsAt,
        (id, page): (u64, u64),
        (actor, paid, log): (Option<JobId>, (u64, JobId), LogMark),
    ) -> Result<(), FaultError> {
        if let Err(e) = self.zero_fill_pay(jobs, (id, page), actor) {
            self.log_unwind(log);
            self.zero_fill_undo(mm, jobs, (id, page), paid);
            return Err(e);
        }
        self.mark_dirty(id, page);
        Ok(())
    }

    /// Step 2 of `zero_fill_store`: the page's charge. A frame of its own (KT13).
    #[inline(never)]
    fn zero_fill_charge(
        &mut self,
        jobs: &mut dyn JobsAt,
        id: u64,
        actor: Option<JobId>,
    ) -> Result<(u64, JobId), FaultError> {
        self.file_pages_charge(jobs, id, &[Planned::Make(None)], actor)
            .map_err(Self::fault_error_of)
    }

    /// Step 3: the zeroed frame, in the index (`page_make`, which logs a copy a PRIVATE child may still show as the shared zero frame). A frame of its own (KT13).
    #[inline(never)]
    fn zero_fill_frame<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        jobs: &mut dyn JobsAt,
        (id, page): (u64, u64),
    ) -> Result<Pfn, FaultError> {
        let inherits = self.vmo(id).is_some_and(|v| v.parent.is_some());
        self.page_make(mm, jobs, id, page, None, inherits)
            .map(|(pfn, _)| pfn)
    }

    /// The undo of steps 2 and 3 when step 4 is refused: the frame goes back and the charge with it. A frame of its own (KT13).
    #[inline(never)]
    fn zero_fill_undo<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        jobs: &mut dyn JobsAt,
        (id, page): (u64, u64),
        paid: (u64, JobId),
    ) {
        if let Some(mut v) = Self::vmo_in(&mut self.slots, id) {
            if let Some(f) = v.take_frame(jobs, page) {
                let _ = mm.db.dec(f);
            }
        }
        self.file_pages_credit(jobs, id, paid);
    }

    /// Step 4 of `zero_fill_store`: the payer of the page the kernel made. A frame of its own (KT13).
    #[inline(never)]
    fn zero_fill_pay(
        &mut self,
        jobs: &mut dyn JobsAt,
        (id, page): (u64, u64),
        actor: Option<JobId>,
    ) -> Result<(), FaultError> {
        let planned = [Planned::Make(None)];
        self.pay_core(jobs, id, page, (Some(&planned), 1, actor))
            .map_err(Self::fault_error_of)
    }

    /// The second half of `page_for`: a new frame for `page` of VMO `id` (its page is paid for already), zeroed or a copy of the inherited frame
    /// `hit` names, and logged when other mappings may show an older version. A frame of its own (KT13).
    #[allow(clippy::too_many_arguments)]
    // INVARIANT: `page_for`'s inputs, and what `page_found` found
    #[inline(never)]
    fn page_make<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        jobs: &mut dyn JobsAt,
        id: u64,
        page: u64,
        hit: Option<Hit>,
        inherits: bool,
    ) -> Result<(Pfn, bool), FaultError> {
        let copy_from = match hit {
            Some(Hit::Frame(pfn, _)) => Some(pfn),
            _ => None,
        };
        let stale_possible = self.log_gate(id, (hit.is_none(), inherits, copy_from.is_some()))?;
        let mut vmo = Self::vmo_in(&mut self.slots, id).ok_or(FaultError::VmoGone)?;
        let pfn = vmo.new_page(mm, jobs, page)?;
        drop(vmo);
        // (T324: a frame the swap-out sweep may take, once swap is attached)
        if crate::swap::on() {
            self.set_bit(F_SWAP_DUE, true);
        }
        if stale_possible {
            self.log_copy(id, page);
        }
        Self::fill_page(mm, copy_from, pfn);
        Ok((pfn, true))
    }
}

/// What `Vmos::page_found` found.
enum PageFound {
    /// STR16: the page is one of the file VMO's own that the kernel zero-fills (`Vmos::zero_fill_page`).
    Zero,
    /// The frame to map, whether the VMO owns it, and the node and page that hold it (none for the shared zero frame).
    Done(Pfn, bool, Option<(u64, u64)>),
    /// A new frame is to be made: what the lookup found, and whether the VMO inherits.
    Make(Option<Hit>, bool),
    /// The climb, or the scan of a takeover, spent its slice: nothing was changed (`Resume` has the cursor).
    More,
}

/// What `Vmos::page_for` gave: the frame, whether the VMO owns it and the node and page that hold it (`Vmos::touch_at`'s), or that the slice of the climb ended
/// before anything changed.
enum Pg {
    Got {
        pfn: Pfn,
        own: bool,
        holder: Option<(u64, u64)>,
    },
    More,
}

/// What one round of a fault did (`AddressSpace::fault_round`).
enum Round {
    /// The page is mapped (or was).
    Mapped(MappedPages),
    /// The region went since the lookup: look the fault up again.
    Again,
    /// The climb for the page spent its slice before anything was changed: the family's section ends, and the fault goes on from `Resume`.
    More,
}

/// What `Vmos::takeover_scan` found.
enum Takeover {
    /// No other node sees the frame: the node and page that hold it.
    Source(u64, u64),
    /// Some other node sees it (or the frame cannot be taken over).
    No,
    /// The slice of the scan ended.
    More,
}

/// Copy the 4 KiB frame `from` to `to` (a write to a page the writer only inherited).
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: frame numbers are below 2^52, so `pfn << 12` and the word offsets below 4096 do not overflow
pub fn copy_frame<M: PhysMem>(mm: &mut Mm<M>, from: Pfn, to: Pfn) {
    for w in 0..PAGE_SIZE / 8 {
        let v = mm.mem.read_u64((from << 12) + w * 8);
        mm.mem.write_u64((to << 12) + w * 8, v);
    }
}

/// Pages a fault mapped (the faulting page and the committed ones around it): flush `first..=last`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MappedPages {
    pub first: u64,
    pub last: u64,
    /// How many translations this fault replaced (a write to a page the VMO only inherited, MM8): another hart may still cache the
    /// read-only one, so when this is not 0 the caller shoots them down on every hart, not only here.
    pub replaced: u64,
    /// How many of the pages this fault mapped are executable (PL7): the caller must make the instruction caches of every hart agree with
    /// memory before the thread runs them (`fence.i` here and on the other harts) when this is not 0. A page that was already mapped is not
    /// counted: a spurious fault maps nothing.
    pub exec: u64,
}

/// Fault-around works inside a window of this many pages (64 KiB), aligned (KERNEL-V1-SPEC 4.5): at most 15 neighbours.
pub const FAULT_AROUND_WINDOW_PAGES: u64 = 16;

/// How many of the latest table frees a space remembers the range of (`prune_ring`, T372).
pub const PRUNE_RING: usize = 8;

/// One free of page tables (`release_tables_flushed`): its number (the space's `prune_gen` after it) and the pages `[lo, hi)` the tables it freed may
/// have covered, as page numbers (a user page number fits 32 bits).
#[derive(Clone, Copy, Debug, Default)]
struct PruneRec {
    gen: u32,
    lo: u32,
    hi: u32,
}

/// What one region holds in the two maps that list it (`job::REGION_RECORD_BYTES`): its entry in its space's map of regions and its entry in
/// its VMO's list of mappings, each at most `fmap::entry_bytes` of its type.
pub const REGION_ENTRIES_BYTES: u64 =
    crate::fmap::entry_bytes(core::mem::size_of::<(u64, Region)>()).saturating_add(
        crate::fmap::entry_bytes(core::mem::size_of::<((u64, u64), MapRef)>()),
    );

/// A region's permissions in a byte (read 1, write 2, execute 4, user 8): two of them and the region's flags are what keeps a `Region` from growing a word (it is 72 bytes: since VID1 the VMO is a `VmoRef`, 16, where it was a
/// bare id, and since DL10 it keeps its `FrozenView`, 8; `REGION_ENTRIES_BYTES` is 664: measured, the size class of a chunk of its map is VID1's).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct PermBits(u8);

impl PermBits {
    fn new(p: Perms) -> Self {
        PermBits(
            u8::from(p.read)
                | u8::from(p.write) << 1
                | u8::from(p.exec) << 2
                | u8::from(p.user) << 3,
        )
    }
    fn get(self) -> Perms {
        Perms {
            read: self.0 & 1 != 0,
            write: self.0 & 2 != 0,
            exec: self.0 & 4 != 0,
            user: self.0 & 8 != 0,
        }
    }
}

// (a region holds its VMO's `VmoRef`, id and uid (OD415), and its view of a frozen image (DL10), so it is 72 bytes, not the 56 it was, and `REGION_RECORD_BYTES` follows from the types)
const _: () = assert!(core::mem::size_of::<Region>() <= 72);
// (a VMO is 384 bytes since STR18, 376 before: every VMO has a content size (`content`, `modified_ns`, `content_gen`, the FILE flag), which used to live in the file record that most VMOs never had; `leaf_floor` and the two `hidden_*_paid` counts are four bytes each (`Cnt`) to pay for most of it, so that the slot the table builds in a frame of its own stays under the stack-frame bound (KT13: 512 bytes, 504 before); `out_file` and the `Option<Link>` niche made room for the file a private copy is counted in, T390; `record_bytes` holds the charge, which the slot does not change: `VMO_RECORD_BYTES` is the same)
const _: () = assert!(core::mem::size_of::<Vmo>() <= 384);

struct Region {
    pages: u64,
    vmo: VmoRef,
    /// The koid of the VMO's **object**, the one whose handle `process_map` was given (T208, `process_map_info`'s fifth word; CNT1: never reused): the mapping
    /// knows its VMO as the world outside the kernel names it, and the store's id (which a holder of INSPECT on a process has no handle for) is not shown. 0 for a
    /// mapping the kernel made itself from a VMO that has no object (a program image, a stack): `process_map_info` says 0. One VMO has one object (or none), so
    /// two regions of one VMO agree, and a merge needs no check of it.
    koid: u64,
    vmo_page: u64,
    perms: PermBits,
    /// What the mapping may be raised to (`process_protect`): read, write if the VMO handle had WRITE when it was mapped, execute if it had
    /// EXECUTE (MM7). Never more than the rights the mapper held.
    max_perms: PermBits,
    /// Which incarnation of the region this is: a number from the address space's counter, never reused, so a fault that looked the region up
    /// and later finds a region with another number (or none) at that start knows it was unmapped (and maybe replaced) meanwhile.
    gen: u64,
    /// Being unmapped in chunks (`unmap_begin`): a fault on it is `NoRegion`, a protect or a merge leaves it alone, `find_gap` and a map see it as
    /// occupied, until `unmap_step` has taken its last page and removed it. The kind bit of `held` (NR5): a region with `held != 0` is dying (an unmap's) or
    /// replacing (a replacement's).
    dying: bool,
    /// The key of the VMO's family (`Vmos::family_key`, T305 B): the kernel reaches the family's lock from it with no lookup in the store, so a fault
    /// takes no store lock (KERNEL-V1-SPEC 4.3). The region's reference on its VMO keeps the family alive while the region is there.
    fam: u64,
    /// The call that holds the region (NR5): the token of the operation (`AddressSpace::op_begin`) that marked it, 0 for none. With `dying` it is an unmap's mark;
    /// without, a replacement's (`process_map` with REPLACE, T306): the region is still the mapping a fault sees (a sibling reads the old contents until the
    /// replacement is made, never a hole), but its translations are being cleared in steps, and a fault that needs a page of it **waits for the replacement's end**
    /// (`AddressSpace::fault_lookup`, NR6: the range is reserved, so nothing maps a page there while it is cleared). A replacement swaps or puts back only the regions it marked. A call that meets a held region
    /// looks the token up in the space's operations: a **live** one is a call under way, which the refused call waits for; one with no live operation (`OP_ORPHAN`,
    /// or the token of an operation that ended: its unmapper was killed) is an orphan, which an unmap goes on over as over any dying region and a replacement adopts.
    held: u32,
    /// What kind of mapping this is (`Shape`): a LARGE VMO's (T318), a grow-down one (KLIM4). In a byte of its own so that the record does not grow a word.
    shape: Shape,
    /// Where the mapping lies in its family's frozen image, if it maps one (DL10): what its faults read with no family lock.
    frozen: FrozenView,
}

impl Region {
    /// Held by a replacement (a region with `held` and not `dying`).
    fn is_replacing(&self) -> bool {
        self.held != 0 && !self.dying
    }
}

/// The two kinds of mapping a `Region` may be besides the plain one, in a byte (so that a region does not grow a word):
/// * LARGE (T318): the region maps a LARGE VMO; its protect, unmap and replace cut only at block boundaries, and it does not merge across one that is not.
/// * GROWS (KLIM4, `abi::map_flags::GROWSDOWN`): its VMO is a RESERVE one, and a fault on a page of it that is not committed commits the `STACK_GROW_PAGES`
///   pages that hold it instead of ending the process. A split gives both halves the flag; a merge needs both to agree (the shapes are equal).
///
/// and, in the third bit, whether the mapping **was ever writable** (DL3, OD423: a job under the code-creation policy may not raise such a mapping to execute,
/// `Perms` of a region cannot say it: a protect to read-only forgets the write). Set when the region is made writable or made from one that was; it is never cleared.
/// A split gives both halves the bit, and a merge keeps it if either half has it (it is a "may": regions that differ only in it merge).
#[derive(Clone, Copy, PartialEq, Eq)]
struct Shape(u8);

impl Shape {
    fn of(large: bool, grows: bool, written: bool) -> Shape {
        Shape(u8::from(large) | u8::from(grows) << 1 | u8::from(written) << 2)
    }
    fn new(large: bool, grows: bool) -> Shape {
        Shape(u8::from(large) | u8::from(grows) << 1)
    }
    /// The same shape, with the "was ever writable" bit set when `written` (it is never cleared by this).
    fn with_written(self, written: bool) -> Shape {
        Shape(self.0 | u8::from(written) << 2)
    }
    fn written(self) -> bool {
        self.0 & 4 != 0
    }
    /// Are the two the same kind of mapping (LARGE, grows), whether either has been written or not?
    fn same_kind(self, other: Shape) -> bool {
        (self.0 | 4 | 8) == (other.0 | 4 | 8)
    }
    /// Set in the fifth bit when the region was made from a File of its VMO (STR7): the file's `outside` counts it, so a merge needs both halves to agree (it is part of the kind).
    fn viewed(self) -> bool {
        self.0 & 16 != 0
    }
    fn with_viewed(self, on: bool) -> Shape {
        Shape(self.0 & !16 | u8::from(on) << 4)
    }
    /// Set in the fourth bit while a replacement holds a region it **adopted** from a killed unmapper (an orphan: it was dying); its abort makes it an orphan again.
    fn adopted(self) -> bool {
        self.0 & 8 != 0
    }
    fn with_adopted(self, on: bool) -> Shape {
        Shape(self.0 & !8 | u8::from(on) << 3)
    }
    fn large(self) -> bool {
        self.0 & 1 != 0
    }
    fn grows(self) -> bool {
        self.0 & 2 != 0
    }
}

/// How many table frames a space holds for its regions, shared between the space and the cell that holds it (see `AddressSpace::tables`). The cell's side
/// can only read it (`get`): every write is made in this module, by the space.
#[derive(Clone, Default)]
pub struct TableCount(alloc::sync::Arc<core::sync::atomic::AtomicU64>);

impl TableCount {
    /// The count now.
    pub fn get(&self) -> u64 {
        self.0.load(core::sync::atomic::Ordering::Relaxed)
    }

    /// Which count this is (its address: two clones of one count have the same, and a test can keep it without holding a clone).
    pub fn addr(&self) -> usize {
        alloc::sync::Arc::as_ptr(&self.0) as usize
    }

    /// Holders of the count: its cell, the space in it, and a caller making another.
    fn holders(&self) -> usize {
        alloc::sync::Arc::strong_count(&self.0)
    }

    fn add(&self, n: u64) {
        self.0.fetch_add(n, core::sync::atomic::Ordering::Relaxed);
    }

    fn set(&self, n: u64) {
        self.0.store(n, core::sync::atomic::Ordering::Relaxed);
    }
}

/// What an operation on a range of an address space is (NR5): the two calls that hold a range off for their length.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpKind {
    /// `process_unmap`: its regions are dying until its steps have taken them.
    Unmap,
    /// `process_map` with REPLACE: its regions are replacing until its swap or its abort.
    Replace,
}

/// The token of a mark that no operation holds: a region of an unmap that nobody waits for (the kernel's own, the host tests'), or one a killed unmapper left and a
/// replacement's abort gave back. It is never the token of an operation (`SpaceOps::begin` skips it), so the region is an orphan.
pub const OP_ORPHAN: u32 = u32::MAX;

/// One call in flight on a range of the space (NR5): the thread that runs it (the one a refused call lends its priority to), whether it has ended, and the head of the
/// list of threads it holds off (`klock::waitlist::WaitList`, under the space's `AS` lock). An operation that has ended takes no more sleepers; it goes when its
/// list is empty (`AddressSpace::op_release`).
struct Op {
    token: u32,
    kind: OpKind,
    tid: crate::sched::Tid,
    ended: bool,
    sleepers: crate::pager::WaitHead,
}

/// The operations in flight on one address space, sorted by token: a lookup is a binary search. Bounded by the calls that are in an unmap or a REPLACE of the space
/// at once; each is made room for (`try_reserve`) and charged to the space's job as a region's record is (`op_begin`), before the call changes anything.
struct SpaceOps {
    ops: alloc::vec::Vec<Op>,
    /// The ranges the live REPLACEs reserve (NR6): `(start, end, token)`, sorted by `start`. The ranges of two live REPLACEs never overlap (a REPLACE that meets one waits
    /// for it), so a lookup of "does `[a, b)` overlap one" is one binary search. Room is made at `op_begin`, so the insert at the begin cannot fail. Empty when no
    /// REPLACE is live, and the common map looks at nothing then.
    reserved: alloc::vec::Vec<(u64, u64, u32)>,
    /// The token the next operation tries first (never 0 or `OP_ORPHAN`).
    next: u32,
}

/// What one operation's record is charged in kernel bytes (OD201).
const _OP_RECORDS_ARE_NOT_CHARGED: () = (); // (NR5: an operation is one call of one thread, and the thread's record is charged: `THREAD_RECORD_BYTES`)

impl SpaceOps {
    const fn new() -> SpaceOps {
        SpaceOps {
            ops: alloc::vec::Vec::new(),
            reserved: alloc::vec::Vec::new(),
            next: 1,
        }
    }

    fn find(&self, token: u32) -> Result<usize, usize> {
        self.ops.binary_search_by_key(&token, |o| o.token)
    }

    fn get(&self, token: u32) -> Option<&Op> {
        self.find(token).ok().and_then(|i| self.ops.get(i))
    }

    fn get_mut(&mut self, token: u32) -> Option<&mut Op> {
        self.find(token).ok().and_then(|i| self.ops.get_mut(i))
    }

    /// The token of the REPLACE whose reserved range overlaps `[start, end)`, if there is one: nothing when no REPLACE is live.
    fn reservation(&self, start: u64, end: u64) -> Option<u32> {
        self.reservation_of(start, end).map(|(_, t)| t)
    }

    /// The end and the token of the reserved range that overlaps `[start, end)` (`reservation`, and where a placement can go on from).
    fn reservation_of(&self, start: u64, end: u64) -> Option<(u64, u32)> {
        if self.reserved.is_empty() {
            return None;
        }
        // (sorted and disjoint: the last range that starts below `end` is the only one that can reach `start`)
        let i = self.reserved.partition_point(|e| e.0 < end);
        let (_, e, t) = *self.reserved.get(i.checked_sub(1)?)?;
        (e > start).then_some((e, t))
    }
}

/// A page table plus the regions that say what its holes mean.
pub struct AddressSpace<F: PageTableFormat = Sv39> {
    table: PageTable<F>,
    regions: crate::fmap::FMap<u64, Region>,
    /// The generation the next region gets (see `Region::gen`).
    next_gen: u64,
    /// Translations a copy-on-write fault replaced since the last `take_replaced` (MM8): other harts may still cache the old, read-only ones.
    replaced: u64,
    /// The plan of a grow-down fault's batch commit, kept between the slices of the fault (VID4, OD424; empty, or one: the key of the batch it is for and the plan). The
    /// fault holds the address space throughout, so no other fault uses it; a plan for another batch is thrown away.
    grow_plan: alloc::vec::Vec<(GrowKey, PlanAt)>,
    /// Most regions this space may hold: the job's quota as the caller last set it (`set_region_limit`), never above `MAX_REGIONS` (PL8).
    region_limit: u32,
    /// The id the VMOs' lists of mappings know this space by (T207 ML1): unique among spaces, never reused (a counter), so a walker that has gone
    /// past one owner cannot meet it again.
    owner: u64,
    /// The table frames built for this space's regions (T297, OD192: `reserve_tables` builds and charges them when a region is mapped, exactly, and
    /// `release_tables` frees and credits them when it goes). The root is not among them. A touch of a mapped page never needs a frame for a table.
    /// (an atomic the space shares with the `AsCell` it lives in, which the frame audit reads without taking the space's lock, holding the memory locks:
    /// every change to it is made in a section that holds them, since it builds or frees frames. It is outside the locked value, so that no `&mut
    /// AddressSpace` aliases that read: `table_pages`, `TableCount`)
    tables: TableCount,
    /// The job whose kernel bytes pay for this space's region records (T297), or `None`: an unmetered space (the kernel's own, the host tests'). A
    /// metered space is also one whose tables are all charged: a fault that would build one is a kernel bug (`fault_map`).
    meter: Option<JobId>,
    /// The region records charged so far (at least `regions.len()`): a call that can make regions first `reserve_regions`, and `settle_regions` gives
    /// back what it did not use.
    region_paid: u32,
    /// Counts the times `release_tables` freed a table: a large mapping that builds its tables in slices with the lock let go between them (`ksys::tables_step`)
    /// finds out that some may be gone again.
    prune_gen: u32,
    /// The ranges of the latest `PRUNE_RING` of those frees (T372): free number `g` (the `prune_gen` after it) at `g % PRUNE_RING`. A plan whose tables were
    /// built in slices asks `pruned_in` whether a free since its last look touched the range it needs, in place of whether any table of the space went:
    /// at most `PRUNE_RING` records are read. Written and read only under the space's `AS` lock, as `prune_gen` is. Charged with the record
    /// (`PROCESS_RECORD_BYTES`).
    prune_ring: [PruneRec; PRUNE_RING],
    /// The main stack, `[start, end)` as the region that ended at the first thread's stack pointer was when the process started (`note_main_stack`, T208): the
    /// place ANYWHERE keeps `ANYWHERE_STACK_GAP_PAGES` away from, as page numbers (the user half is 2^27 pages); `(0, 0)` before the start (and for a stack that was not a
    /// region): the record is charged by its size (`PROCESS_RECORD_BYTES`), so it is kept small.
    main_stack: (u32, u32),
    /// The calls in flight on this space's ranges (NR5): an unmap or a REPLACE each, found by the token its regions carry (`Region::held`). Under the space's `AS`
    /// lock. A thread that a call holds off sleeps on the call's list and is woken by the call's end.
    ops: SpaceOps,
    /// The token of the operation whose range the last call refused with `Held` met (NR5): read by the caller, in the same hold of the space's lock.
    refused_by: u32,
    /// The pages whose translations this space has taken away or downgraded since the last [`AddressSpace::take_batch`] (T312, OD158 (1), TLB2):
    /// every path that writes an entry to less notes it here, and the shootdown that follows flushes exactly these, by the ASIDs the space ran under.
    /// Under the space's `AS` lock like the rest of it.
    batch: crate::unmapbatch::UnmapBatch,
}

/// The next owner id.
static NEXT_OWNER: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(OWNER_COUNTER_BASE);

/// Spaces made by `AddressSpace::new` take their owner id from a counter that starts here, far above any process id: the kernel gives a process's space
/// its process id (`set_owner`), and the walk of a VMO's mappings finds the process by it.
pub const OWNER_COUNTER_BASE: u64 = 1 << 48;

impl<F: PageTableFormat> AddressSpace<F> {
    /// An address space with a vacant table and no regions (the placeholder of a pooled cell, see `PageTable::vacant`).
    pub fn vacant() -> AddressSpace<F> {
        AddressSpace::new(PageTable::vacant())
    }

    /// `vacant` with the table counter given (the cell's own: a space vacated allocates nothing).
    pub fn vacant_in(tables: TableCount) -> AddressSpace<F> {
        AddressSpace::new_in(PageTable::vacant(), tables)
    }

    pub fn new(table: PageTable<F>) -> AddressSpace<F> {
        AddressSpace::new_in(table, TableCount::default())
    }

    /// `new` with the table counter given, which is a pooled cell's (`AsCell::counter`: making a process allocates nothing, and the cell reads the count).
    /// The count is not touched: for a vacant space (`vacant_in`) it is the one the space just taken out of the cell still shows (`AsCell::vacate`).
    /// A space that is going to be used starts its count again with `new_owned_in`.
    pub fn new_in(table: PageTable<F>, tables: TableCount) -> AddressSpace<F> {
        AddressSpace {
            table,
            regions: crate::fmap::FMap::new(),
            next_gen: 1,
            replaced: 0,
            grow_plan: alloc::vec::Vec::new(),
            region_limit: abi::limits::MAX_REGIONS as u32,
            owner: NEXT_OWNER.fetch_add(1, core::sync::atomic::Ordering::Relaxed),
            tables,
            meter: None,
            region_paid: 0,
            prune_gen: 0,
            prune_ring: [PruneRec {
                gen: 0,
                lo: 0,
                hi: 0,
            }; PRUNE_RING],
            main_stack: (0, 0),
            ops: SpaceOps::new(),
            refused_by: 0,
            batch: crate::unmapbatch::UnmapBatch::new(),
        }
    }

    /// This space's id in the VMOs' lists of mappings.
    pub fn owner(&self) -> u64 {
        self.owner
    }

    /// `set_owner` for a space that has no region yet (the host tests; the kernel builds with `new_owned_in`).
    pub fn set_owner_fresh(&mut self, owner: u64) {
        debug_assert!(self.regions.is_empty());
        self.owner = owner;
    }

    /// A space whose owner id is the process id from the start (a process being created): built in one expression, so that a debug build does not
    /// keep a second copy of the space on the stack of `process_create` (KT13: the deepest path in the system).
    ///
    /// `tables` is a pooled cell's counter (`AsCell::counter`), nobody else's: it starts again from 0 with the new space.
    pub fn new_owned_in(table: PageTable<F>, owner: u64, tables: TableCount) -> AddressSpace<F> {
        debug_assert!(
            tables.holders() <= 3,
            "a table counter is held by its cell, the space in it (vacant) and the caller"
        );
        tables.set(0);
        AddressSpace {
            table,
            regions: crate::fmap::FMap::new(),
            next_gen: 1,
            replaced: 0,
            grow_plan: alloc::vec::Vec::new(),
            region_limit: abi::limits::MAX_REGIONS as u32,
            owner,
            tables,
            meter: None,
            region_paid: 0,
            prune_gen: 0,
            prune_ring: [PruneRec {
                gen: 0,
                lo: 0,
                hi: 0,
            }; PRUNE_RING],
            main_stack: (0, 0),
            ops: SpaceOps::new(),
            refused_by: 0,
            batch: crate::unmapbatch::UnmapBatch::new(),
        }
    }

    /// Make the process id the owner id of this space (T207 PR 3d): a VMO's list of mappings then names processes. The mappings it has already
    /// (the loader's, made before the process id was drawn) are listed under the new id. Allocates nothing.
    pub fn set_owner(&mut self, vmos: &mut Vmos, owner: u64) {
        let old = self.owner;
        if old == owner {
            return;
        }
        for (&start, r) in self.regions.iter() {
            vmos.maps_rekey(r.vmo.id, (old, start), (owner, start));
        }
        self.owner = owner;
    }

    /// `set_owner` with each region's VMO reached through its family (T305 B).
    pub fn set_owner_in<M: PhysMem>(
        &mut self,
        mem: &mut dyn crate::vmofam::MemAccess<M>,
        owner: u64,
    ) {
        let old = self.owner;
        if old == owner {
            return;
        }
        for (&start, r) in self.regions.iter() {
            mem.fam_keyed(r.vmo, r.fam)
                .vmos
                .maps_rekey(r.vmo.id, (old, start), (owner, start));
        }
        self.owner = owner;
    }

    /// `split_at` with the VMO of the region that `va` falls in reached through its family (T305 B).
    pub fn split_at_in<M: PhysMem>(
        &mut self,
        mem: &mut dyn crate::vmofam::MemAccess<M>,
        va: u64,
    ) -> Result<(), RegionError> {
        let (vmo, key) = self.family_at(va).unwrap_or((VmoRef::NONE, 0));
        let s = mem.fam_keyed(vmo, key);
        self.split_at(s.vmos, va)
    }

    /// Begin an operation of `kind` run by thread `tid` on this space (NR5): made room for (`try_reserve`) before the call changes anything, not charged (it is one call of
    /// one thread). Returns its token, which the call's regions carry (`Region::held`). `TooMany` (NO_MEMORY): nothing changed.
    pub fn op_begin(&mut self, kind: OpKind, tid: crate::sched::Tid) -> Result<u32, RegionError> {
        let mut token = self.ops.next;
        // (at most one step per operation there is: each step passes one that has the token, and the two reserved values are skipped)
        loop {
            if token == 0 || token == OP_ORPHAN {
                token = 1;
            }
            match self.ops.find(token) {
                Ok(_) => token = token.wrapping_add(1),
                Err(_) => break,
            }
        }
        let at = self.ops.find(token).unwrap_or_else(|i| i);
        self.ops
            .ops
            .try_reserve(1)
            .map_err(|_| RegionError::TooMany)?;
        if kind == OpKind::Replace {
            // (NR6: the room for the range it reserves, made here because the begin inserts it in the same hold, so that insert cannot fail)
            self.ops
                .reserved
                .try_reserve(1)
                .map_err(|_| RegionError::TooMany)?;
        }
        self.ops.ops.insert(
            at,
            Op {
                token,
                kind,
                tid,
                ended: false,
                sleepers: crate::pager::WaitHead::new(),
            },
        );
        self.ops.next = token.wrapping_add(1);
        Ok(token)
    }

    /// `op_begin` for an unmap, which never fails for want of a record (NR5): a process at its limit can unmap to give memory back. The record is not charged (it is one
    /// call of one thread, whose record is), and the table keeps its room once made (a space makes its first slot with its first region, `map_region_obj`), so a
    /// second concurrent operation is the only one that allocates; if that finds no memory the unmap waits for an operation already there (`Held`) and goes again.
    /// `TooMany` only for a space with no operation and no slot (nothing was ever mapped in it: no memory for its first, and nothing to free).
    pub fn op_begin_unmap(&mut self, tid: crate::sched::Tid) -> Result<u32, RegionError> {
        match self.op_begin(OpKind::Unmap, tid) {
            // (a live operation is waited for: one that has ended only waits for its sleepers to be collected, and the unmapper would find it ended at once)
            Err(RegionError::TooMany) => match self
                .ops
                .ops
                .iter()
                .find(|o| !o.ended)
                .or(self.ops.ops.first())
            {
                Some(o) => {
                    self.refused_by = o.token;
                    Err(RegionError::Held)
                }
                None => Err(RegionError::TooMany),
            },
            r => r,
        }
    }

    /// The room for one more region, and for the space's first operation (NR5), made with its first region. A frame of its own (KT13).
    #[inline(never)]
    fn reserve_entry(&mut self) -> Result<(), RegionError> {
        self.regions.reserve(1).map_err(|_| RegionError::TooMany)?;
        if self.ops.ops.capacity() == 0 {
            self.ops
                .ops
                .try_reserve(1)
                .map_err(|_| RegionError::TooMany)?;
        }
        Ok(())
    }

    /// `token` if it names a live operation (begun, not ended): the call it names is under way. An orphan's token, or 0, names none.
    pub fn live_token(&self, token: u32) -> Option<u32> {
        (token != 0 && self.ops.get(token).is_some_and(|o| !o.ended)).then_some(token)
    }

    /// The live REPLACE whose range overlaps `[start, end)` (NR6): its token, and the refusal is recorded (`refused_by`) for the caller that waits for it. A frame of
    /// its own (KT13).
    #[inline(never)]
    fn reserved_by(&mut self, start: u64, end: u64) -> Option<u32> {
        let t = self.ops.reservation(start, end)?;
        // (a reservation outlives its REPLACE's swap or abort by no hold: its operation is live)
        debug_assert!(
            self.live_token(t).is_some(),
            "a range reserved by an operation that is not live"
        );
        let t = self.live_token(t)?;
        self.refused_by = t;
        Some(t)
    }

    /// REPLACE `token` reserves `[start, end)`, in the room `op_begin` made: nothing that begins after this maps, clones or faults a page of it until the REPLACE's
    /// swap or abort (`unreserve`).
    fn reserve_range(&mut self, start: u64, end: u64, token: u32) {
        let at = self.ops.reserved.partition_point(|e| e.0 < start);
        debug_assert!(
            self.ops.reserved.len() < self.ops.reserved.capacity(),
            "a reservation with no room made by its operation's begin"
        );
        debug_assert!(
            self.ops.reservation(start, end).is_none(),
            "a REPLACE reserved a range another holds"
        );
        self.ops.reserved.insert(at, (start, end, token));
    }

    /// The reservation that starts at `start` goes (the REPLACE's swap or its abort). A frame of its own (KT13).
    #[inline(never)]
    fn unreserve(&mut self, start: u64, token: u32) {
        let held = self.unreserve_if_held(start, token);
        debug_assert!(held, "a REPLACE took out a reservation it has not");
    }

    /// `unreserve`, for the abort that may follow a swap which took the reservation out and was then refused: whether it was held.
    #[inline(never)]
    fn unreserve_if_held(&mut self, start: u64, token: u32) -> bool {
        let found = self
            .ops
            .reserved
            .binary_search_by_key(&start, |e| e.0)
            .ok()
            .filter(|&i| self.ops.reserved.get(i).is_some_and(|e| e.2 == token));
        if let Some(i) = found {
            self.ops.reserved.remove(i);
        }
        found.is_some()
    }

    /// The thread that runs live operation `token` (what a refused call lends its priority to), `None` once it has ended or if there never was one.
    pub fn op_holder(&self, token: u32) -> Option<crate::sched::Tid> {
        self.ops.get(token).filter(|o| !o.ended).map(|o| o.tid)
    }

    /// The kind of operation `token`, if the space has it.
    pub fn op_kind(&self, token: u32) -> Option<OpKind> {
        self.ops.get(token).map(|o| o.kind)
    }

    /// Operation `token` has ended (its regions are cleared or given back, or its unmapper was killed): a call refused for it afterwards finds its regions orphans or
    /// gone, and joins no list. Whether the space had it. The sleepers it holds off are still on its list: [`AddressSpace::op_sleepers`] gives it, and
    /// [`AddressSpace::op_release`] drops the record when it is empty.
    pub fn op_end(&mut self, token: u32) -> bool {
        match self.ops.get_mut(token) {
            Some(o) => {
                o.ended = true;
                true
            }
            None => false,
        }
    }

    /// The head of operation `token`'s list of sleepers (live or ended). The caller wraps it in a `klock::waitlist::WaitList` for the length of its hold of the space.
    pub fn op_sleepers(&mut self, token: u32) -> Option<&mut crate::pager::WaitHead> {
        self.ops.get_mut(token).map(|o| &mut o.sleepers)
    }

    /// Drop the record of operation `token` once it has ended and holds no sleeper, and give its charge back. Whether it went.
    pub fn op_release(&mut self, token: u32) -> bool {
        let Ok(i) = self.ops.find(token) else {
            return false;
        };
        if !self
            .ops
            .ops
            .get(i)
            .is_some_and(|o| o.ended && o.sleepers.is_empty())
        {
            return false;
        }
        self.drop_op(i);
        true
    }

    /// An operation that was begun and then refused before it marked a region (a conflict, a refusal for room): its record goes with no sleeper, for none knew its token.
    pub fn op_cancel(&mut self, token: u32) {
        if let Ok(i) = self.ops.find(token) {
            debug_assert!(
                self.ops.ops.get(i).is_some_and(|o| o.sleepers.is_empty()),
                "a cancelled operation has sleepers"
            );
            self.drop_op(i);
        }
    }

    fn drop_op(&mut self, i: usize) {
        self.ops.ops.remove(i);
        // (the vector keeps its room: an unmap of a space that has regions finds a slot already made, so it never fails for one: `AddressSpace::op_begin_unmap`)
    }

    /// The operation whose range the last call refused with `Held` met (NR5); 0 if none.
    pub fn refused_by(&self) -> u32 {
        self.refused_by
    }

    /// `refused_by`, and forget it (NR6: a call that can be refused for a range a REPLACE reserves clears it before, and reads it after).
    pub fn take_refused_by(&mut self) -> u32 {
        core::mem::take(&mut self.refused_by)
    }

    /// The token of any operation the space still has (the teardown's: it ends every one and wakes what each holds off).
    pub fn op_first(&self) -> Option<u32> {
        self.ops.ops.first().map(|o| o.token)
    }

    /// `Held` if the range has a dying region and an unmap is still live (NR5): the mark is one word, and a second unmap took it over, so a region may look an orphan
    /// while a live unmap is still to clear it. The REPLACE waits for that unmap, as for any holder; once none is live every dying region in the range is an orphan.
    /// A frame of its own (KT13).
    #[inline(never)]
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: a region's range was checked when it was inserted
    fn held_by_live_unmap(&mut self, start: u64, end: u64) -> Result<(), RegionError> {
        let Some(t) = self.live_unmap() else {
            return Ok(());
        };
        let before = self
            .regions
            .range(..start)
            .next_back()
            .is_some_and(|(&s, r)| r.dying && s + r.pages * PAGE_SIZE > start);
        if before || self.regions.range(start..end).any(|(_, r)| r.dying) {
            self.refused_by = t;
            return Err(RegionError::Held);
        }
        Ok(())
    }

    /// The token of an unmap operation that is live (not ended), if any: a walk of the calls in flight, which are few (NR5).
    fn live_unmap(&self) -> Option<u32> {
        self.ops
            .ops
            .iter()
            .find(|o| !o.ended && o.kind == OpKind::Unmap)
            .map(|o| o.token)
    }

    /// How many operations are in flight (a test's look).
    pub fn ops_in_flight(&self) -> usize {
        self.ops.ops.len()
    }

    /// The error for a table at its limit: QUOTA when the limit is the job's (`set_region_limit` lowered it), TooMany when it is the backstop.
    fn region_full(&self) -> RegionError {
        if (self.region_limit as usize) < abi::limits::MAX_REGIONS {
            RegionError::Quota
        } else {
            RegionError::TooMany
        }
    }

    /// Set the most regions this space may hold (the job's quota: `Jobs::region_limit`); the hard backstop `MAX_REGIONS` caps it. A space already over it keeps its
    /// regions and can add none.
    pub fn set_region_limit(&mut self, limit: u64) {
        self.region_limit = u32::try_from(limit)
            .unwrap_or(u32::MAX)
            .min(abi::limits::MAX_REGIONS as u32);
    }

    /// The changes made to the space's translations since the last call, and forget them: the caller flushes them (`unmapbatch`) on every hart that
    /// ran the space **before** it drops the frames they freed. Empty when nothing was taken away.
    pub fn take_batch(&mut self) -> crate::unmapbatch::UnmapBatch {
        core::mem::take(&mut self.batch)
    }

    /// Is a change waiting for its flush (a test's look; the paths take the batch with `take_batch`)?
    pub fn batch_pending(&self) -> bool {
        !self.batch.is_empty()
    }

    /// The batch as it stands (the host tests compare it with the page table).
    pub fn batch(&self) -> &crate::unmapbatch::UnmapBatch {
        &self.batch
    }

    /// How many translations copy-on-write faults replaced since the last call, and forget them: the caller shoots down every hart's TLB
    /// when it is not 0 (a fault taken inside a kernel copy to user memory cannot do it itself).
    pub fn take_replaced(&mut self) -> u64 {
        core::mem::take(&mut self.replaced)
    }

    /// The table counter (shared with the cell that holds the space, `TableCount`).
    pub fn table_counter(&self) -> TableCount {
        self.tables.clone()
    }

    pub fn table(&self) -> &PageTable<F> {
        &self.table
    }

    /// Describe `pages` pages at `start` as a window onto `vmo` from `vmo_page`.
    /// Nothing is mapped until a fault asks for it.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: start + len was checked with checked_add and canonical-ness first; the end is canonical, so the products are small; `end - 1` cannot underflow because len > 0
    pub fn map_region(
        &mut self,
        vmos: &mut Vmos,
        start: u64,
        pages: u64,
        vmo: VmoRef,
        vmo_page: u64,
        perms: Perms,
    ) -> Result<(), RegionError> {
        self.map_region_max(vmos, start, pages, vmo, vmo_page, perms, perms)
    }

    /// `map_region` with the permissions the mapping may later be raised to (`max_perms`, at least `perms`).
    #[allow(clippy::too_many_arguments)] // INVARIANT: as `map_region`
    pub fn map_region_max(
        &mut self,
        vmos: &mut Vmos,
        start: u64,
        pages: u64,
        vmo: VmoRef,
        vmo_page: u64,
        perms: Perms,
        max_perms: Perms,
    ) -> Result<(), RegionError> {
        self.map_region_obj(vmos, start, pages, (vmo, 0, vmo_page), (perms, max_perms))
    }

    /// `map_region_max` for a VMO that has an object: `koid` is the koid of that object (`Region::koid`; 0: none), `(vmo, koid, vmo_page)`.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: as `map_region`
    pub fn map_region_obj(
        &mut self,
        vmos: &mut Vmos,
        start: u64,
        pages: u64,
        (vmo, koid, vmo_page): (VmoRef, u64, u64),
        (perms, max_perms): (Perms, Perms),
    ) -> Result<(), RegionError> {
        let end = Self::map_check(vmos, start, pages, vmo, vmo_page, perms)?;
        self.map_gate(start, end)?;
        // (KT9: the room for the entry before anything changes; no memory is `TooMany` as well, and reaches the caller as NO_MEMORY just the same)
        // (NR5: and the room for the first operation on the space, so that an unmap of what is mapped never fails for want of a record)
        self.reserve_entry()?;
        vmos.maps_reserve(vmo.id)
            .map_err(|_| RegionError::TooMany)?;
        // Overlap with the previous region or any region starting inside this one.
        if let Some((&s, r)) = self.regions.range(..=start).next_back() {
            if s + r.pages * PAGE_SIZE > start {
                return Err(RegionError::Overlap);
            }
        }
        if self.regions.range(start..end).next().is_some() {
            return Err(RegionError::Overlap);
        }
        // (the region holds a reference on its VMO until it goes: L15)
        vmos.retain(vmo.id).map_err(|_| RegionError::NoSuchVmo)?;
        self.insert_new(
            vmos,
            start,
            pages,
            (vmo, koid, vmo_page),
            (perms, max_perms),
        );
        self.next_gen = self.next_gen.saturating_add(1); // (a u64 counter: it does not wrap in any lifetime)
                                                         // (the room is there: `maps_reserve` above made it, and `vmos` is `&mut` to here, with nothing between that touches this VMO's list)
        vmos.maps_insert(
            vmo.id,
            (self.owner, start),
            MapRef::of(pages, vmo_page, perms.write, perms.exec),
            self.meter,
        )
        .reserved();
        Ok(())
    }

    /// `map_region_obj`'s entry in the map of regions, whose room is reserved. A frame of its own (KT13).
    #[inline(never)]
    fn insert_new(
        &mut self,
        vmos: &Vmos,
        start: u64,
        pages: u64,
        (vmo, koid, vmo_page): (VmoRef, u64, u64),
        (perms, max_perms): (Perms, Perms),
    ) {
        self.regions
            .insert_reserved(
                start,
                Region {
                    pages,
                    vmo,
                    koid,
                    vmo_page,
                    perms: PermBits::new(perms),
                    max_perms: PermBits::new(max_perms),
                    gen: self.next_gen,
                    dying: false,
                    fam: vmos.family_key(),
                    held: 0,
                    shape: Shape::of(vmos.is_large(vmo.id), false, perms.write),
                    frozen: vmos.frozen_view(vmo.id),
                },
            )
            .reserved();
    }

    /// The checks of `map_region_obj` that look at the space: a range a live REPLACE reserves is not mapped into (NR6: the caller waits for the REPLACE's end and is
    /// judged against what it leaves: `Held`), the region limit, and the region's record paid for. A frame of its own (KT13).
    #[inline(never)]
    fn map_gate(&mut self, start: u64, end: u64) -> Result<(), RegionError> {
        self.refused_by = 0;
        if self.reserved_by(start, end).is_some() {
            return Err(RegionError::Held);
        }
        if self.regions.len() >= self.region_limit as usize {
            return Err(self.region_full());
        }
        if self.region_unpaid() {
            debug_assert!(false, "a region made with its record not charged");
            return Err(RegionError::TooMany);
        }
        Ok(())
    }

    /// Make the region at `start` a grow-down one (`abi::map_flags::GROWSDOWN`, KLIM4): a fault on an uncommitted page of its VMO commits a batch instead of
    /// ending the process. `false` when no region starts there, or its VMO is not a RESERVE one (nothing is changed). Called with the space's lock held, right
    /// after the region was made and before any merge, so no fault sees it half made.
    pub fn set_growsdown(&mut self, vmos: &Vmos, start: u64) -> bool {
        match self.regions.get_mut(&start) {
            Some(r) if vmos.is_reserve(r.vmo.id) => {
                r.shape = Shape(r.shape.0 | 2);
                true
            }
            _ => false,
        }
    }

    /// A mapping made from a File is refused when the file of VMO `id` shows no holder outside its maker (STR7: the view's close came first and its last holder was told to the maker; a holder
    /// derived from a File is not added to a file that shows none, the count being read in the section that adds it): the reference the swap took is given back. Whether it was refused.
    #[inline(never)]
    fn view_refused<M: PhysMem>(&mut self, sec: &mut crate::vmofam::Sec<'_, M>, id: u64) -> bool {
        if sec.vmos.file_outside(id).unwrap_or(0) != 0 {
            return false;
        }
        let _ = sec.vmos.release(sec.mm, sec.jobs, id);
        self.settle_regions(sec.jobs);
        true
    }

    /// Mark the region at `start` as made from a File of its VMO (STR7): the file's `outside` counts it (and `exec_out`, `write_out` as its ceiling says) until the region goes, and a clone
    /// of it that shares the VMO is counted too. Called with the space's lock held, right after the region was made and before any merge (a merge needs both halves to agree). `false`
    /// (nothing changed, nothing counted) when no region starts there or its VMO has no content size.
    pub fn set_viewed(&mut self, vmos: &mut Vmos, start: u64) -> bool {
        let owner = self.owner;
        let Some(r) = self.regions.get_mut(&start) else {
            return false;
        };
        if r.shape.viewed() {
            return true;
        }
        if !vmos.maps_set_view(r.vmo.id, (owner, start), r.max_perms.get()) {
            return false;
        }
        r.shape = r.shape.with_viewed(true);
        true
    }

    /// The checks of `map_region_max` that need no region: the range (its end), the permissions, and the window onto the VMO. A frame of its own
    /// (KT13).
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: as `map_region`
    #[inline(never)]
    fn map_check(
        vmos: &Vmos,
        start: u64,
        pages: u64,
        vmo: VmoRef,
        vmo_page: u64,
        perms: Perms,
    ) -> Result<u64, RegionError> {
        if !start.is_multiple_of(PAGE_SIZE) {
            return Err(RegionError::Misaligned);
        }
        if !F::is_canonical(start) {
            return Err(RegionError::NonCanonical);
        }
        let len = pages
            .checked_mul(PAGE_SIZE)
            .filter(|&l| l > 0)
            .ok_or(RegionError::BadRange)?;
        let end = start.checked_add(len).ok_or(RegionError::BadRange)?;
        if !F::is_canonical(end - 1) || (start as i64) < 0 && (end - 1) as i64 >= 0 {
            return Err(RegionError::BadRange);
        }
        // (no access at all is a region's to have, T306: a guard page; never write with execute, M2)
        perms.validate_region().map_err(RegionError::BadPerms)?;
        // (the uid is compared: a holder's ref to a VMO that has gone, whose place another VMO has now, is no VMO)
        if vmos.uid(vmo.id) != Some(vmo.uid) {
            return Err(RegionError::NoSuchVmo);
        }
        let total = vmos.pages(vmo.id).ok_or(RegionError::NoSuchVmo)?;
        if vmo_page.checked_add(pages).is_none_or(|e| e > total) {
            return Err(RegionError::OutsideVmo);
        }
        Ok(end)
    }

    /// The lowest page-aligned address at or after `from` where `bytes` bytes fit between regions and inside
    /// `[lo, hi)`: the stack arena search (`thread_spawn`). `from` below `lo` starts at `lo`. `None` when no gap at or
    /// after `from` is big enough; callers wrap by asking again from `lo`.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: region addresses and sizes were checked when the regions were inserted (map_region): s + r.pages * PAGE_SIZE is below the canonical limit
    pub fn find_gap(&self, lo: u64, hi: u64, bytes: u64, from: u64) -> Option<u64> {
        if bytes == 0 || !bytes.is_multiple_of(PAGE_SIZE) || hi < lo {
            return None;
        }
        let mut at = from.max(lo).next_multiple_of(PAGE_SIZE);
        loop {
            // a region that starts before `at` may reach past it
            if let Some((&s, r)) = self.regions.range(..=at).next_back() {
                at = at.max(s + r.pages * PAGE_SIZE);
            }
            if at >= hi {
                return None;
            }
            for (&s, r) in self.regions.range(at..hi) {
                if s >= at.checked_add(bytes)? {
                    break;
                }
                at = at.max(s + r.pages * PAGE_SIZE);
            }
            let end = at.checked_add(bytes)?;
            if end > hi {
                return None;
            }
            // (NR6: a range a live REPLACE reserves, holes included, is not placed into: the search goes on past it, so a stack or an ANYWHERE mapping never waits for a
            // REPLACE for a place it did not need)
            match self.ops.reservation_of(at, end) {
                Some((reserved_end, _)) => at = reserved_end,
                None => return Some(at),
            }
        }
    }

    /// The VMO the region that contains `va` maps, and its family's key (`Vmos::family_key`): what a fault there needs to take its family's lock
    /// (T305 B). Under the space's lock, the region's reference keeps the family alive.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: as `region_perms_at`
    pub fn family_at(&self, va: u64) -> Option<(VmoRef, u64)> {
        let (&start, r) = self.regions.range(..=va).next_back()?;
        (va < start + r.pages * PAGE_SIZE).then_some((r.vmo, r.fam))
    }

    /// The mapping a futex word at `va` lies in (OF4): the VMO, its family's key, the first page of it the region maps, the region's start and what the region
    /// allows. `None` when no region covers `va` (or the region is being unmapped).
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: a region's start plus its size was checked when it was inserted
    pub fn futex_region(&self, va: u64) -> Option<FutexMap> {
        let (&start, r) = self.regions.range(..=va).next_back()?;
        (va < start + r.pages * PAGE_SIZE && !r.dying).then_some(FutexMap {
            vmo: r.vmo,
            fam: r.fam,
            vmo_page: r.vmo_page,
            start,
            perms: r.perms.get(),
        })
    }

    /// The address in this space of byte `offset` of VMO `vmo`, in a region that maps it **writable** (the word of a shared PI futex whose owner has
    /// died, found in a space that still maps it).
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: a region's pages and the VMO's offsets were checked when it was inserted; the address is inside the region
    pub fn address_of_writable(&self, vmo: VmoRef, offset: u64) -> Option<u64> {
        self.regions.iter().find_map(|(&start, r)| {
            (r.vmo == vmo
                && !r.dying
                && r.perms.get().write
                && offset >= r.vmo_page * PAGE_SIZE
                && offset < (r.vmo_page + r.pages) * PAGE_SIZE)
                .then(|| start + (offset - r.vmo_page * PAGE_SIZE))
        })
    }

    /// The permissions of the region covering `va`, if there is one (mapped yet or not).
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: a region's start plus its size was checked when it was inserted
    pub fn region_perms_at(&self, va: u64) -> Option<Perms> {
        let (&start, r) = self.regions.range(..=va).next_back()?;
        (va < start + r.pages * PAGE_SIZE && !r.dying).then_some(r.perms.get())
    }

    /// The region that contains `va`, or the first one above it (`process_map_info`'s walk), with its start.
    #[inline(never)] // KT13: the callers' frames are close to the limit, and the record is copied out through a pointer
    pub fn region_at_or_after(&self, va: u64) -> Option<RegionInfo> {
        let below = self.regions.range(..=va).next_back();
        if let Some((&s, r)) = below {
            if va < s.saturating_add(r.pages.saturating_mul(PAGE_SIZE)) && !r.dying {
                return Some(Self::info(s, r));
            }
        }
        self.regions
            .range(va..)
            .find(|(_, r)| !r.dying)
            .map(|(&s, r)| Self::info(s, r))
    }

    fn info(start: u64, r: &Region) -> RegionInfo {
        RegionInfo {
            start,
            pages: r.pages,
            vmo: r.vmo,
            koid: r.koid,
            vmo_page: r.vmo_page,
            perms: r.perms.get(),
            max_perms: r.max_perms.get(),
            grows: r.shape.grows(),
            written: r.shape.written(),
            viewed: r.shape.viewed(),
        }
    }

    /// Record the main stack: the region that ends at `sp` (or holds `sp - 1`), if there is one (`process_start`).
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: a region's pages were checked when it was mapped; `last` is below `sp`
    pub fn note_main_stack(&mut self, sp: u64) {
        let region = sp
            .checked_sub(1)
            .and_then(|last| self.region_at_or_after(last))
            .filter(|r| r.start < sp);
        self.main_stack = region
            .and_then(|r| {
                let (lo, end) = (r.start / 4096, (r.start + r.pages * 4096) / 4096);
                Some((u32::try_from(lo).ok()?, u32::try_from(end).ok()?))
            })
            .unwrap_or((0, 0));
    }

    /// The main stack's place `[start, end)` in bytes (`note_main_stack`).
    pub fn main_stack(&self) -> Option<(u64, u64)> {
        let (lo, end) = self.main_stack;
        (end > lo).then(|| (u64::from(lo) * 4096, u64::from(end) * 4096))
    }

    /// Does the region that starts at `start` map a LARGE VMO (`process_map_info`'s LARGE flag)? Not in `RegionInfo`: a record of the region is copied through
    /// several calls' frames (KT13), and the flag is read once.
    pub fn region_is_large(&self, start: u64) -> bool {
        self.regions.get(&start).is_some_and(|r| r.shape.large())
    }

    /// Does a live REPLACE reserve any of `[lo, hi)` (NR6: a hole of its range included)? A placement avoids it, so the map that follows does not wait for it.
    pub fn reserved_in(&self, lo: u64, hi: u64) -> bool {
        self.ops.reservation(lo, hi).is_some()
    }

    /// Does any region overlap `[lo, hi)`?
    pub fn has_region_in(&self, lo: u64, hi: u64) -> bool {
        Self::regions_in(&self.regions, lo, hi)
    }

    /// `has_region_in` over the regions alone (so that the table can be edited while it is asked).
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: a region's start plus its size was checked when it was inserted
    fn regions_in(regions: &crate::fmap::FMap<u64, Region>, lo: u64, hi: u64) -> bool {
        if let Some((&s, r)) = regions.range(..lo).next_back() {
            if s + r.pages * PAGE_SIZE > lo {
                return true;
            }
        }
        regions.range(lo..hi).next().is_some()
    }

    /// Build the page tables the pages `[start, start + pages)` will need, and charge them to `job`, exactly (T297, OD192), in kernel bytes that also
    /// take the machine's commit (`Jobs::charge_frames`, OD152): a region is mapped with the
    /// tables its pages are touched through already there, so that a touch cannot fail for want of a frame for one. Nothing changes on `Err`:
    /// `Quota` (the job's limit), `TooMany` (the machine's commit limit, or no frame: NO_MEMORY). The tables stay until `release_tables`.
    pub fn reserve_tables<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        jobs: &mut dyn JobsAt,
        job: JobId,
        start: u64,
        pages: u64,
    ) -> Result<(), RegionError> {
        self.reserve_tables_geo(mm, jobs, job, start, pages, None)
    }

    /// `reserve_tables` for a mapping of a LARGE VMO (T318): the slots `geo` says a block leaf maps get the tables down to level 1 and no level-0 table
    /// (that is what the job is charged for: a 64 MiB LARGE mapping at an aligned address costs its 32 slots' leaves in one level-1 table, not 32 level-0
    /// tables). `geo` describes the whole mapping, of which `[start, start + pages)` is the part (or all) built now.
    #[allow(clippy::too_many_arguments)] // INVARIANT: the space's three stores, the job, the range and the geometry
    pub fn reserve_tables_geo<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        jobs: &mut dyn JobsAt,
        job: JobId,
        start: u64,
        pages: u64,
        geo: Option<LargeGeo>,
    ) -> Result<(), RegionError> {
        let leaf = |base: u64| geo.is_some_and(|g| g.slot(base));
        let n = self.table.tables_missing_by(mm, start, pages, &leaf);
        if n == 0 {
            return Ok(());
        }
        // (kernel bytes to the job, and frames of the machine's commit: OD152)
        jobs.ledger().charge_frames(job, n).map_err(|e| {
            if e == crate::job::JobError::Exceeded {
                RegionError::Quota
            } else {
                RegionError::TooMany
            }
        })?;
        // (the tables built and counted in one frame operation, T311: the ledger's audit walks a space's tables and reads its count with `FRAME`
        // held, and finds them equal)
        let held = mm.db.frames_hold();
        let r = self.table.build_tables_by(mm, start, pages, &leaf);
        if let Ok(built) = r {
            self.tables.add(built);
            // (charged for `n`, built `built`: the difference is credited back, so that the job pays for the tables there are; the two are equal, the count and the build being one
            // hold of the space's lock)
            if built < n {
                jobs.ledger().credit_frames(job, n.saturating_sub(built));
            }
        }
        mm.db.frames_release(held);
        match r {
            Ok(_) => Ok(()),
            Err(_) => {
                jobs.ledger().credit_frames(job, n);
                Err(RegionError::TooMany)
            }
        }
    }

    /// Free the tables on the walks of `[start, start + pages)` that hold nothing and that no region needs, and credit `job` for them. Called when a region
    /// has gone (its pages are unmapped), with the range it covered. Allocates nothing. Returns how many tables went. The caller flushes after it
    /// (`release_tables_flushed` does it before the frames can be taken again).
    pub fn release_tables<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        jobs: &mut dyn JobsAt,
        job: JobId,
        start: u64,
        pages: u64,
    ) -> u64 {
        self.release_tables_flushed(mm, jobs, job, (start, pages), |_| {})
    }

    /// [`AddressSpace::release_tables`] with the flush inside the frame operation (TLB2, T312 review): `flush` runs, when any table went, after they are
    /// pruned and before the frame operation ends, so no hart can take a freed table's frame and write to it while another still reaches it through a cached
    /// walk (a ranged flush of the leaf entries that went need not have dropped the walks cached through the table). `flush` takes the space, to take its
    /// batch.
    pub fn release_tables_flushed<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        jobs: &mut dyn JobsAt,
        job: JobId,
        (start, pages): (u64, u64),
        flush: impl FnOnce(&mut Self),
    ) -> u64 {
        // (the ledger first, T311: the tables that go and their job's credit are seen by the ledger's audit, which shuts the ledger's gate, together; then
        // the tables pruned and counted in one frame operation, as `reserve_tables` builds them)
        let _ = jobs.ledger();
        let regions = &self.regions;
        let held = mm.db.frames_hold();
        let (n, widest) = self.table.prune_tables(mm, start, pages, &|lo, hi| {
            Self::regions_in(regions, lo, hi)
        });
        // (saturating: a miscount must not wrap into the audit)
        // (one writer at a time, under the memory locks: a load and a store)
        self.tables.set(self.tables.get().saturating_sub(n));
        if n > 0 {
            // (a table's frame is reusable at once, and a ranged flush need not drop the walks cached through it: the flush is by ASID, T312)
            self.batch.note_tables();
            flush(self);
        }
        mm.db.frames_release(held);
        if n > 0 {
            self.prune_gen = self.prune_gen.wrapping_add(1);
            self.note_prune(start, pages, widest);
            jobs.ledger().credit_frames(job, n);
        }
        n
    }

    /// The table frames this space holds for its regions, besides the root (all of them charged to its job).
    pub fn table_pages(&self) -> u64 {
        self.tables.get()
    }

    /// Make this space a process's: its region records are charged to `job` as kernel bytes from now on (`reserve_regions`, `settle_regions`), and its
    /// tables are all charged (`reserve_tables`), which `fault_map` checks in a debug kernel.
    pub fn set_meter(&mut self, job: JobId) {
        self.meter = Some(job);
    }

    /// Region records charged to the job and not yet given back (0 for an unmetered space).
    pub fn regions_paid(&self) -> u64 {
        u64::from(self.region_paid)
    }

    /// How many times a table was freed by `release_tables` (see `prune_gen`).
    pub fn prune_gen(&self) -> u32 {
        self.prune_gen
    }

    /// Remember that the free just counted (`prune_gen`) may have freed tables anywhere in the `pages` pages from `start`, widened to the span of the
    /// largest table that went (`widest` bytes: a table covers more than the pages asked). A frame of its own (KT13).
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
    // INVARIANT: the spans are powers of two; an index modulo PRUNE_RING is in the ring; user addresses are far below 2^64
    #[inline(never)]
    fn note_prune(&mut self, start: u64, pages: u64, span: u64) {
        debug_assert!(span.is_power_of_two(), "a table's span");
        let lo = start & !(span - 1);
        let hi = start.saturating_add(pages.saturating_mul(PAGE_SIZE));
        let hi = hi.saturating_add(span - 1) & !(span - 1);
        // (page numbers; the user half is 2^27 pages, a clamp keeps a wild range inside 32 bits)
        let page = |a: u64| (a / PAGE_SIZE).min(u64::from(u32::MAX)) as u32;
        self.prune_ring[self.prune_gen as usize % PRUNE_RING] = PruneRec {
            gen: self.prune_gen,
            lo: page(lo),
            hi: page(hi),
        };
    }

    /// The range `[lo, hi)` (addresses) the `gen`-th free of tables may have freed tables in, for a `gen` that `pruned_in` found in the ring (`since < gen <=
    /// prune_gen`, and `prune_gen - since <= PRUNE_RING`).
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
    // INVARIANT: an index modulo PRUNE_RING is in the ring; page numbers are below 2^32
    pub fn pruned_range(&self, gen: u32) -> (u64, u64) {
        let r = self.prune_ring[gen as usize % PRUNE_RING];
        debug_assert_eq!(r.gen, gen, "a free that the ring no longer holds");
        (u64::from(r.lo) * PAGE_SIZE, u64::from(r.hi) * PAGE_SIZE)
    }

    /// Whether a table may have been freed in `[lo, hi)` (addresses) since the space's `prune_gen` was `since`: `Some(true)` if a free of the ring since
    /// then covers any of it, `Some(false)` if none does (a free elsewhere does not matter), `None` if more than `PRUNE_RING` frees came (the ring no
    /// longer holds them all: the caller treats the plan as stale, which means that other threads freed at least that many tables meanwhile). At most
    /// `PRUNE_RING` records are read (T372).
    #[allow(clippy::arithmetic_side_effects)]
    // INVARIANT: the distance is at most PRUNE_RING; the generations wrap
    pub fn pruned_in(&self, since: u32, lo: u64, hi: u64) -> Option<bool> {
        let n = self.prune_gen.wrapping_sub(since);
        if n as usize > PRUNE_RING {
            return None;
        }
        Some((1..=n).any(|k| {
            let (a, b) = self.pruned_range(since.wrapping_add(k));
            a < hi && lo < b
        }))
    }

    /// Room, before anything changes, for `extra` more regions than there are: their records are charged to the space's job (all or nothing). `Quota`:
    /// the job's limit; `TooMany`: the machine's. Nothing for an unmetered space.
    pub fn reserve_regions(
        &mut self,
        jobs: &mut dyn JobsAt,
        extra: usize,
    ) -> Result<(), RegionError> {
        let Some(job) = self.meter else {
            return Ok(());
        };
        let want = (self.regions.len() as u64).saturating_add(extra as u64);
        if want <= u64::from(self.region_paid) {
            return Ok(());
        }
        let more = want.saturating_sub(u64::from(self.region_paid));
        jobs.ledger()
            .charge(
                job,
                Resource::KernelBytes,
                more.saturating_mul(crate::job::REGION_RECORD_BYTES),
            )
            .map_err(|e| {
                if e == crate::job::JobError::Exceeded {
                    RegionError::Quota
                } else {
                    RegionError::TooMany
                }
            })?;
        self.region_paid = u32::try_from(want).unwrap_or(u32::MAX);
        Ok(())
    }

    /// Give back the records of regions that are gone (the charge falls to the regions there are). Cannot fail.
    pub fn settle_regions(&mut self, jobs: &mut dyn JobsAt) {
        let Some(job) = self.meter else {
            return;
        };
        let have = u32::try_from(self.regions.len()).unwrap_or(u32::MAX);
        if self.region_paid > have {
            // (the room the map's vectors kept for the regions that went goes with their records, T254)
            self.regions.trim();
            jobs.ledger().credit(
                job,
                Resource::KernelBytes,
                u64::from(self.region_paid.saturating_sub(have))
                    .saturating_mul(crate::job::REGION_RECORD_BYTES),
            );
            self.region_paid = have;
        }
    }

    /// Whether a region can be made without a charge being made first (never for a metered space that has not reserved).
    fn region_unpaid(&self) -> bool {
        self.meter.is_some() && self.regions.len() as u64 >= u64::from(self.region_paid)
    }

    /// How many more regions an unmap or a protect of `[start, start + len)` would make (the splits at its edges).
    pub fn splits_for(&self, start: u64, len: u64) -> usize {
        match Self::range_end(start, len) {
            Ok(end) => self.splits_needed(start, end),
            Err(_) => 0,
        }
    }

    /// How many regions splitting at `start` and at `end` would add (0, 1 or 2): the room a range operation needs before it changes anything.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: a region's start plus its size was checked when it was inserted
    fn splits_needed(&self, start: u64, end: u64) -> usize {
        let inside = |va: u64| {
            self.regions
                .range(..=va)
                .next_back()
                .is_some_and(|(&s, r)| s != va && va < s + r.pages * PAGE_SIZE)
        };
        usize::from(inside(start)) + usize::from(inside(end))
    }

    /// Is there a region that starts exactly at `va`?
    pub fn has_region_at(&self, va: u64) -> bool {
        self.regions.contains_key(&va)
    }

    /// How many regions the address space has.
    pub fn region_count(&self) -> usize {
        self.regions.len()
    }

    /// Every region, in address order (tests and audits).
    pub fn regions_info(&self) -> alloc::vec::Vec<RegionInfo> {
        self.regions
            .iter()
            .map(|(&s, r)| Self::info(s, r))
            .collect()
    }

    /// The regions a call holds, in address order (tests and audits, NR5): each one's start, its pages, the token it carries and whether it is an unmap's (dying) mark.
    pub fn region_marks(&self) -> alloc::vec::Vec<(u64, u64, u32, bool)> {
        self.regions
            .iter()
            .filter(|(_, r)| r.held != 0)
            .map(|(&s, r)| (s, r.pages, r.held, r.dying))
            .collect()
    }

    /// Split the region that contains `va` in two at `va` (page aligned): both halves hold a reference on the VMO, keep the permissions and
    /// take fresh generations (a fault looked up before the split must look again). Nothing happens when `va` is at a region's start or
    /// in no region. `Err(TooMany)` when the table of regions is full.
    #[allow(clippy::arithmetic_side_effects)]
    // INVARIANT: va lies strictly inside the region, so the halves' page counts are positive and their sum is the old count
    pub fn split_at(&mut self, vmos: &mut Vmos, va: u64) -> Result<(), RegionError> {
        let Some((&start, r)) = self.regions.range(..=va).next_back() else {
            return Ok(());
        };
        if va == start || va >= start + r.pages * PAGE_SIZE {
            return Ok(());
        }
        if self.regions.len() >= self.region_limit as usize {
            return Err(self.region_full());
        }
        if self.region_unpaid() {
            debug_assert!(false, "a region split with its record not charged");
            return Err(RegionError::TooMany);
        }
        let lower_pages = (va - start) / PAGE_SIZE;
        let (vmo, vmo_page, perms, max_perms, pages, dying) =
            (r.vmo, r.vmo_page, r.perms, r.max_perms, r.pages, r.dying);
        let (held, adopted) = (r.held, r.shape.adopted());
        self.regions.reserve(1).map_err(|_| RegionError::TooMany)?;
        vmos.maps_reserve(vmo.id)
            .map_err(|_| RegionError::TooMany)?;
        vmos.retain(vmo.id).map_err(|_| RegionError::NoSuchVmo)?;
        self.split_insert(
            vmos,
            (start, va, lower_pages),
            (vmo, vmo_page, perms, max_perms, pages, dying),
        );
        if let Some(up) = self.regions.get_mut(&va) {
            up.held = held;
            up.shape = up.shape.with_adopted(adopted);
        }
        Ok(())
    }

    /// The change of `split_at`, after its checks and with the room and the reference had: the lower half keeps `start`, the upper one is
    /// inserted at `va`, both with fresh generations, and the VMO's list of mappings follows. A frame of its own (KT13).
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: as `split_at`
    #[inline(never)]
    fn split_insert(
        &mut self,
        vmos: &mut Vmos,
        (start, va, lower_pages): (u64, u64, u64),
        (vmo, vmo_page, perms, max_perms, pages, dying): (
            VmoRef,
            u64,
            PermBits,
            PermBits,
            u64,
            bool,
        ),
    ) {
        let (lower_gen, upper_gen) = (self.next_gen, self.next_gen.saturating_add(1));
        self.next_gen = self.next_gen.saturating_add(2);
        let mut koid = 0;
        let mut growsdown = false;
        let mut written = false;
        let mut viewed = false;
        let mut frozen = FrozenView::NONE;
        if let Some(low) = self.regions.get_mut(&start) {
            low.pages = lower_pages;
            low.gen = lower_gen;
            koid = low.koid; // (the upper half maps the same VMO object)
            growsdown = low.shape.grows(); // (and grows as the lower half does)
            written = low.shape.written(); // (and has been written as the lower half has)
            viewed = low.shape.viewed(); // (and was made from a view as the lower half was: STR7, counted by its own entry)
            frozen = low.frozen; // (and reads the image where the lower half does)
        }
        self.regions
            .insert_reserved(
                va,
                Region {
                    pages: pages - lower_pages,
                    vmo,
                    koid,
                    vmo_page: vmo_page + lower_pages,
                    perms,
                    max_perms,
                    gen: upper_gen,
                    dying,
                    fam: vmos.family_key(),
                    held: 0,
                    shape: Shape::new(vmos.is_large(vmo.id), growsdown)
                        .with_written(written)
                        .with_viewed(viewed),
                    frozen,
                },
            )
            .reserved();
        vmos.maps_set_pages(vmo.id, (self.owner, start), lower_pages);
        vmos.maps_insert(
            vmo.id,
            (self.owner, va),
            MapRef::new(
                pages - lower_pages,
                vmo_page + lower_pages,
                perms.get().write,
            )
            .with_exec(perms.get().exec)
            .with_view(viewed, max_perms.get()),
            self.meter,
        )
        .reserved(); // (`split_at` made the room, `vmos` is `&mut` from its `maps_reserve` to here, and nothing between touches this VMO's list)
    }

    /// Unmap `[start, start + len)` (page aligned; holes are fine): regions are split at the edges and the ones inside go, with their
    /// mapped pages (MM7). Returns how many regions were removed. **The caller must flush every hart's TLB before a freed frame can be
    /// reused.** Nothing changes on `Err`.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: start + len was checked with checked_add; the walk is over keys inside the range
    pub fn unmap_range<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        vmos: &mut Vmos,
        jobs: &mut dyn JobsAt,
        start: u64,
        len: u64,
    ) -> Result<u64, RegionError> {
        self.unmap_range_in(&mut crate::vmofam::Single::new(mm, vmos, jobs), start, len)
    }

    /// `unmap_range` with each VMO reached through its family (T305 B).
    pub fn unmap_range_in<M: PhysMem>(
        &mut self,
        mem: &mut dyn crate::vmofam::MemAccess<M>,
        start: u64,
        len: u64,
    ) -> Result<u64, RegionError> {
        let end = Self::range_end(start, len)?;
        if !self.large_cuts_ok(start, end) {
            return Err(RegionError::Block);
        }
        if let Some(t) = self.replacing_in(start, end) {
            {
                self.refused_by = t;
                return Err(RegionError::Held);
            }
        }
        // (room for the splits this range needs, before anything changes: none at all for a range on region boundaries)
        let splits = self.splits_needed(start, end);
        if splits > 0 && self.regions.len().saturating_add(splits) > self.region_limit as usize {
            return Err(self.region_full());
        }
        // (the records of the halves, charged before anything changes, and the ones that went given back at the end: T297)
        self.reserve_regions(mem.ledger(), splits)?;
        let split = self
            .split_at_in(mem, start)
            .and_then(|()| self.split_at_in(mem, end));
        if let Err(e) = split {
            self.settle_regions(mem.ledger());
            return Err(e);
        }
        // (no operation: the marks are made and cleared in this one call, which nobody can wait for; a token that names none)
        let n = self.mark_dying(start, end, OP_ORPHAN);
        self.unmap_marked_in(mem, start, end);
        self.settle_regions(mem.ledger());
        Ok(n)
    }

    /// `unmap_range_in`'s steps over the regions it marked dying in `start..end`. The references of regions that went are given back after each
    /// step, with no shootdown between, which is the caller's: so only for a space no hart runs in, or a `MemAccess` that holds its locks
    /// throughout, as `Single` does (TLB2). A frame of its own (KT13: `Gone` is a few hundred bytes).
    #[inline(never)]
    fn unmap_marked_in<M: PhysMem>(
        &mut self,
        mem: &mut dyn crate::vmofam::MemAccess<M>,
        start: u64,
        end: u64,
    ) {
        let mut gone = Gone::new();
        loop {
            let done = self
                .unmap_step_in(mem, start, end, u64::MAX, u64::MAX, &mut gone)
                .0;
            gone.release(mem);
            if done {
                break;
            }
        }
    }

    /// First part of an unmap in chunks (T207 PR 3b): everything `unmap_range` can refuse is refused here, the regions are split at the edges, and the
    /// ones inside are marked **dying**: a fault on them is `NoRegion`, a map or a protect sees them as in the way or not there, and nothing of
    /// them changes but `unmap_step`. Returns how many regions are dying. Nothing changes on `Err`.
    pub fn unmap_begin(
        &mut self,
        vmos: &mut Vmos,
        start: u64,
        len: u64,
    ) -> Result<u64, RegionError> {
        let end = Self::range_end(start, len)?;
        if let Some(t) = self.replacing_in(start, end) {
            {
                self.refused_by = t;
                return Err(RegionError::Held);
            }
        }
        let splits = self.splits_needed(start, end);
        if splits > 0 && self.regions.len().saturating_add(splits) > self.region_limit as usize {
            return Err(self.region_full());
        }
        self.split_at(vmos, start)?;
        self.split_at(vmos, end)?;
        // (no operation: the host tests' and the kernel's own unmaps, whose steps nobody waits for; a token that names none)
        Ok(self.mark_dying(start, end, OP_ORPHAN))
    }

    /// Does cutting at `start` and at `end` split no block of a LARGE VMO's mapping (T318)? A cut inside a region of a LARGE VMO lies on a boundary of the
    /// VMO's 2 MiB blocks (its offset there is a multiple of a block), so that a block leaf is never half taken away or half changed.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: a region's start plus its size was checked when it was inserted; the cut is inside it
    fn large_cuts_ok(&self, start: u64, end: u64) -> bool {
        [start, end]
            .into_iter()
            .all(|cut| match self.regions.range(..=cut).next_back() {
                Some((&s, r)) if r.shape.large() && s < cut && cut < s + r.pages * PAGE_SIZE => {
                    (r.vmo_page + (cut - s) / PAGE_SIZE).is_multiple_of(BLOCK_PAGES)
                }
                _ => true,
            })
    }

    /// `unmap_begin` with the VMOs of the regions split reached through their families (T305 B), for a kernel unmap that no call waits for (a thread's stack): the
    /// regions are marked with no operation (`OP_ORPHAN`).
    pub fn unmap_begin_in<M: PhysMem>(
        &mut self,
        mem: &mut dyn crate::vmofam::MemAccess<M>,
        start: u64,
        len: u64,
    ) -> Result<u64, RegionError> {
        self.unmap_begin_op_in(mem, start, len, OP_ORPHAN)
    }

    /// `unmap_begin_in` for the call that operation `token` (`op_begin`) names: the regions are marked dying with the token, so that a call refused for them waits for
    /// the operation's end (NR5). `Held(t)`: part of the range is held by a replacement's live operation `t`; nothing changes.
    pub fn unmap_begin_op_in<M: PhysMem>(
        &mut self,
        mem: &mut dyn crate::vmofam::MemAccess<M>,
        start: u64,
        len: u64,
        token: u32,
    ) -> Result<u64, RegionError> {
        let end = Self::range_end(start, len)?;
        if !self.large_cuts_ok(start, end) {
            return Err(RegionError::Block);
        }
        if let Some(t) = self.replacing_in(start, end) {
            {
                self.refused_by = t;
                return Err(RegionError::Held);
            }
        }
        let splits = self.splits_needed(start, end);
        if splits > 0 && self.regions.len().saturating_add(splits) > self.region_limit as usize {
            return Err(self.region_full());
        }
        self.split_at_in(mem, start)?;
        self.split_at_in(mem, end)?;
        Ok(self.mark_dying(start, end, token))
    }

    /// `unmap_begin` for the one region that starts at `start` (a length of 0 in the call): it is marked dying; returns where it ends. No operation (`OP_ORPHAN`).
    pub fn unmap_region_begin(&mut self, start: u64) -> Result<u64, RegionError> {
        self.unmap_region_begin_op(start, OP_ORPHAN)
    }

    /// `unmap_region_begin` for the call that operation `token` names (NR5).
    pub fn unmap_region_begin_op(&mut self, start: u64, token: u32) -> Result<u64, RegionError> {
        let r = self.regions.get(&start).ok_or(RegionError::NoRegion)?;
        if r.dying {
            return Err(RegionError::NoRegion);
        }
        if r.is_replacing() {
            if let Some(t) = self.live_token(r.held) {
                {
                    self.refused_by = t;
                    return Err(RegionError::Held);
                }
            }
        }
        let end = start.saturating_add(r.pages.saturating_mul(PAGE_SIZE));
        self.mark_dying(start, start.saturating_add(1), token);
        Ok(end)
    }

    /// Mark the regions that start in `[start, end)` dying under operation `token` (a mark of another call over a region is taken over: its marker's steps clear
    /// the region all the same); a new `gen` makes a fault that looked one up before find it stale. Allocates nothing.
    fn mark_dying(&mut self, start: u64, end: u64, token: u32) -> u64 {
        let (mut n, mut from) = (0u64, start);
        while let Some(s) = self.regions.range(from..end).next().map(|(&s, _)| s) {
            let gen = self.next_gen;
            self.next_gen = self.next_gen.saturating_add(1);
            if let Some(r) = self.regions.get_mut(&s) {
                r.dying = true;
                r.held = token;
                r.gen = gen;
            }
            n = n.saturating_add(1);
            from = s.saturating_add(1);
        }
        n
    }

    /// One step of the unmap `unmap_begin` started: clear at most `ptes` mappings (looking at no more than `scan` page-table entries) of the dying
    /// regions in `[start, end)`, lowest first; a region goes, with its `maps` entry and its VMO reference, with its last page, and one that is not
    /// finished loses the front it has cleared. Returns whether no dying region is left in the range, and how many mappings were cleared. **The caller flushes every hart's TLB before
    /// a freed frame can be reused.**
    #[allow(clippy::too_many_arguments)] // INVARIANT: one private-looking step with the space's three stores, the range and the two budgets
    pub fn unmap_step<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        vmos: &mut Vmos,
        jobs: &mut dyn JobsAt,
        start: u64,
        end: u64,
        ptes: u64,
        scan: u64,
    ) -> (bool, u64) {
        let mut mem = crate::vmofam::Single::new(mm, vmos, jobs);
        let mut gone = Gone::new();
        let r = self.unmap_step_in(&mut mem, start, end, ptes, scan, &mut gone);
        gone.release(&mut mem); // (one store, its locks the caller's throughout: as before T305 B)
        r
    }

    /// `unmap_step` with each region's VMO reached through its family (T305 B): the page tables under the frame database alone, a region's
    /// list entry under its family's section. A region's reference on its VMO is not given back here but put in `gone`, which the caller gives
    /// back (`Gone::release`) **after its shootdown**: a VMO's last reference frees its frames, and the step lets the frame database's lock go
    /// as it moves between families, so a frame freed here could be handed out while another hart still caches a translation to it (TLB2). The
    /// step stops, not done, when `gone` is full.
    pub fn unmap_step_in<M: PhysMem>(
        &mut self,
        mem: &mut dyn crate::vmofam::MemAccess<M>,
        start: u64,
        end: u64,
        mut ptes: u64,
        mut scan: u64,
        gone: &mut Gone,
    ) -> (bool, u64) {
        let budget = ptes;
        // (the family of the region cleared last: its lock is the one the section holds)
        let mut held: Option<(u64, u32)> = None;
        loop {
            let Some((s, fam)) = self
                .regions
                .range(start..end)
                .find(|(_, r)| r.dying)
                .map(|(&s, r)| (s, (r.fam, Vmos::tag_of(r.vmo.id))))
            else {
                return (true, budget.saturating_sub(ptes));
            };
            // (TLB2: a step with translations to flush does not move on to another family, which would let the last one's lock go before the
            // shootdown: under it nothing of that family, a merge or a copy walk's end, frees a frame a hart may still cache)
            let moves = ptes != budget && held.is_some_and(|h| h != fam);
            if ptes == 0 || scan == 0 || gone.is_full() || moves {
                return (false, budget.saturating_sub(ptes));
            }
            held = Some(fam);
            self.clear_front(mem, s, &mut ptes, &mut scan, gone);
        }
    }

    /// Clear the mappings of the region at `start` from its front while the budgets last; the region is removed when nothing is left of it
    /// (its VMO reference put in `gone`, which has room for it), else cut so that it starts where the clearing stopped. Returns whether the
    /// region is gone.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: the region's range was checked when it was inserted; stop <= end_va
    fn clear_front<M: PhysMem>(
        &mut self,
        mem: &mut dyn crate::vmofam::MemAccess<M>,
        start: u64,
        ptes: &mut u64,
        scan: &mut u64,
        gone: &mut Gone,
    ) -> bool {
        let Some(r) = self.regions.get(&start) else {
            return true;
        };
        let end_va = start + r.pages * PAGE_SIZE;
        let mut va = start;
        let mm = mem.mm();
        let stop = loop {
            if *ptes == 0 {
                break va;
            }
            match self.table.next_mapped_budgeted(mm, va, end_va, scan) {
                Ok(Some(at)) => {
                    // (a block leaf of a LARGE mapping goes whole: one entry, one address in the batch, a reference dropped on each of its frames, which
                    // costs the step as many entries as the 4 KiB pages it replaces)
                    let (next, spent) = Self::drop_leaf(&mut self.table, &mut self.batch, mm, at);
                    *ptes = ptes.saturating_sub(spent);
                    va = next;
                }
                Ok(None) => break end_va,
                Err(resume) => break resume,
            }
        };
        if stop >= end_va {
            self.front_gone(mem, start, gone);
            return true;
        }
        self.front_cut(mem, start, stop);
        false
    }

    /// Take off the leaf that covers `at` (a page or a block), drop the references it held and note it in `batch`: where the next leaf may start and how
    /// many pages the leaf covered (1 when none was there).
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: a leaf lies inside the user half and its frames are the span after its first
    fn drop_leaf<M: PhysMem>(
        table: &mut PageTable<F>,
        batch: &mut crate::unmapbatch::UnmapBatch,
        mm: &mut Mm<M>,
        at: u64,
    ) -> (u64, u64) {
        let Some((pfn, _, level)) = table.unmap_keep_leaf(mm, at) else {
            return (at + PAGE_SIZE, 1);
        };
        let span = 1u64 << (9 * level);
        let base = PageTable::<F>::leaf_base(at, level);
        batch.note_page(base, crate::unmapbatch::Change::Removal);
        if mm.db.is_managed(pfn) {
            for k in 0..span {
                let dropped = mm.db.dec(pfn + k);
                debug_assert!(
                    dropped.is_ok(),
                    "a mapped frame holds the mapping's reference"
                );
            }
        }
        (base + span * PAGE_SIZE, span)
    }

    /// `clear_front`'s end of a region it cleared whole: the region goes, and its VMO's list entry; its reference is put in `gone`, for the
    /// caller to give back after its shootdown (a frame of its own: KT13).
    #[inline(never)]
    fn front_gone<M: PhysMem>(
        &mut self,
        mem: &mut dyn crate::vmofam::MemAccess<M>,
        start: u64,
        gone: &mut Gone,
    ) {
        if let Some(region) = self.regions.remove(&start) {
            let s = mem.fam_keyed(region.vmo, region.fam);
            note_writable_gone(
                (
                    self.meter,
                    region.shape.written() || region.perms.get().write,
                ),
                s.vmos,
                s.jobs,
                region.vmo.id,
            );
            s.vmos.maps_remove(region.vmo.id, (self.owner, start));
            gone.push(region.vmo, region.fam);
        }
    }

    /// `clear_front`'s cut of a region it cleared up to `stop` (a frame of its own: KT13).
    #[inline(never)]
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: start <= stop < the region's end, so the pages cut are fewer than it has
    fn front_cut<M: PhysMem>(
        &mut self,
        mem: &mut dyn crate::vmofam::MemAccess<M>,
        start: u64,
        stop: u64,
    ) {
        let n = (stop - start) / PAGE_SIZE;
        if n > 0 {
            if let Some(r) = self.regions.get_mut(&start) {
                r.pages -= n;
                r.vmo_page += n;
                let moved = MapRef::new(r.pages, r.vmo_page, r.perms.get().write)
                    .with_exec(r.perms.get().exec)
                    .with_view(r.shape.viewed(), r.max_perms.get());
                let (vmo, key) = (r.vmo, r.fam);
                // (the region's start moves up inside its own gap: the same entry under a new key, which allocates nothing)
                self.regions.rekey(&start, stop);
                mem.fam_keyed(vmo, key)
                    .vmos
                    .maps_shift(vmo.id, self.owner, start, stop, moved);
            }
        }
    }

    /// `start + len` for a page-aligned, non-empty range inside the address space.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: `end - 1` cannot underflow: `len` is not 0 and `end = start + len` was checked
    fn range_end(start: u64, len: u64) -> Result<u64, RegionError> {
        if !start.is_multiple_of(PAGE_SIZE) || !len.is_multiple_of(PAGE_SIZE) || len == 0 {
            return Err(RegionError::Misaligned);
        }
        let end = start.checked_add(len).ok_or(RegionError::BadRange)?;
        if !F::is_canonical(start)
            || !F::is_canonical(end - 1)
            || (start as i64) < 0 && (end - 1) as i64 >= 0
        {
            return Err(RegionError::BadRange);
        }
        Ok(end)
    }

    /// Change the permissions of `[start, start + len)` to `perms` (MM7), first part (T207 PR 3b): the whole range must be mapped (regions that touch each other
    /// count as one), `perms` must be within each region's `max_perms` and never write with execute; regions are split at the edges, the
    /// page-table entries change in place, and neighbours that now agree merge. Nothing changes on `Err`. The caller owes the harts a
    /// shootdown if `downgraded`, and an instruction-cache sync if `exec_pages` is not 0.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: start + len was checked; region page counts bound every sum
    pub fn protect_begin<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        vmos: &mut Vmos,
        jobs: &mut dyn JobsAt,
        start: u64,
        len: u64,
        perms: Perms,
    ) -> Result<(), ProtectError> {
        self.protect_begin_in(
            &mut crate::vmofam::Single::new(mm, vmos, jobs),
            start,
            len,
            perms,
        )
    }

    /// `protect_begin` with each VMO reached through its family (T305 B).
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: start + len was checked; region page counts bound every sum
    pub fn protect_begin_in<M: PhysMem>(
        &mut self,
        mem: &mut dyn crate::vmofam::MemAccess<M>,
        start: u64,
        len: u64,
        perms: Perms,
    ) -> Result<(), ProtectError> {
        self.protect_begin_policed(mem, start, len, perms, false)
    }

    /// `protect_begin_in` for a space whose job's code-creation policy says whether it may make executable memory (DL3, OD423): with `no_make_exec` (the job has
    /// `abi::deny::MAKE_EXEC`), a region that is not executable may not be raised to execute if it was ever writable (`Shape::written`) or its ceiling allows writing
    /// (a mapping made before the bit was set: after it, a W+X handle's mapping has one of the two): ACCESS_DENIED, nothing changed. A region that is executable keeps
    /// it, and a protect that does not ask for execute is as before.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: start + len was checked; region page counts bound every sum
    pub fn protect_begin_policed<M: PhysMem>(
        &mut self,
        mem: &mut dyn crate::vmofam::MemAccess<M>,
        start: u64,
        len: u64,
        perms: Perms,
        no_make_exec: bool,
    ) -> Result<(), ProtectError> {
        let end = Self::range_end(start, len).map_err(|_| ProtectError::BadRange)?;
        self.protect_check(start, end, perms, no_make_exec)?;
        self.protect_policy_checks(mem, (start, end), perms, no_make_exec)?;
        if !self.large_cuts_ok(start, end) {
            return Err(ProtectError::Block);
        }
        if let Some(t) = self.replacing_in(start, end) {
            {
                self.refused_by = t;
                return Err(ProtectError::Held);
            }
        }
        let splits = self.splits_needed(start, end);
        if splits > 0 && self.regions.len().saturating_add(splits) > self.region_limit as usize {
            return Err(match self.region_full() {
                RegionError::Quota => ProtectError::Quota,
                _ => ProtectError::TooMany,
            });
        }
        self.reserve_regions(mem.ledger(), splits)
            .map_err(|e| match e {
                RegionError::Quota => ProtectError::Quota,
                _ => ProtectError::TooMany,
            })?;
        let split = self
            .split_at_in(mem, start)
            .and_then(|()| self.split_at_in(mem, end));
        if split.is_err() {
            self.settle_regions(mem.ledger());
            return Err(ProtectError::TooMany);
        }
        self.protect_set(mem, start, end, (perms, no_make_exec));
        self.merge_near_in(mem, start, end);
        self.settle_regions(mem.ledger());
        Ok(())
    }

    /// `protect_begin`'s checks, before anything changes: coverage first (INVALID_ARGS), then the ceiling (ACCESS_DENIED). A frame of its own
    /// (KT13).
    #[inline(never)]
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: region page counts bound every sum
    fn protect_check(
        &self,
        start: u64,
        end: u64,
        perms: Perms,
        no_make_exec: bool,
    ) -> Result<(), ProtectError> {
        // (no access at all is allowed, T306: a guard page; write with execute never is, M2)
        if perms.write && perms.exec || perms.validate_region().is_err() {
            return Err(ProtectError::Denied);
        }
        let mut at = start;
        let mut denied = false;
        while at < end {
            let (&s, r) = self
                .regions
                .range(..=at)
                .next_back()
                .filter(|(&s, r)| at < s + r.pages * PAGE_SIZE && !r.dying)
                .ok_or(ProtectError::NotMapped)?;
            denied |=
                perms.write && !r.max_perms.get().write || perms.exec && !r.max_perms.get().exec;
            // (DL3: under the code-creation policy a mapping that could ever hold code of its own making does not become executable)
            denied |= no_make_exec
                && perms.exec
                && !r.perms.get().exec
                && (r.shape.written() || r.max_perms.get().write);
            at = s + r.pages * PAGE_SIZE;
        }
        if denied {
            return Err(ProtectError::Denied);
        }
        Ok(())
    }

    /// A protect to execute outside the code-creation policy (T384): the ancestors of each region's VMO are marked as seen executing (`Vmos::note_exec_view`), as the maps and
    /// protects the policy covers do, so that a job under the policy that shares them does not write what this executes. A frame of its own (KT13).
    #[inline(never)]
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: region page counts bound every sum
    fn protect_exec_view<M: PhysMem>(
        &self,
        mem: &mut dyn crate::vmofam::MemAccess<M>,
        start: u64,
        end: u64,
    ) {
        let mut at = start;
        while at < end {
            let Some((&s, r)) = self
                .regions
                .range(..=at)
                .next_back()
                .filter(|(&s, r)| at < s + r.pages * PAGE_SIZE && !r.dying)
            else {
                return;
            };
            if !r.perms.get().exec {
                mem.fam_keyed(r.vmo, r.fam).vmos.note_exec_view(r.vmo.id);
            }
            at = s + r.pages * PAGE_SIZE;
        }
    }

    /// The checks `protect_begin_policed` makes of the regions' VMOs before it changes anything: the seals (DSC4), then the code-creation policy's, or the executable view's.
    #[inline(never)]
    fn protect_policy_checks<M: PhysMem>(
        &mut self,
        mem: &mut dyn crate::vmofam::MemAccess<M>,
        (start, end): (u64, u64),
        perms: Perms,
        no_make_exec: bool,
    ) -> Result<(), ProtectError> {
        if perms.write {
            self.protect_seal_check(mem, start, end)?;
        }
        if no_make_exec && (perms.write || perms.exec) {
            self.protect_code_check(mem, start, end, perms)?;
        } else if perms.exec {
            self.protect_exec_view(mem, start, end);
        }
        Ok(())
    }

    /// `protect_begin_policed`'s check of the seals (DSC4): a region that is not writable now is not raised to writable while its VMO is sealed against writes or read-only, **whatever the ceiling of its
    /// `max_perms` allows** (a mapping made read-only before the seal keeps a ceiling with W: nothing walks the spaces to take it off). ACCESS_DENIED, nothing changed. `protect_set` asks again, in the
    /// hold that changes each region, for a seal that came between. Constant time for each region, on its VMO's family (after this space's lock). A frame of its own (KT13).
    #[inline(never)]
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: region page counts bound every sum
    fn protect_seal_check<M: PhysMem>(
        &self,
        mem: &mut dyn crate::vmofam::MemAccess<M>,
        start: u64,
        end: u64,
    ) -> Result<(), ProtectError> {
        let mut at = start;
        while at < end {
            let Some((&s, r)) = self
                .regions
                .range(..=at)
                .next_back()
                .filter(|(&s, r)| at < s + r.pages * PAGE_SIZE && !r.dying)
            else {
                return Err(ProtectError::NotMapped);
            };
            if !r.perms.get().write && mem.fam_keyed(r.vmo, r.fam).vmos.is_write_barred(r.vmo.id) {
                return Err(ProtectError::Denied);
            }
            at = s + r.pages * PAGE_SIZE;
        }
        Ok(())
    }

    /// `protect_begin_policed`'s second check, for a protect under the code-creation policy that makes regions writable or executable (DL3, T384): a region that is not
    /// writable now does not become so while its VMO is executable in any mapping (one VMO writable in one place and executable in another is making code, as `process_map`
    /// refuses it), and a region that is not executable now does not become so if its VMO was ever written under the policy (`Vmos::code_written`, the mark a writable
    /// mapping or a `vmo_write` of a job under the policy leaves, which no unmap clears). ACCESS_DENIED, nothing changed (the writable mark is made in `protect_set`, when
    /// nothing can fail). Constant time for each region but for the walk of an X raise (at most `WALK_BUDGET` links), on its VMO's family (after this space's lock). A frame of its own (KT13).
    #[inline(never)]
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: region page counts bound every sum
    fn protect_code_check<M: PhysMem>(
        &self,
        mem: &mut dyn crate::vmofam::MemAccess<M>,
        start: u64,
        end: u64,
        perms: Perms,
    ) -> Result<(), ProtectError> {
        let mut at = start;
        while at < end {
            let Some((&s, r)) = self
                .regions
                .range(..=at)
                .next_back()
                .filter(|(&s, r)| at < s + r.pages * PAGE_SIZE && !r.dying)
            else {
                return Err(ProtectError::NotMapped);
            };
            let vmos = &mut *mem.fam_keyed(r.vmo, r.fam).vmos;
            let cur = r.perms.get();
            // (a region made writable marks its VMO here, in the section that looked: a mapping of it made executable in another space meanwhile is refused by the mark.
            // The mark stays if a later check of the call refuses: it only ever refuses more)
            if perms.write && !cur.write && !vmos.claim_code_write(r.vmo.id)
                || perms.exec && !cur.exec && !vmos.claim_code_exec(r.vmo.id)
            {
                return Err(ProtectError::Denied);
            }
            at = s + r.pages * PAGE_SIZE;
        }
        Ok(())
    }

    /// Whether the VMO a region maps may have no writable mapping (DSC4: read-only or sealed against writes): `protect_set`'s second look, in the hold that changes the entry.
    #[inline(never)]
    fn region_barred<M: PhysMem>(
        mem: &mut dyn crate::vmofam::MemAccess<M>,
        vmo: VmoRef,
        fam: u64,
    ) -> bool {
        mem.fam_keyed(vmo, fam).vmos.is_write_barred(vmo.id)
    }

    /// `protect_begin`'s change of the regions in `start..end` (split at both ends already): the new permissions, each region a new generation.
    /// A frame of its own (KT13).
    #[inline(never)]
    fn protect_set<M: PhysMem>(
        &mut self,
        mem: &mut dyn crate::vmofam::MemAccess<M>,
        start: u64,
        end: u64,
        (perms, no_make_exec): (Perms, bool),
    ) {
        let mut from = start;
        while let Some(s) = self.regions.range(from..end).next().map(|(&s, _)| s) {
            from = s.saturating_add(1);
            let Some(r) = self.regions.get_mut(&s) else {
                continue;
            };
            // (T384: under the code-creation policy a region raised to execute asks its VMO's mark again, in the section that changes the entry: `protect_code_check` looked,
            // and the families of other regions were opened since, which let this one's go, so a `vmo_write` of the job may have marked the VMO meanwhile. Such a region
            // stays as it is, which is safe: its page-table entries are what its permissions say. Only a program racing its own write against its own protect sees it)
            if no_make_exec && perms.exec && !r.perms.get().exec {
                let (vmo, fam) = (r.vmo, r.fam);
                if mem.fam_keyed(vmo, fam).vmos.code_written(vmo.id) {
                    continue;
                }
            }
            // (DSC4: the seals again, in the hold that changes the entry: `protect_seal_check` looked, and a `vmo_seal` of the VMO may have come since (it saw this region read-only, and no writable
            // mapping). The region stays as it is, which is safe: its page-table entries are what its permissions say. Only a program racing a seal against its own protect sees it)
            if perms.write && !r.perms.get().write && Self::region_barred(mem, r.vmo, r.fam) {
                continue;
            }
            let gen = self.next_gen;
            self.next_gen = self.next_gen.saturating_add(1);
            let Some(r) = self.regions.get_mut(&s) else {
                continue;
            };
            // (T384: a region that could write goes read-only or none: what it stored is the VMO's, and no job under the policy runs it. The mapping may predate the bit)
            if no_make_exec && r.perms.get().write && !perms.write {
                let (vmo, fam) = (r.vmo, r.fam);
                mem.fam_keyed(vmo, fam).vmos.mark_code_written(vmo.id);
            }
            let was_writable = r.perms.get().write;
            r.perms = PermBits::new(Perms {
                user: r.perms.get().user,
                ..perms
            });
            // (DL3: a mapping that was writable at any time remembers it)
            r.shape = r.shape.with_written(perms.write);
            r.gen = gen;
            // (NR7: the VMO's list of mappings says whether the region is writable; the family's lock, after the space's, for this one entry)
            let (vmo, fam) = (r.vmo, r.fam);
            // (DSC4: a region that goes read-only is still counted writable until its entries are downgraded and the harts told: `protect_settle`, at the call's end. Until then a
            // writable translation of it may exist, and a `vmo_seal(WRITE)` that saw the count at 0 would seal under it)
            mem.fam_keyed(vmo, fam).vmos.maps_set_perms(
                vmo.id,
                (self.owner, s),
                perms.write || was_writable,
                perms.exec,
            );
        }
    }

    /// The end of a protect whose entries are all downgraded and shot down (DSC4): each region of `[start, end)` is counted as writable exactly when it is, now (`protect_set` kept the count up
    /// for one that went read-only). A call that stopped early (its caller was killed) does not settle, so its regions stay counted: a seal is refused for them, never made under a writable entry.
    #[inline(never)]
    pub fn protect_settle<M: PhysMem>(
        &mut self,
        mem: &mut dyn crate::vmofam::MemAccess<M>,
        start: u64,
        end: u64,
    ) {
        let mut from = start;
        while let Some(s) = self.regions.range(from..end).next().map(|(&s, _)| s) {
            from = s.saturating_add(1);
            let Some(r) = self.regions.get(&s) else {
                continue;
            };
            let (vmo, fam, p) = (r.vmo, r.fam, r.perms.get());
            mem.fam_keyed(vmo, fam)
                .vmos
                .maps_set_perms(vmo.id, (self.owner, s), p.write, p.exec);
        }
    }

    /// One step of the protect `protect_begin` started: bring the page-table entries from `*cursor` up to `end` to what their regions now allow, at most `ptes`
    /// of them, looking at no more than `scan` entries. Returns whether the range is done, and what changed (the caller owes the harts a shootdown if
    /// `downgraded`, and an instruction-cache sync if `exec_pages` is not 0).
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: the region found has start <= at < its end, so the page index is below its length
    #[allow(clippy::too_many_arguments)] // (the entry point over one store, for the host tests: the store's three parts, then the step's own)
    pub fn protect_step<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        vmos: &mut Vmos,
        jobs: &mut dyn JobsAt,
        cursor: &mut u64,
        end: u64,
        ptes: u64,
        scan: u64,
    ) -> (bool, ProtectStats) {
        self.protect_step_in(
            &mut crate::vmofam::Single::new(mm, vmos, jobs),
            cursor,
            end,
            ptes,
            scan,
        )
    }

    /// `protect_step` with each region's VMO read through its family (T305 B: a run of pages of one region stays in one section).
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: the region found has start <= at < its end, so the page index is below its length
    pub fn protect_step_in<M: PhysMem>(
        &mut self,
        mem: &mut dyn crate::vmofam::MemAccess<M>,
        cursor: &mut u64,
        end: u64,
        mut ptes: u64,
        mut scan: u64,
    ) -> (bool, ProtectStats) {
        let mut stats = ProtectStats::default();
        loop {
            if ptes == 0 {
                return (*cursor >= end, stats);
            }
            let next = self
                .table
                .next_mapped_budgeted(mem.mm(), *cursor, end, &mut scan);
            match next {
                Ok(Some(at)) => {
                    // (a block leaf is one entry: the cursor moves past all of it)
                    let level = self.table.leaf_level(mem.mm(), at).unwrap_or(0);
                    *cursor = PageTable::<F>::leaf_base(at, level) + (PAGE_SIZE << (9 * level));
                    ptes -= 1;
                    let Some((&s, r)) = self.regions.range(..=at).next_back() else {
                        continue;
                    };
                    if at >= s + r.pages * PAGE_SIZE || r.dying {
                        continue;
                    }
                    // a page the VMO only inherits (or maps as the shared zero frame) stays read-only whatever the region allows: a write
                    // to it must fault and copy (COW1), not reach a frame other members see
                    let sec = mem.fam_keyed(r.vmo, r.fam);
                    let rp = r.perms.get();
                    if rp.is_none() {
                        // no access (T306): the page keeps no valid entry at all (an entry with R, W and X clear is a pointer to the next level);
                        // the mapping's reference on the frame goes, the VMO keeps its own (the frame is not freed: its contents stay for a later
                        // protect up), and every hart drops what it cached before the call returns
                        Self::drop_leaf(&mut self.table, &mut self.batch, sec.mm, at);
                        stats.downgraded = true;
                        continue;
                    }
                    let own =
                        Vmos::frame_owned(sec.vmos, r.vmo.id, r.vmo_page + (at - s) / PAGE_SIZE);
                    let new = Perms {
                        write: rp.write && own,
                        ..rp
                    };
                    if let Some((old, level)) = self.table.protect_leaf(sec.mm, at, new) {
                        if old.read && !new.read || old.write && !new.write || old.exec && !new.exec
                        {
                            stats.downgraded = true;
                            self.batch.note_page(
                                PageTable::<F>::leaf_base(at, level),
                                crate::unmapbatch::Change::Downgrade,
                            );
                        }
                        if !old.exec && new.exec {
                            stats.exec_pages += 1;
                        }
                    }
                }
                Ok(None) => {
                    *cursor = end;
                    return (true, stats);
                }
                Err(resume) => {
                    *cursor = resume;
                    return (false, stats);
                }
            }
        }
    }

    /// `protect_begin` and every step (the host tests and the callers that need no switch point).
    pub fn protect_range<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        vmos: &mut Vmos,
        jobs: &mut dyn JobsAt,
        start: u64,
        len: u64,
        perms: Perms,
    ) -> Result<ProtectStats, ProtectError> {
        let mut mem = crate::vmofam::Single::new(mm, vmos, jobs);
        self.protect_begin_in(&mut mem, start, len, perms)?;
        let end = start.saturating_add(len);
        let (mut cursor, mut total) = (start, ProtectStats::default());
        loop {
            let (done, st) = self.protect_step_in(&mut mem, &mut cursor, end, u64::MAX, u64::MAX);
            total.downgraded |= st.downgraded;
            total.exec_pages = total.exec_pages.saturating_add(st.exec_pages);
            if done {
                // (DSC4: the end of the protect: the regions that went read-only stop counting as writable)
                self.protect_settle(&mut mem, start, end);
                return Ok(total);
            }
        }
    }

    /// Merge regions that touch, map the same VMO at contiguous offsets and agree on permissions, from the one before `lo` to the one at
    /// `hi` (the keys of the regions an operation changed). Each merge releases the VMO reference of the region that goes.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: region page counts bound the sums
    pub fn merge_near<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        vmos: &mut Vmos,
        jobs: &mut dyn JobsAt,
        lo: u64,
        hi: u64,
    ) {
        self.merge_near_in(&mut crate::vmofam::Single::new(mm, vmos, jobs), lo, hi);
    }

    /// `merge_near` with each VMO reached through its family (T305 B: the two regions of a merge map one VMO).
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: region page counts bound the sums
    pub fn merge_near_in<M: PhysMem>(
        &mut self,
        mem: &mut dyn crate::vmofam::MemAccess<M>,
        lo: u64,
        hi: u64,
    ) {
        let first = self
            .regions
            .range(..lo)
            .next_back()
            .map(|(&s, _)| s)
            .unwrap_or(lo);
        // (merging only saves regions: with no memory for the list nothing is merged, which leaves the map valid)
        let mut keys: alloc::vec::Vec<u64> = alloc::vec::Vec::new();
        if keys
            .try_reserve_exact(self.regions.range(first..=hi).count())
            .is_err()
        {
            return;
        }
        keys.extend(self.regions.range(first..=hi).map(|(&s, _)| s));
        let Some((&first_key, rest)) = keys.split_first() else {
            return;
        };
        let mut cur = first_key;
        for &next in rest {
            if !self.mergeable(cur, next) {
                cur = next;
                continue;
            }
            self.merge_pair(mem, cur, next);
        }
    }

    /// Do the regions at `cur` and `next` touch, map the same VMO at contiguous offsets and agree on permissions (`merge_near`)?
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: region page counts bound the sums
    #[inline(never)]
    fn mergeable(&self, cur: u64, next: u64) -> bool {
        match (self.regions.get(&cur), self.regions.get(&next)) {
            (Some(x), Some(y)) => {
                cur + x.pages * PAGE_SIZE == next
                    && !x.dying
                    && !y.dying
                    && x.held == 0
                    && y.held == 0
                    && x.vmo == y.vmo
                    && x.koid == y.koid
                    && x.vmo_page + x.pages == y.vmo_page
                    // (T318: a block that lay across the boundary would be mapped by a leaf where its two halves were mapped by pages)
                    && (!x.shape.large() || y.vmo_page.is_multiple_of(BLOCK_PAGES))
                    && x.perms == y.perms
                    && x.max_perms == y.max_perms
                    // (DL3: "was ever writable" is a may, not a kind: a merge keeps it if either half has it, so regions that differ only in it still merge)
                    && x.shape.same_kind(y.shape)
            }
            _ => false,
        }
    }

    /// Merge the region at `next` into the one at `cur` (`merge_near`, after `mergeable`): it takes a fresh generation, and the reference of
    /// the region that goes is released. A frame of its own (KT13).
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: region page counts bound the sums
    #[inline(never)]
    fn merge_pair<M: PhysMem>(
        &mut self,
        mem: &mut dyn crate::vmofam::MemAccess<M>,
        cur: u64,
        next: u64,
    ) {
        if let Some(y) = self.regions.remove(&next) {
            let gen = self.next_gen;
            self.next_gen = self.next_gen.saturating_add(1);
            let s = mem.fam_keyed(y.vmo, y.fam);
            if let Some(x) = self.regions.get_mut(&cur) {
                x.pages += y.pages;
                x.gen = gen;
                x.shape = x.shape.with_written(y.shape.written());
                x.frozen = x.frozen.joined(y.frozen);
                s.vmos.maps_set_pages(y.vmo.id, (self.owner, cur), x.pages);
            }
            s.vmos.maps_remove(y.vmo.id, (self.owner, next));
            let _ = s.vmos.release(s.mm, s.jobs, y.vmo.id);
            self.settle_regions(s.jobs); // (the record of the region that went)
        }
    }

    /// Does a region of this address space map any of the pages `first .. first + pages` of VMO `vmo`?
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: a region's page range was checked when it was inserted
    pub fn maps_vmo_range(&self, vmo: VmoRef, first: u64, pages: u64) -> bool {
        let end = first.saturating_add(pages);
        self.regions
            .values()
            .any(|r| r.vmo == vmo && first < r.vmo_page + r.pages && r.vmo_page < end)
    }

    /// Take the write permission off every mapped page of VMO `vmo` in this address space (a SNAPSHOT: the pages the source held are now
    /// shared with the child, so the next write must fault and copy). Returns how many translations changed. **The caller flushes the
    /// translations on every hart before anything runs.**
    pub fn write_protect_vmo<M: PhysMem>(&mut self, mm: &mut Mm<M>, vmo: VmoRef) -> u64 {
        self.write_protect_vmo_range(mm, vmo, 0, u64::MAX)
    }

    /// `write_protect_vmo`, for the pages `first .. first + pages` of the VMO only (a pager's writeback begin, T317: the pages that went in transit
    /// must fault at the next store, so that it is seen). The translations of the other pages are not touched.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: a region's start plus its size was checked when it was inserted; p < r.pages; the page range is clamped to the region's
    pub fn write_protect_vmo_range<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        vmo: VmoRef,
        first: u64,
        pages: u64,
    ) -> u64 {
        let end = first.saturating_add(pages);
        let mut changed = 0u64;
        for (&start, r) in self.regions.iter() {
            if r.vmo != vmo {
                continue; // (a region protected read-only mid-way through a chunked protect may still hold writable translations: the PTE decides)
            }
            // the region maps the VMO's pages `r.vmo_page .. r.vmo_page + r.pages`: the part inside the range
            let lo = first.max(r.vmo_page);
            let hi = end.min(r.vmo_page + r.pages);
            if hi <= lo {
                continue;
            }
            // (by the entries that exist: the work is what is mapped, not the length of the region)
            let (first_va, end_va) = (
                start + (lo - r.vmo_page) * PAGE_SIZE,
                start + (hi - r.vmo_page) * PAGE_SIZE,
            );
            let mut at = first_va;
            while let Some(va) = self.table.next_mapped(mm, at, end_va) {
                let mut next = va + PAGE_SIZE;
                if let Some(t) = self.table.translate(mm, va) {
                    if t.perms.write {
                        let ro = Perms {
                            write: false,
                            ..t.perms
                        };
                        // (a block leaf of a LARGE mapping changes whole, at its first address, T318)
                        if let Some((_, level)) = self.table.protect_leaf(mm, va, ro) {
                            let base = PageTable::<F>::leaf_base(va, level);
                            self.batch
                                .note_page(base, crate::unmapbatch::Change::Downgrade);
                            next = base + (PAGE_SIZE << (9 * level));
                            changed += 1;
                        }
                    }
                }
                at = next;
            }
        }
        changed
    }

    /// The region that starts at `start` was writable at some time (DL3: a clone of a region that was writable and is not now; `RegionInfo::written`).
    pub fn note_written(&mut self, start: u64) {
        if let Some(r) = self.regions.get_mut(&start) {
            r.shape = r.shape.with_written(true);
        }
    }

    /// Take the accessed flag from the mapped leaves of the pages `mask` names (bit `i` is page `first + i` of VMO `vmo`) in this address space (T321: NT's
    /// working-set aging clears the accessed bit of what it ages, and what is used again sets it). Returns the pages whose leaf had the flag set: a
    /// mapping used them since the flag was last cleared (under Svade the fault that set it noted the use already; with hardware that updates the flag, as
    /// Svadu does, this is the only way the use is seen). **The change is a downgrade in the unmap batch (`unmapbatch::Change::Downgrade`): the caller has
    /// every hart drop what it cached before the pass goes on**, or a cached entry with the flag set is used without a fault.
    pub fn age_vmo_pages<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        vmo: VmoRef,
        first: u64,
        mask: u64,
    ) -> u64 {
        if mask == 0 {
            return 0;
        }
        let lo_page = first.saturating_add(u64::from(mask.trailing_zeros()));
        let end_page = first.saturating_add(64u64.saturating_sub(u64::from(mask.leading_zeros())));
        let mut used = 0u64;
        let mut from = 0u64;
        // (one region at a time: the next of the VMO's at or after `from`, found afresh since the table is changed between)
        while let Some((start, r_page, r_pages)) = self.region_of_vmo(vmo, from) {
            from = start.saturating_add(1);
            let (lo, hi) = (
                lo_page.max(r_page),
                end_page.min(r_page.saturating_add(r_pages)),
            );
            if hi <= lo {
                continue;
            }
            let span = AgeSpan {
                start,
                vmo_page: r_page,
                first,
                mask,
                lo,
                hi,
            };
            used |= self.age_span(mm, &span);
        }
        used
    }

    /// The first region at or after `from` that maps VMO `vmo`: its start, its first page of the VMO and its pages (a frame of its own: KT13).
    #[inline(never)]
    fn region_of_vmo(&self, vmo: VmoRef, from: u64) -> Option<(u64, u64, u64)> {
        self.regions
            .range(from..)
            .find(|(_, r)| r.vmo == vmo)
            .map(|(&start, r)| (start, r.vmo_page, r.pages))
    }

    /// `age_vmo_pages` in one region (a frame of its own: KT13): by the entries that exist, so the work is what is mapped, not the length of the region.
    #[inline(never)]
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: a region's start plus its size was checked when it was inserted; the pages are inside it
    fn age_span<M: PhysMem>(&mut self, mm: &mut Mm<M>, sp: &AgeSpan) -> u64 {
        let mut used = 0u64;
        let first_va = sp.start + (sp.lo - sp.vmo_page) * PAGE_SIZE;
        let end_va = sp.start + (sp.hi - sp.vmo_page) * PAGE_SIZE;
        let mut at = first_va;
        while let Some(va) = self.table.next_mapped(mm, at, end_va) {
            let mut next = va + PAGE_SIZE;
            let page = sp.vmo_page + (va - sp.start) / PAGE_SIZE;
            let bit = page.saturating_sub(sp.first);
            if page >= sp.first && bit < 64 && sp.mask >> bit & 1 != 0 {
                if let Some((level, was)) = self.table.set_leaf_accessed(mm, va, false) {
                    let base = PageTable::<F>::leaf_base(va, level);
                    if was {
                        used |= 1u64 << bit;
                        self.batch
                            .note_page(base, crate::unmapbatch::Change::Downgrade);
                    }
                    next = base + (PAGE_SIZE << (9 * level));
                }
            }
            at = next;
        }
        used
    }

    /// Unmap, in this address space, every mapped page of VMO `vmo` among its pages `first .. first + pages` (MM6: before the VMO gives the
    /// pages back). Drops each mapping's reference on its frame; regions stay. Returns how many pages were unmapped. **The caller must flush
    /// the TLBs (every hart) before the VMO's own references on those frames are dropped.**
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: a region's start plus its size was checked when it was inserted; the page numbers are bounded by the region's length
    pub fn unmap_vmo_pages<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        vmo: VmoRef,
        first: u64,
        pages: u64,
    ) -> u64 {
        let end = first.saturating_add(pages);
        let mut cleared = 0u64;
        for (&start, r) in self.regions.iter() {
            if r.vmo != vmo {
                continue;
            }
            // the region maps the VMO's pages `r.vmo_page .. r.vmo_page + r.pages`
            let lo = first.max(r.vmo_page);
            let hi = end.min(r.vmo_page + r.pages);
            if hi <= lo {
                continue;
            }
            let first_va = start + (lo - r.vmo_page) * PAGE_SIZE;
            let end_va = start + (hi - r.vmo_page) * PAGE_SIZE;
            // (only what is mapped: the walk skips the spans whose tables are absent)
            let mut va = first_va;
            while let Some(at) = self.table.next_mapped(mm, va, end_va) {
                // (a leaf covering any of the pages goes whole: a block of a LARGE mapping comes back by the next fault)
                let (next, spent) = Self::drop_leaf(&mut self.table, &mut self.batch, mm, at);
                let _ = spent;
                cleared += 1; // (next_mapped found a leaf at `at`)
                va = next;
            }
        }
        cleared
    }

    /// Remove the region starting at `start`, unmapping its pages and dropping the
    /// mappings' references. **The caller must flush the TLB before
    /// any frame freed here can be reused**: this crate has no notion of TLBs.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: p < r.pages and the region's range was checked when it was inserted
    pub fn unmap_region<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        vmos: &mut Vmos,
        jobs: &mut dyn JobsAt,
        start: u64,
    ) -> Result<(), RegionError> {
        self.unmap_region_in(&mut crate::vmofam::Single::new(mm, vmos, jobs), start)
    }

    /// `unmap_region` with the region's VMO reached through its family (T305 B).
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: p < r.pages and the region's range was checked when it was inserted
    pub fn unmap_region_in<M: PhysMem>(
        &mut self,
        mem: &mut dyn crate::vmofam::MemAccess<M>,
        start: u64,
    ) -> Result<(), RegionError> {
        let region = self.regions.remove(&start).ok_or(RegionError::NoRegion)?;
        let Sec { mm, vmos, jobs } = mem.fam_keyed(region.vmo, region.fam);
        note_writable_gone(
            (
                self.meter,
                region.shape.written() || region.perms.get().write,
            ),
            vmos,
            &mut *jobs,
            region.vmo.id,
        );
        vmos.maps_remove(region.vmo.id, (self.owner, start));
        let end_va = start + region.pages * PAGE_SIZE;
        let mut va = start;
        while va < end_va {
            // (a leaf is taken whole, a block of a LARGE mapping with the references on its frames)
            va = match self.table.leaf_level(mm, va) {
                Some(_) => Self::drop_leaf(&mut self.table, &mut self.batch, mm, va).0,
                None => va + PAGE_SIZE,
            };
        }
        // the region's reference on its VMO goes last (the VMO may be freed by it: the frames the mapping held are already dropped)
        let _ = vmos.release(mm, jobs, region.vmo.id);
        self.settle_regions(jobs);
        Ok(())
    }

    /// Remove every region of VMO `vmo` that starts in `[lo, hi)`, with its pages, as `unmap_region_in` does each (T306): a thread's stack is freed by its
    /// VMO, so a stack its program protected in part (split in two or three regions) goes whole. Returns how many regions went. **The caller flushes
    /// every hart's TLB before a frame freed here can be reused** (the caller holds the VMO, so none is freed until it lets it go).
    pub fn unmap_vmo_regions_in<M: PhysMem>(
        &mut self,
        mem: &mut dyn crate::vmofam::MemAccess<M>,
        vmo: VmoRef,
        lo: u64,
        hi: u64,
    ) -> u64 {
        let mut n = 0u64;
        let mut from = lo;
        while let Some(s) = self
            .regions
            .range(from..hi)
            .find(|(_, r)| r.vmo == vmo)
            .map(|(&s, _)| s)
        {
            if self.unmap_region_in(mem, s).is_ok() {
                n = n.saturating_add(1);
            }
            from = s.saturating_add(1);
        }
        n
    }

    /// The live operation (NR5) that holds a region that overlaps `[start, end)` replacing (T306): its token, for the call that is refused to wait on. A replacing
    /// region whose operation is not live (none is: a replacement ends its operation only after its abort or its swap) does not hold a range off.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: a region's start plus its size was checked when it was inserted
    fn replacing_in(&self, start: u64, end: u64) -> Option<u32> {
        let below = self
            .regions
            .range(..start)
            .next_back()
            .filter(|(&s, r)| s + r.pages * PAGE_SIZE > start && r.is_replacing())
            .and_then(|(_, r)| self.live_token(r.held));
        below.or_else(|| {
            self.regions
                .range(start..end)
                .filter(|(_, r)| r.is_replacing())
                .find_map(|(_, r)| self.live_token(r.held))
        })
    }

    /// The regions that overlap `[start, end)`: how many, and the live operation (NR5) of one of them that is held, dying or replacing, if there is one. A held region
    /// whose operation is not live is an orphan (its unmapper was killed): it is counted, and the replacement that meets it adopts it.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: a region's start plus its size was checked when it was inserted
    fn overlapping(&self, start: u64, end: u64) -> (usize, Option<u32>) {
        let (mut n, mut busy) = (0usize, None);
        if let Some((&s, r)) = self.regions.range(..start).next_back() {
            if s + r.pages * PAGE_SIZE > start {
                n += 1;
                busy = busy.or_else(|| self.live_token(r.held));
            }
        }
        for (_, r) in self.regions.range(start..end) {
            n += 1;
            busy = busy.or_else(|| self.live_token(r.held));
        }
        (n, busy)
    }

    /// `process_map` with REPLACE (T306, KERNEL-V1-SPEC 3.5 as amended 2026-11-30, NT's `MEM_REPLACE_PLACEHOLDER`), first part: the regions in
    /// `[start, start + len)` are split at its edges and marked **replacing**, and the records the call will need at its peak are charged. Nothing a
    /// sibling sees changes: a replacing region is still the mapping its faults find. Then `replace_clear_step` clears its translations a batch at a
    /// time, and `replace_prepare_in` and `replace_swap_in` swap the regions for the new one in one section; `replace_abort_in` puts everything
    /// back. Returns the replacement's token, which the end and the abort name: an operation begun here (`op_begin`, held by no thread: the host tests' form).
    /// `Held(t)`: part of the range is held by the live call of operation `t` (an unmap or another replacement); the caller waits for it. Orphaned dying regions
    /// (their unmapper was killed) are adopted. `Wide`: more than `REPLACE_MAX_OLD` regions overlap it. Nothing changes on `Err`.
    pub fn replace_begin_in<M: PhysMem>(
        &mut self,
        mem: &mut dyn crate::vmofam::MemAccess<M>,
        start: u64,
        len: u64,
    ) -> Result<u32, RegionError> {
        let token = self.op_begin(OpKind::Replace, 0)?;
        match self.replace_begin_op_in(mem, start, len, token) {
            Ok(_) => Ok(token),
            Err(e) => {
                self.op_cancel(token);
                Err(e)
            }
        }
    }

    /// `replace_begin_in` for the call that operation `token` (`op_begin`) names: the regions are marked with it. See there.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: k regions overlap the range and are among the `have` there are
    pub fn replace_begin_op_in<M: PhysMem>(
        &mut self,
        mem: &mut dyn crate::vmofam::MemAccess<M>,
        start: u64,
        len: u64,
        token: u32,
    ) -> Result<u32, RegionError> {
        let end = Self::range_end(start, len)?;
        if !self.large_cuts_ok(start, end) {
            return Err(RegionError::Block);
        }
        // (NR6: a range another REPLACE reserves, holes and all, is waited for as a region it marked is)
        if self.reserved_by(start, end).is_some() {
            return Err(RegionError::Held);
        }
        let (k, busy) = self.overlapping(start, end);
        if let Some(t) = busy {
            {
                self.refused_by = t;
                return Err(RegionError::Held);
            }
        }
        if k > REPLACE_MAX_OLD {
            return Err(RegionError::Wide);
        }
        self.held_by_live_unmap(start, end)?;
        // the most regions at once: the splits at the edges while the old regions are there, or, with none there (k = 0, and then no split), the new one
        let splits = self.splits_needed(start, end);
        let have = self.regions.len();
        let peak = have + splits.max(usize::from(k == 0));
        if peak > self.region_limit as usize {
            return Err(self.region_full());
        }
        self.reserve_regions(mem.ledger(), peak - have)?;
        let split = self
            .split_at_in(mem, start)
            .and_then(|()| self.split_at_in(mem, end));
        if let Err(e) = split {
            // (a split that was made is merged back: the halves agree on everything)
            self.merge_edges_in(mem, start, end);
            self.settle_regions(mem.ledger());
            return Err(e);
        }
        let adopted = self.adopt_range(start, end, token);
        self.reserve_range(start, end, token);
        Ok(adopted)
    }

    /// Mark every region of `[start, end)` as held by replacement `token`, adopting the dying ones (orphans); how many were. A frame of its own (KT13).
    #[inline(never)]
    fn adopt_range(&mut self, start: u64, end: u64, token: u32) -> u32 {
        let mut from = start;
        let mut adopted = 0u32;
        while let Some(s) = self.regions.range(from..end).next().map(|(&s, _)| s) {
            if let Some(r) = self.regions.get_mut(&s) {
                adopted = adopted.saturating_add(u32::from(r.dying));
                // (an orphan, a dying region whose unmapper was killed, is adopted: it is one of the old regions the swap takes, and an abort makes it an orphan again)
                r.shape = r.shape.with_adopted(r.dying);
                r.dying = false;
                r.held = token;
            }
            from = s.saturating_add(1);
        }
        adopted
    }

    /// Merge back what a replacement split at `start` and `end` (T306), with no allocation (`merge_near_in` needs a list, and a refused
    /// replacement must leave the regions as they were even with no memory): at each edge, the region that ends there and the one that starts
    /// there, if they agree.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: a region's start plus its size was checked when it was inserted
    pub fn merge_edges_in<M: PhysMem>(
        &mut self,
        mem: &mut dyn crate::vmofam::MemAccess<M>,
        start: u64,
        end: u64,
    ) {
        for edge in [start, end] {
            let before = self
                .regions
                .range(..edge)
                .next_back()
                .filter(|(&s, r)| s + r.pages * PAGE_SIZE == edge)
                .map(|(&s, _)| s);
            if let Some(b) = before {
                if self.mergeable(b, edge) {
                    self.merge_pair(mem, b, edge);
                }
            }
        }
    }

    /// One step of a replacement's clearing (T306): drop at most `ptes` translations of `[*cursor, end)`, looking at no more than `scan` page-table
    /// entries, and move the cursor on. Each mapping's reference on its frame goes; the frames stay with their VMOs (the replacing regions hold them),
    /// so none is freed here. Returns how many translations went: **the caller has every hart drop its cached ones before it lets the lock go**, and
    /// the range is clear when the cursor reaches `end` (nothing can map a page of it meanwhile: the range is reserved, NR6).
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: `at` is a mapped page below `end`, so `at + PAGE_SIZE` is at most `end`
    pub fn replace_clear_step<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        cursor: &mut u64,
        end: u64,
        mut ptes: u64,
        mut scan: u64,
    ) -> u64 {
        let mut cleared = 0u64;
        while ptes > 0 && *cursor < end {
            match self.table.next_mapped_budgeted(mm, *cursor, end, &mut scan) {
                Ok(Some(at)) => {
                    // (a block leaf of a LARGE mapping goes whole, as in `clear_front`: one noted address, a reference dropped on each of its frames)
                    let (next, spent) = Self::drop_leaf(&mut self.table, &mut self.batch, mm, at);
                    cleared += 1;
                    ptes = ptes.saturating_sub(spent);
                    *cursor = next;
                }
                Ok(None) => {
                    *cursor = end;
                }
                Err(resume) => {
                    *cursor = resume;
                    break;
                }
            }
        }
        cleared
    }

    /// The end of a replacement (T306), first part, in the swapping section: every check that can refuse, before anything changes (OD201: nothing
    /// fails once a table is built). The regions of `[start, start + len)` must all be ones replacement `token` marked and lie inside it (they do:
    /// the range is reserved, NR6); then the region limit and the record charge, the new VMO's checks, the room for the
    /// entries and the new region's reference on the VMO. Returns the VMO's family key. Then the caller builds the new region's tables (or
    /// `replace_unprepare_in` gives the reference and the records back) and `replace_swap_in` makes the swap. Nothing changes on `Err`.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: k <= the regions there are
    pub fn replace_prepare_in<M: PhysMem>(
        &mut self,
        mem: &mut dyn crate::vmofam::MemAccess<M>,
        (start, len, token): (u64, u64, u32),
        (vmo, vmo_page): (VmoRef, u64),
        perms: Perms,
    ) -> Result<u64, RegionError> {
        let end = Self::range_end(start, len)?;
        let k = self.replacing_count(start, end, token);
        let have = self.regions.len();
        if have - k + 1 > self.region_limit as usize {
            return Err(self.region_full());
        }
        // (the records: what the begin charged may have been settled by a sibling's call since)
        self.reserve_regions(mem.ledger(), 1usize.saturating_sub(k))?;
        self.replace_ready_in(mem, (start, len / PAGE_SIZE), (vmo, vmo_page), perms)
    }

    /// A prepared replacement whose tables were refused (T306): the new region's reference on its VMO and the records go back. The caller's handle
    /// holds the VMO, so the release frees nothing.
    pub fn replace_unprepare_in<M: PhysMem>(
        &mut self,
        mem: &mut dyn crate::vmofam::MemAccess<M>,
        vmo: VmoRef,
        fam: u64,
    ) {
        let sec = mem.fam_keyed(vmo, fam);
        let _ = sec.vmos.release(sec.mm, sec.jobs, vmo.id);
        self.settle_regions(sec.jobs);
    }

    /// How many regions a replacement of `[start, end)` takes away: each region there is one it marked and lies inside the range (the range is reserved from its
    /// begin, NR6: nothing maps into a hole of it). A frame of its own (KT13).
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: a region's start plus its size was checked when it was inserted
    #[inline(never)]
    fn replacing_count(&self, start: u64, end: u64, token: u32) -> usize {
        let mut k = 0usize;
        // (NR6: the range is reserved from the begin to the swap, so nothing maps into it: every region of it is the REPLACE's own and lies inside it)
        debug_assert!(
            self.regions
                .range(..start)
                .next_back()
                .is_none_or(|(&s, r)| s + r.pages * PAGE_SIZE <= start),
            "a region reaches into a REPLACE's reserved range"
        );
        for (&s, r) in self.regions.range(start..end) {
            debug_assert!(
                r.held == token && !r.dying && s + r.pages * PAGE_SIZE <= end,
                "a region of a REPLACE's reserved range is not the REPLACE's"
            );
            k += 1;
        }
        k
    }

    /// `replace_prepare_in`'s checks of the new VMO and its room (a frame of its own, KT13): the mapping's checks, an entry for the new region and
    /// one in the VMO's list of mappings, and the new region's reference on the VMO (taken before an old region can let the same VMO go). The
    /// VMO's family key, or the refusal with the records settled.
    #[inline(never)]
    fn replace_ready_in<M: PhysMem>(
        &mut self,
        mem: &mut dyn crate::vmofam::MemAccess<M>,
        (start, pages): (u64, u64),
        (vmo, vmo_page): (VmoRef, u64),
        perms: Perms,
    ) -> Result<u64, RegionError> {
        let s = mem.fam(vmo);
        let ready = Self::map_check(s.vmos, start, pages, vmo, vmo_page, perms)
            .map(|_| ())
            .and_then(|()| {
                self.regions.reserve(1).map_err(|_| RegionError::TooMany)?;
                s.vmos
                    .maps_reserve(vmo.id)
                    .map_err(|_| RegionError::TooMany)?;
                s.vmos.retain(vmo.id).map_err(|_| RegionError::NoSuchVmo)
            });
        match ready {
            Ok(()) => Ok(s.vmos.family_key()),
            Err(e) => {
                self.settle_regions(s.jobs);
                Err(e)
            }
        }
    }

    /// The old regions of `[start, end)` go, each with its entry in its VMO's list of mappings and its reference on the VMO (a frame of its own,
    /// KT13; the caller made sure no hart holds a translation of them). The regions of VMO `last` (the new region's) go **last**, so that the new region's entry, which
    /// `replace_swap_in` makes next in the same family, follows the last removal in one hold of that family's lock: a locker of a shared PI futex whose owner
    /// is this space's process reads the family's list alone, and must never find the owner's mapping of the word missing between the two (NR7).
    #[inline(never)]
    fn replace_drop_old_in<M: PhysMem>(
        &mut self,
        mem: &mut dyn crate::vmofam::MemAccess<M>,
        (start, end, token): (u64, u64, u32),
        last: VmoRef,
    ) {
        // (the swap finds no translation in the range: the REPLACE reserved it, and nothing was mapped into it since the clearing pass)
        debug_assert!(
            self.table.next_mapped(mem.mm(), start, end).is_none(),
            "a replacement swaps regions whose translations are not all gone"
        );
        // (the new region is the range's from here: a map meets it as an overlap, and a fault finds it, no longer replacing)
        self.unreserve(start, token);
        for pass in [false, true] {
            let mut from = start;
            while let Some(s) = self
                .regions
                .range(from..end)
                .find(|(_, r)| (r.vmo == last) == pass)
                .map(|(&s, _)| s)
            {
                from = s.saturating_add(1);
                if let Some(old) = self.regions.remove(&s) {
                    let sec = mem.fam_keyed(old.vmo, old.fam);
                    note_writable_gone(
                        (self.meter, old.shape.written() || old.perms.get().write),
                        sec.vmos,
                        sec.jobs,
                        old.vmo.id,
                    );
                    sec.vmos.maps_remove(old.vmo.id, (self.owner, s));
                    let _ = sec.vmos.release(sec.mm, sec.jobs, old.vmo.id);
                }
            }
        }
    }

    /// The new region of a swap and its entry in the VMO's list, in the room made (`replace_swap_in`, which made the room for the entry in this section). A frame
    /// of its own (KT13).
    #[inline(never)]
    fn swap_record(
        &mut self,
        vmos: &mut Vmos,
        (start, pages, large): (u64, u64, bool),
        (vmo, koid, vmo_page, fam): (VmoRef, u64, u64, u64),
        (perms, max_perms): (Perms, Perms),
    ) {
        self.regions
            .insert_reserved(
                start,
                Region {
                    pages,
                    vmo,
                    koid,
                    vmo_page,
                    perms: PermBits::new(perms),
                    max_perms: PermBits::new(max_perms),
                    gen: self.next_gen,
                    dying: false,
                    fam,
                    held: 0,
                    shape: Shape::of(large, false, perms.write),
                    frozen: vmos.frozen_view(vmo.id),
                },
            )
            .reserved();
        self.next_gen = self.next_gen.saturating_add(1);
        // (the room was made in this section, by the caller)
        vmos.maps_insert(
            vmo.id,
            (self.owner, start),
            MapRef::of(pages, vmo_page, perms.write, perms.exec),
            self.meter,
        )
        .reserved();
    }

    /// The swap of a replacement (T306), after `replace_prepare_in` and the new region's tables, in the same section: the old regions of `[start,
    /// end)` go, with their VMO references (a VMO's last frees its frames: the caller checked that no page of the range was mapped since the clearing
    /// pass began, and every hart was flushed after the last step, TLB2), the new one is inserted in the room reserved for it, and it merges with a
    /// neighbour that agrees. `Err(TooMany)` only when no memory is left for the VMO's list of mappings, after the old regions went (see the body): the reservation is gone with them, and the caller's abort finds nothing marked. The tables the replacement built stay charged to the space over the unmapped range, as over any hole, until an unmap or the space's teardown frees them. A frame of its own (KT13).
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: start < end, both page aligned (checked by the caller)
    #[inline(never)]
    pub fn replace_swap_in<M: PhysMem>(
        &mut self,
        mem: &mut dyn crate::vmofam::MemAccess<M>,
        (start, end, token): (u64, u64, u32),
        (vmo, koid, vmo_page, fam): (VmoRef, u64, u64, u64),
        (perms, max_perms): (Perms, Perms),
        viewed: bool,
    ) -> Result<(), RegionError> {
        let pages = (end - start) / PAGE_SIZE;
        self.replace_drop_old_in(mem, (start, end, token), vmo);
        // (one section for the VMO's list and the region: the section of `replace_ready_in` ended since, and another mapping of this VMO may have used the room
        // it made, so the room is made again here, in the section that uses it. No memory refuses the swap *after* the old regions went: the range is then
        // unmapped, every list and count agree, and the new region's reference is given back)
        let mut sec = mem.fam_keyed(vmo, fam);
        if sec.vmos.maps_reserve(vmo.id).is_err() {
            let _ = sec.vmos.release(sec.mm, sec.jobs, vmo.id);
            self.settle_regions(sec.jobs);
            return Err(RegionError::TooMany);
        }
        // (DSC4: the seals, in the hold that records the region: the section of `replace_policy` ended when the old regions' families were opened, and a `vmo_seal(WRITE)` that saw no writable mapping may have come since)
        if perms.write && sec.vmos.is_write_barred(vmo.id) {
            self.replace_sealed(&mut sec, vmo.id);
            return Err(RegionError::Sealed);
        }
        if viewed && self.view_refused(&mut sec, vmo.id) {
            return Err(RegionError::NoSuchVmo);
        }
        let large = sec.vmos.is_large(vmo.id);
        self.swap_record(
            sec.vmos,
            (start, pages, large),
            (vmo, koid, vmo_page, fam),
            (perms, max_perms),
        );
        if viewed {
            // (STR7: marked before the merge, in the section that made it)
            self.set_viewed(sec.vmos, start);
        }
        self.settle_regions(mem.ledger());
        self.merge_edges_in(mem, start, end);
        Ok(())
    }

    /// `replace_swap_in` found the new region's VMO sealed: the reference of the new region goes back, and the records the swap charged beyond what the regions need.
    #[inline(never)]
    fn replace_sealed<M: PhysMem>(&mut self, sec: &mut crate::vmofam::Sec<'_, M>, id: u64) {
        let _ = sec.vmos.release(sec.mm, sec.jobs, id);
        self.settle_regions(sec.jobs);
    }

    /// A replacement that is refused or given up (T306): the regions of `[start, end)` it marked are ordinary again and merged back where it split them,
    /// and the records it charged beyond what the regions need are given back. The translations it cleared simply fault in again: what a sibling sees
    /// is the old mapping throughout.
    pub fn replace_abort_in<M: PhysMem>(
        &mut self,
        mem: &mut dyn crate::vmofam::MemAccess<M>,
        (start, end): (u64, u64),
        token: u32,
    ) {
        // (the old regions are the range's again from here. A swap that was refused for want of memory (`replace_swap_in`'s `Err`) took the reservation out
        // already, with the old regions: there is then nothing of it to take out, nor any region it marked)
        self.unreserve_if_held(start, token);
        let mut from = start;
        while let Some(s) = self
            .regions
            .range(from..end)
            .find(|(_, r)| r.held == token)
            .map(|(&s, _)| s)
        {
            if let Some(r) = self.regions.get_mut(&s) {
                if r.shape.adopted() {
                    // (put back as it was: dying, held by no live call)
                    r.shape = r.shape.with_adopted(false);
                    r.dying = true;
                    r.held = OP_ORPHAN;
                } else {
                    r.held = 0;
                }
            }
            from = s.saturating_add(1);
        }
        self.merge_range_in(mem, start, end);
        self.settle_regions(mem.ledger());
    }

    /// Merge every pair of neighbours that agree from the region that ends at or covers `start` to the one that starts at `end`, with no
    /// allocation (a key cursor): what an abandoned replacement split, and a mapping a sibling made next to a replacing region meanwhile (it could
    /// not merge then), so the regions are the minimal cover again (M9).
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: a region's start plus its size was checked when it was inserted
    pub fn merge_range_in<M: PhysMem>(
        &mut self,
        mem: &mut dyn crate::vmofam::MemAccess<M>,
        start: u64,
        end: u64,
    ) {
        let mut cur = match self.regions.range(..start).next_back() {
            Some((&s, r)) if s + r.pages * PAGE_SIZE >= start => s,
            _ => match self.regions.range(start..).next() {
                Some((&s, _)) => s,
                None => return,
            },
        };
        while let Some(next) = self
            .regions
            .range(cur.saturating_add(1)..)
            .next()
            .map(|(&s, _)| s)
        {
            if next > end {
                break;
            }
            if self.mergeable(cur, next) {
                self.merge_pair(mem, cur, next);
            } else {
                cur = next;
            }
        }
    }

    /// Handle a page fault at `va` for `access`: map the page if the region allows
    /// the access, and the committed pages around it (fault-around, MM1). A fault on a page
    /// that is already mapped (and allowed) is spurious and succeeds.
    pub fn handle_fault<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        vmos: &mut Vmos,
        jobs: &mut dyn JobsAt,
        va: u64,
        access: Access,
    ) -> Result<(), FaultError> {
        self.handle_fault_mapped(mm, vmos, jobs, va, access)
            .map(|_| ())
    }

    /// `handle_fault`, saying which pages it mapped: the faulting page and, in the same 64 KiB aligned window and the same region,
    /// every page the VMO has **already committed** and that was not mapped yet (never one it would have to commit). The
    /// caller flushes `first..=last` (page by page) before returning to the faulting instruction: a mapping that was absent may
    /// still be cached as absent unless the implementation has Svvptc, and a stale entry is harmless but a fault. A neighbour that
    /// cannot be mapped (no memory for a table) is simply left for its own fault. Device memory is not mapped around.
    pub fn handle_fault_mapped<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        vmos: &mut Vmos,
        jobs: &mut dyn JobsAt,
        va: u64,
        access: Access,
    ) -> Result<MappedPages, FaultError> {
        // (the three steps run back to back here, under one hold of the address space; a caller that releases it between the steps, as
        // a pager wait must (MM9, KERNEL-V1-SPEC 4.5), asks `fault_map` whether the region is still the one it looked up. **One hold of the family too**: the climb that finds the
        // page is not sliced here (`Resume::one_hold`); the faults of user threads are, `handle_fault_mapped_in`)
        let mut rs = Resume::one_hold();
        self.grow_plan.clear();
        loop {
            if let Some(m) = self.handle_fault_sliced(mm, vmos, jobs, va, access, &mut rs)? {
                return Ok(m);
            }
            debug_assert!(false, "a walk that holds ends in one slice");
        }
    }

    /// `handle_fault_mapped` a slice of the climb at a time (VID4, OD418 (3)): `Ok(None)` says the climb that finds the page spent its slice before anything changed, and
    /// `rs` has its cursor and the family's shape: **the caller ends the family's section, opens it again and calls again with the same `rs`** (`handle_fault_mapped_in`).
    /// A walk the family's changes made start again twice finishes in one hold.
    pub fn handle_fault_sliced<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        vmos: &mut Vmos,
        jobs: &mut dyn JobsAt,
        va: u64,
        access: Access,
        rs: &mut Resume,
    ) -> Result<Option<MappedPages>, FaultError> {
        let mut around = Around::NONE;
        self.fault_slice(mm, vmos, jobs, va, access, (rs, &mut around))
    }

    /// `handle_fault_sliced` with the window the fault looked at before the family's lock (`around`). A frame of its own (KT13).
    #[inline(never)]
    fn fault_slice<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        vmos: &mut Vmos,
        jobs: &mut dyn JobsAt,
        va: u64,
        access: Access,
        (rs, around): (&mut Resume, &mut Around),
    ) -> Result<Option<MappedPages>, FaultError> {
        loop {
            match self.fault_round(mm, vmos, jobs, va, access, (rs, around))? {
                Round::Mapped(m) => return Ok(Some(m)),
                Round::Again => {}
                Round::More => return Ok(None),
            }
        }
    }

    /// One round of `handle_fault_mapped`: the lookup, and for a page to be had the fetch and the map. `Again`: the region went since the lookup (look up
    /// again). A frame of its own (KT13).
    #[inline(never)]
    fn fault_round<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        vmos: &mut Vmos,
        jobs: &mut dyn JobsAt,
        va: u64,
        access: Access,
        (rs, around): (&mut Resume, &mut Around),
    ) -> Result<Round, FaultError> {
        let plan = match self.fault_lookup(mm, va, access)? {
            Lookup::Mapped(m) => return Ok(Round::Mapped(m)),
            Lookup::Plan(plan) => plan,
            Lookup::Held(token) => {
                // (the need is the replacement's end: the thread waits for it with no lock held, lending it its priority, and the access is made again. `owner` is the pid
                // because the kernel makes every process's space with `new_owned_in(table, pid, ..)`)
                vmos.post_space_op(self.owner, token);
                return Err(FaultError::Fenced);
            }
        };
        self.fault_fetch_map(mm, vmos, jobs, &plan, (rs, around))
    }

    /// The use an aging pass waited for (T321): the leaf's accessed flag is set again, and the page goes to the young end (`Vmos::touch`: the sweep leaves
    /// it its second chance). The caller flushes the page, as for any fault. A frame of its own (KT13).
    #[inline(never)]
    fn fault_aged<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        vmos: &mut Vmos,
        plan: &FaultPlan,
    ) -> MappedPages {
        let _ = self.table.set_leaf_accessed(mm, plan.page_va, true);
        vmos.touch(plan.vmo.id, plan.vmo_page.saturating_add(plan.page));
        crate::reclaim::note_refault();
        MappedPages {
            first: plan.page_va,
            last: plan.page_va,
            replaced: 0,
            exec: 0,
        }
    }

    /// `handle_fault_mapped` under the family of the region at `va` (T305 B): its lock (by the region's key: no store lock), then the ledger and
    /// the frames. A fault where no region is runs under the section of no family, and finds no region. **The climb that finds the page is sliced** (VID4, OD418 (3)): when
    /// its slice ends, the family's section ends (the family's lock is let go), opens again by the region's key and the fault goes on from its cursor if the family is as it
    /// was left, or begins the climb again if not; after two such restarts it finishes in one hold. The address space is held throughout, as for any fault.
    pub fn handle_fault_mapped_in<M: PhysMem>(
        &mut self,
        mem: &mut dyn crate::vmofam::MemAccess<M>,
        va: u64,
        access: Access,
    ) -> Result<MappedPages, FaultError> {
        let mut rs = Resume::NEW;
        // (a grow-down plan is kept between the rounds of one fault only)
        self.grow_plan.clear();
        loop {
            let (vmo, key) = self
                .family_at(va & !(PAGE_SIZE - 1))
                .unwrap_or((VmoRef::NONE, 0));
            let s = mem.fam_keyed(vmo, key);
            if let Some(m) = self.handle_fault_sliced(s.mm, s.vmos, s.jobs, va, access, &mut rs)? {
                return Ok(m);
            }
            // (the slice is spent and nothing was changed: the family's lock is let go before the next slice takes it again, VID4; `fam_keyed` goes on with an open section
            // of the same family, so this is what makes the gap)
            mem.end();
        }
    }

    /// `handle_fault_mapped_in` for a caller that can flush: what the fault replaced is handed to `flush` **while the family's section is still held**,
    /// so no frame it named can be freed first (TLB2), and a copy in a VMO only this mapping holds logs nothing: no sync of its own takes the new
    /// translation away again. A kernel copy, which flushes at the call's tail, uses the other forms, which log it. A slice of the climb that ends the section
    /// ends it before anything the fault does, so nothing is owed a flush then (`handle_fault_mapped_in`).
    pub fn handle_fault_flushed_in<M: PhysMem>(
        &mut self,
        mem: &mut dyn crate::vmofam::MemAccess<M>,
        va: u64,
        access: Access,
        flush: &mut dyn FnMut(&crate::unmapbatch::UnmapBatch),
    ) -> Result<MappedPages, FaultError> {
        let mut rs = Resume::NEW;
        let mut around = Around::NONE;
        self.flushed_rounds(mem, va, access, flush, (&mut rs, &mut around))
    }

    /// `handle_fault_flushed_in`'s rounds, with the fault's state in its caller's frame (KT13: a frame of its own).
    #[inline(never)]
    fn flushed_rounds<M: PhysMem>(
        &mut self,
        mem: &mut dyn crate::vmofam::MemAccess<M>,
        va: u64,
        access: Access,
        flush: &mut dyn FnMut(&crate::unmapbatch::UnmapBatch),
        (rs, around): (&mut Resume, &mut Around),
    ) -> Result<MappedPages, FaultError> {
        // (a grow-down plan is kept between the rounds of one fault only)
        self.grow_plan.clear();
        // (DL10: a fault on a frozen image needs no family's section)
        if let Some(r) = self.fault_frozen(mem, va, access, around) {
            return r;
        }
        self.look_before_lock(mem, va, around);
        loop {
            match self.flushed_round(mem, va, access, flush, (&mut *rs, &mut *around)) {
                Ok(Some(m)) => {
                    self.map_after_lock(mem, va & !(PAGE_SIZE - 1), around)?;
                    return Ok(m);
                }
                Ok(None) => mem.end(),
                Err(e) => return Err(e),
            }
        }
    }

    /// One family section of `handle_fault_flushed_in`: the fault's slice, and the flush of what it replaced. A frame of its own (KT13).
    #[inline(never)]
    fn flushed_round<M: PhysMem>(
        &mut self,
        mem: &mut dyn crate::vmofam::MemAccess<M>,
        va: u64,
        access: Access,
        flush: &mut dyn FnMut(&crate::unmapbatch::UnmapBatch),
        state: (&mut Resume, &mut Around),
    ) -> Result<Option<MappedPages>, FaultError> {
        let (vmo, key) = self
            .family_at(va & !(PAGE_SIZE - 1))
            .unwrap_or((VmoRef::NONE, 0));
        let s = mem.fam_keyed(vmo, key);
        s.vmos.set_bit(F_HOLDER_FLUSHES, true);
        let r = self.fault_slice(s.mm, s.vmos, s.jobs, va, access, state);
        s.vmos.set_bit(F_HOLDER_FLUSHES, false);
        // (also after a fault that failed: what went before the map could not be made is owed its flush)
        if self.take_replaced() > 0 {
            flush(&self.take_batch());
        }
        r
    }

    /// Which neighbours of the fault at `va` have no translation yet, asked before the family's lock: the space's lock, held throughout, keeps them so.
    /// Only where a fault can map after that lock: in a region that cannot be written. A frame of its own (KT13).
    #[inline(never)]
    fn look_before_lock<M: PhysMem>(
        &self,
        mem: &mut dyn crate::vmofam::MemAccess<M>,
        va: u64,
        around: &mut Around,
    ) {
        let read_only = self
            .regions
            .range(..=va)
            .next_back()
            .is_some_and(|(_, r)| !r.perms.get().write);
        if read_only {
            self.look_around(mem.view_alone(), va & !(PAGE_SIZE - 1), around);
        }
    }

    /// What the fault's family section left owed (`owe_window`) is mapped, with that section ended: the references keep the frames, and the entries go
    /// in under the space's lock alone. A frame of its own (KT13).
    #[inline(never)]
    fn map_after_lock<M: PhysMem>(
        &mut self,
        mem: &mut dyn crate::vmofam::MemAccess<M>,
        page_va: u64,
        around: &mut Around,
    ) -> Result<(), FaultError> {
        if around.owed != 0 {
            mem.end();
            // (a process's tables were built and charged with its regions; an unmetered space may build one here, under the ledger's gate)
            let mm = if self.meter.is_some() {
                mem.view_alone()
            } else {
                mem.mm()
            };
            self.map_owed(mm, page_va, around)
        } else {
            Ok(())
        }
    }

    /// The window of the fault at `page_va` (the 64 KiB aligned one, clipped to its region) and which of its pages have no translation (`around`). Nothing
    /// is noted for an address in no region.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: the window arithmetic is on page-aligned addresses inside the region
    #[inline(never)]
    fn look_around<M: PhysMem>(&self, mm: &Mm<M>, page_va: u64, around: &mut Around) {
        let Some((&start, region)) = self.regions.range(..=page_va).next_back() else {
            return;
        };
        let end = start + region.pages * PAGE_SIZE;
        if page_va >= end {
            return;
        }
        let window = FAULT_AROUND_WINDOW_PAGES * PAGE_SIZE;
        let lo = (page_va & !(window - 1)).max(start);
        let hi = ((page_va & !(window - 1)) + window).min(end);
        let mut absent = 0u64;
        for i in 0..(hi - lo) / PAGE_SIZE {
            if self.table.translate(mm, lo + i * PAGE_SIZE).is_none() {
                absent |= 1 << i;
            }
        }
        around.lo = lo;
        around.absent = absent;
    }

    /// The entries of the pages `around.owed` names, whose references were taken under the family's lock. The faulting page's failure is the fault's; a
    /// neighbour that cannot be mapped gives its reference back, and the rest with it.
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: a set bit of `owed` is a page of the window, below its length
    #[inline(never)]
    fn map_owed<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        page_va: u64,
        around: &mut Around,
    ) -> Result<(), FaultError> {
        let (lo, perms) = (around.lo, around.perms);
        let mut owed = core::mem::take(&mut around.owed);
        let first = (page_va - lo) / PAGE_SIZE;
        // (the faulting page first: its failure fails the fault)
        let mut next = first;
        let mut failed = None;
        // (an unmetered space's fault may build a table: built and linked in one frame operation, T311)
        let held = self.meter.is_none() && mm.db.frames_hold();
        loop {
            owed &= !(1 << next);
            let pfn = around.pfns[next as usize];
            if let Err(e) = self.table.map(mm, lo + next * PAGE_SIZE, pfn, perms) {
                // (a reference on a frame its VMO still indexes: giving it back frees nothing)
                owed |= 1 << next;
                failed = (next == first).then_some(e);
                break;
            }
            if owed == 0 {
                break;
            }
            next = u64::from(owed.trailing_zeros());
        }
        mm.db.frames_release(held);
        while owed != 0 {
            let pfn = around.pfns[owed.trailing_zeros() as usize];
            owed &= owed - 1;
            if mm.db.is_managed(pfn) {
                let dropped = mm.db.dec(pfn);
                debug_assert!(
                    dropped.is_ok(),
                    "the reference just taken must be droppable"
                );
            }
        }
        match failed {
            None => Ok(()),
            Some(MapError::NoMemory) => Err(FaultError::NoMemory),
            Some(other) => Err(FaultError::MapFailed(other)),
        }
    }

    /// The last two steps of `handle_fault_mapped`: the page for `plan` (`fault_fetch`), then mapped (`fault_map`). `Again`: the region the plan
    /// came from went since the lookup, and the fault is looked up again; `More`: the climb for the page spent its slice (`Vmos::page_for`). A frame of its own (KT13).
    #[inline(never)]
    fn fault_fetch_map<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        vmos: &mut Vmos,
        jobs: &mut dyn JobsAt,
        plan: &FaultPlan,
        (rs, around): (&mut Resume, &mut Around),
    ) -> Result<Round, FaultError> {
        if plan.aged {
            return Ok(Round::Mapped(self.fault_aged(mm, vmos, plan)));
        }
        let Some((pfn, own, replaced)) = self.fault_fetch(mm, vmos, jobs, plan, rs)? else {
            return Ok(Round::More);
        };
        match self.fault_map_with(mm, vmos, plan, (pfn, own), around) {
            Ok(mut m) => {
                m.replaced = replaced;
                Ok(Round::Mapped(m))
            }
            Err(FaultMapError::Stale) => Ok(Round::Again),
            Err(FaultMapError::Fault(e)) => Err(e),
        }
    }

    /// The middle step of `handle_fault_mapped`: the page from the VMO (`Vmos::page_for`: its page is paid for), and, for a write to
    /// a page mapped read-only, every mapping of it in this address space dropped (how many: they are owed a shootdown). A frame of its own
    /// (KT13).
    #[inline(never)]
    fn fault_fetch<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        vmos: &mut Vmos,
        jobs: &mut dyn JobsAt,
        plan: &FaultPlan,
        rs: &mut Resume,
    ) -> Result<Option<(Pfn, bool, u64)>, FaultError> {
        let (_, fetch_page) = plan.vmo_page();
        let Pg::Got { pfn, own, holder } = Self::fetch_or_grow(
            mm,
            vmos,
            jobs,
            plan,
            (fetch_page, self.meter),
            rs,
            &mut self.grow_plan,
        )?
        else {
            return Ok(None);
        };
        // (T321: a page a fault used is a page the reclaim sweep leaves its second chance: the node and page that hold the frame, found by the climb that found the page)
        if let Some((node, at)) = holder {
            vmos.touch_at(node, at);
        }
        let replaced = self.fault_replaced(mm, vmos, plan, fetch_page);
        Ok(Some((pfn, own, replaced)))
    }

    /// The page for `plan` from its VMO, committing a grow-down mapping's batch first when the page was never committed (`fault_fetch`). A frame of its own
    /// (KT13).
    #[inline(never)]
    fn fetch_or_grow<M: PhysMem>(
        mm: &mut Mm<M>,
        vmos: &mut Vmos,
        jobs: &mut dyn JobsAt,
        plan: &FaultPlan,
        (fetch_page, actor): (u64, Option<JobId>),
        rs: &mut Resume,
        grow: &mut alloc::vec::Vec<(GrowKey, PlanAt)>,
    ) -> Result<Pg, FaultError> {
        let fetch_vmo = plan.vmo.id;
        let flags = (plan.write, true, false, plan.viewed);
        // (a batch's commit under way, planned a slice at a time: the climb that found the page uncommitted is not made again)
        if !grow.is_empty() && plan.grows {
            return Self::grow_slice(mm, vmos, jobs, plan, fetch_page, rs, grow);
        }
        match vmos.page_for(mm, jobs, fetch_vmo, fetch_page, flags, actor, rs) {
            // (KLIM4, OD407 (4)) a page of a grow-down mapping that was never committed: the batch that holds it is committed here, in this section (the family's
            // lock, the ledger and the frames, as `vmo_commit` takes them), and the page found again; a refusal is final
            // (the climb that found the page uncommitted was this section's budget: the plan of the batch begins in the next)
            Err(FaultError::Uncommitted) if plan.grows => {
                Self::grow_plan_for(grow, Self::grow_key(plan), rs.holds())?;
                // (a fault that holds the family's lock throughout has no section to end)
                if rs.holds() {
                    Self::grow_slice(mm, vmos, jobs, plan, fetch_page, rs, grow)
                } else {
                    Ok(Pg::More)
                }
            }
            other => other,
        }
    }

    /// A write to a page mapped read-only: every mapping of the page in this space goes, and `fault_fetch` is told how many (`fault_fetch`). A frame of its
    /// own (KT13).
    #[inline(never)]
    fn fault_replaced<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        vmos: &mut Vmos,
        plan: &FaultPlan,
        fetch_page: u64,
    ) -> u64 {
        let fetch_ref = plan.vmo;
        // a write to a page that is mapped read-only (the VMO now owns its own copy, or the source's mappings were write-protected
        // by a SNAPSHOT): every mapping of the page in this address space goes, the fault maps the right frame afresh
        let replaced = if plan.cow {
            self.unmap_vmo_pages(mm, fetch_ref, fetch_page, 1)
        } else {
            0
        };
        // (counted before the map: if the map fails, the translations that went are still owed a shootdown)
        self.replaced = self.replaced.saturating_add(replaced);
        if replaced > 0 {
            // (the faulting thread flushes them before it runs on: the holder of the families keeps that with the thread, `Vmos::take_owed`)
            vmos.note_replaced();
        }
        replaced
    }

    /// The commit of a grow-down mapping's batch (KLIM4): the `STACK_GROW_PAGES` pages of the VMO that hold the faulting page, aligned down to that many
    /// pages, clipped to the region, committed and charged to the VMO's job by the same code as `vmo_commit` (all or nothing). **Final at once**
    /// (CONCURRENCY rule 4): a refusal is `StackQuota` or `StackNoMemory`, with no reclaim and no wait; the caller ends the process. The work is at most
    /// `STACK_GROW_PAGES` frames zeroed (the bound of 16 faults). A frame of its own (KT13).
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: the plan's page is below the region's pages, and the region lies inside its VMO
    #[inline(never)]
    fn grow_stack<M: PhysMem>(
        mm: &mut Mm<M>,
        vmos: &mut Vmos,
        jobs: &mut dyn JobsAt,
        plan: &FaultPlan,
        grow: &mut alloc::vec::Vec<(GrowKey, PlanAt)>,
        hold: bool,
    ) -> Result<bool, FaultError> {
        let key = Self::grow_key(plan);
        Self::grow_plan_for(grow, key, hold)?;
        let Some((_, at)) = grow.first_mut() else {
            return Err(FaultError::StackNoMemory);
        };
        let mark = jobs.growth_begin();
        let r = vmos.commit_step(mm, jobs, key.0, (key.2, key.3), true, at);
        jobs.growth_end(mark);
        if r != Ok(false) {
            grow.clear();
        }
        r.map_err(Self::grow_error)
    }

    /// The batch a grow-down fault commits: the `STACK_GROW_PAGES` pages that hold the faulting page, aligned down, clipped to the region.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: the plan's page is below the region's pages, and the region lies inside its VMO
    fn grow_key(plan: &FaultPlan) -> GrowKey {
        let g = abi::user::STACK_GROW_PAGES;
        let (lo, hi) = (plan.vmo_page, plan.vmo_page + plan.pages);
        let aligned = (plan.vmo_page + plan.page) / g * g;
        let first = aligned.max(lo);
        let end = (aligned + g).min(hi);
        (plan.vmo.id, plan.vmo.uid, first, end - first)
    }

    /// What a refused grow-down batch is to the fault: final at once (CONCURRENCY rule 4); a walk that holds the VMO off is the fault's own wait for it.
    fn grow_error(e: VmoError) -> FaultError {
        match e {
            VmoError::Quota => FaultError::StackQuota,
            VmoError::Busy => FaultError::Fenced,
            _ => FaultError::StackNoMemory,
        }
    }

    /// The plan kept for the batch `key` (made, empty, when there is none, or one for another batch: that is no use). A frame of its own (KT13).
    #[inline(never)]
    fn grow_plan_for(
        grow: &mut alloc::vec::Vec<(GrowKey, PlanAt)>,
        key: GrowKey,
        hold: bool,
    ) -> Result<(), FaultError> {
        if grow.first().is_none_or(|(k, _)| *k != key) {
            grow.clear();
            grow.try_reserve_exact(1)
                .map_err(|_| FaultError::StackNoMemory)?;
            grow.push((
                key,
                if hold {
                    PlanAt::one_hold()
                } else {
                    PlanAt::NEW
                },
            ));
        }
        Ok(())
    }

    /// A slice of a grow-down batch's commit: the batch committed and the page found again (`Pg::Got`), or `Pg::More`: the plan spent its slice, the caller ends its section and
    /// asks again (VID4, OD424). A frame of its own (KT13).
    #[inline(never)]
    fn grow_slice<M: PhysMem>(
        mm: &mut Mm<M>,
        vmos: &mut Vmos,
        jobs: &mut dyn JobsAt,
        plan: &FaultPlan,
        fetch_page: u64,
        rs: &mut Resume,
        grow: &mut alloc::vec::Vec<(GrowKey, PlanAt)>,
    ) -> Result<Pg, FaultError> {
        if !Self::grow_stack(mm, vmos, jobs, plan, grow, rs.holds())? {
            return Ok(Pg::More);
        }
        vmos.page_for(
            mm,
            jobs,
            plan.vmo.id,
            fetch_page,
            (plan.write, true, false, plan.viewed),
            None,
            rs,
        )
    }

    /// What the page table shows at `page_va` for an `access` (a frame of its own: KT13).
    #[inline(never)]
    fn leaf_seen<M: PhysMem>(&self, mm: &Mm<M>, page_va: u64, access: Access) -> Seen {
        let Some(existing) = self.table.translate(mm, page_va) else {
            return Seen::Absent;
        };
        let ok = match access {
            Access::Read => existing.perms.read,
            Access::Write => existing.perms.write,
            Access::Exec => existing.perms.exec,
        };
        match (ok, existing.accessed) {
            (false, _) => Seen::Wrong,
            (true, false) => Seen::Aged,
            (true, true) => Seen::Fine,
        }
    }

    /// The region at `va` and the page of it, when the region is there, is not being unmapped and allows `access` (`fault_lookup`). A frame of its own (KT13).
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: the region was found with start <= va, so va - start does not underflow
    #[inline(never)]
    fn fault_region(&self, va: u64, access: Access) -> Result<(u64, u64, &Region), FaultError> {
        let (&start, region) = self
            .regions
            .range(..=va)
            .next_back()
            .ok_or(FaultError::NoRegion)?;
        let page = (va - start) / PAGE_SIZE;
        if page >= region.pages || region.dying {
            return Err(FaultError::NoRegion);
        }
        let allowed = match access {
            Access::Read => region.perms.get().read,
            Access::Write => region.perms.get().write,
            Access::Exec => region.perms.get().exec,
        };
        if !allowed {
            return Err(FaultError::Denied);
        }
        Ok((start, page, region))
    }

    /// The plan of a fault: what the lookup found in `region`. A frame of its own (KT13).
    #[inline(never)]
    fn plan_of(
        (start, page, page_va): (u64, u64, u64),
        region: &Region,
        (write, cow, aged): (bool, bool, bool),
    ) -> FaultPlan {
        FaultPlan {
            start,
            page,
            page_va,
            vmo: region.vmo,
            vmo_page: region.vmo_page,
            perms: region.perms.get(),
            pages: region.pages,
            gen: region.gen,
            write,
            cow,
            aged,
            grows: region.shape.grows(),
            viewed: region.shape.viewed(),
        }
    }

    /// First step of a fault: find the region and check the access. `Mapped` when the page is already mapped and allows it (a spurious
    /// fault); otherwise the plan for the page to fetch.
    #[allow(clippy::arithmetic_side_effects)]
    // INVARIANT: the region was found with start <= va, so va - start does not underflow; page < region.pages bounds the sums
    pub fn fault_lookup<M: PhysMem>(
        &self,
        mm: &Mm<M>,
        va: u64,
        access: Access,
    ) -> Result<Lookup, FaultError> {
        // (NR6: a replacement clears the range with nothing mapped into it meanwhile, so a fault on a page of the range it reserves, a hole or a region it holds,
        // waits for its end and looks again, judged against what it left (an access the old mapping denied may be allowed by the new one, and a hole may be
        // mapped): Linux's order, where `mmap_lock` has the fault wait. The replacer itself makes no fault on its range inside its call)
        if let Some(t) = self.ops.reservation(va, va.saturating_add(1)) {
            debug_assert!(
                self.live_token(t).is_some(),
                "a range reserved by an operation that is not live"
            );
            return Ok(Lookup::Held(t));
        }
        let (start, page, region) = self.fault_region(va, access)?;
        let page_va = start + page * PAGE_SIZE;
        // Already mapped: a spurious fault if the mapping allows the access (for example another hart mapped it first). If it does not,
        // retrying would fault forever: the region allows the access but the translation does not, a page shared copy-on-write under a
        // writable region (MM8), or a translation a chunked protect has not reached yet (the region's permissions changed first). The fault
        // maps the page afresh.
        let mut aged = false;
        let cow = match self.leaf_seen(mm, page_va, access) {
            Seen::Absent => false,
            Seen::Wrong => true,
            // (T321, Svade: the aging pass cleared the flag, and this access is the use it waited for)
            Seen::Aged => {
                aged = true;
                false
            }
            Seen::Fine => {
                return Ok(Lookup::Mapped(MappedPages {
                    first: page_va,
                    last: page_va,
                    replaced: 0,
                    exec: 0,
                }))
            }
        };
        Ok(Lookup::Plan(Self::plan_of(
            (start, page, page_va),
            region,
            (access == Access::Write, cow, aged),
        )))
    }

    /// Last step of a fault: map the page `pfn` the VMO gave for `plan` (and the committed neighbours, fault-around). `Stale` when the
    /// region the plan came from is gone or was replaced since the lookup (an unmap in between): nothing is mapped, and the caller looks
    /// the fault up again.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: the window arithmetic is on page-aligned addresses inside the region
    pub fn fault_map<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        vmos: &mut Vmos,
        plan: &FaultPlan,
        pfn: Pfn,
        own: bool,
    ) -> Result<MappedPages, FaultMapError> {
        let mut around = Around::NONE;
        self.fault_map_with(mm, vmos, plan, (pfn, own), &mut around)
    }

    /// `fault_map` for a fault that looked at its window before the family's lock (`around`).
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: as `fault_map`
    fn fault_map_with<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        vmos: &mut Vmos,
        plan: &FaultPlan,
        (pfn, own): (Pfn, bool),
        around: &mut Around,
    ) -> Result<MappedPages, FaultMapError> {
        self.fault_map_check(plan)?;
        // a page the VMO only inherits is mapped read-only: a write fault copies it first
        let perms = Perms {
            write: plan.perms.write && own,
            ..plan.perms
        };
        if self.block_slot_at(plan.start, plan.page_va) {
            // (a LARGE mapping's block: one leaf for the 2 MiB slot, unless a level-0 table already stands in it, when the page is mapped as any other)
            if let Some(m) = self.fault_map_block(mm, plan, pfn, perms)? {
                return Ok(m);
            }
        }
        self.fault_map_page(mm, vmos, plan, (pfn, perms), around)
    }

    /// The last of `fault_map`: the frame's reference, then the leaf (and the neighbours) under the frames' hold. A frame of its own (KT13).
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: the window arithmetic is on page-aligned addresses inside the region
    #[inline(never)]
    fn fault_map_page<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        vmos: &mut Vmos,
        plan: &FaultPlan,
        (pfn, perms): (Pfn, Perms),
        around: &mut Around,
    ) -> Result<MappedPages, FaultMapError> {
        let page_va = plan.page_va;
        let managed = mm.db.is_managed(pfn);
        if managed {
            mm.db
                .inc(pfn)
                .map_err(|_| FaultMapError::Fault(FaultError::NoMemory))?;
        }
        // (T297: a process's tables were all built and charged when its regions were mapped, so a touch builds none; a table built here would be one
        // no job pays for)
        debug_assert!(
            self.meter.is_none() || self.table.tables_missing(mm, page_va, 1) == 0,
            "a fault in a metered address space would build a page table nobody was charged for"
        );
        if around.lo != u64::MAX && !perms.write && vmos.frozen(plan.vmo.id) {
            if let Some(m) = self.owe_window(mm, vmos, plan, (pfn, perms), around) {
                return Ok(m);
            }
        }
        // (an unmetered space's fault may build a table: built and linked in one frame operation, T311, and published as no family's frames)
        let held = self.meter.is_none() && mm.db.frames_hold();
        let r = self.fault_map_held(mm, vmos, plan, (pfn, perms, managed), around);
        mm.db.frames_release(held);
        r
    }

    /// The start of `fault_map`: the region the plan came from must still be there (`Stale` if not). A frame of its own (KT13).
    #[inline(never)]
    fn fault_map_check(&mut self, plan: &FaultPlan) -> Result<(), FaultMapError> {
        match self.regions.get(&plan.start) {
            // (NR6: the lookup waits for a live replacement, and the space's lock is held from the lookup to here, so no replacement began since)
            Some(r) if r.gen == plan.gen => {
                debug_assert!(
                    !(r.is_replacing() && self.live_token(r.held).is_some()),
                    "a fault maps a page of a region a live replacement holds"
                );
                Ok(())
            }
            _ => Err(FaultMapError::Stale),
        }
    }

    /// Does a block leaf map the page at `page_va` of the region that starts at `start` (T318: the region maps a LARGE VMO and the page's 2 MiB slot lies
    /// whole inside it at the VMO's own alignment)? A frame of its own (KT13).
    #[inline(never)]
    fn block_slot_at(&self, start: u64, page_va: u64) -> bool {
        self.regions.get(&start).is_some_and(|region| {
            region.shape.large()
                && LargeGeo::new(start, region.pages, region.vmo_page)
                    .slot(page_va & !(BLOCK_BYTES - 1))
        })
    }

    /// `fault_map` of a page in a block slot of a LARGE mapping (T318): the leaf for the whole slot, the frames' references taken first (one each, M1).
    /// `pfn` is the frame of the faulting page, so the block's first is the aligned frame below it. `Ok(None)`: a level-0 table stands in the slot (a
    /// replacement left the old mapping's), and the caller maps the page by itself. A frame of its own (KT13).
    #[allow(clippy::arithmetic_side_effects)]
    // INVARIANT: the faulting page lies in its slot, so the block's first frame is `pfn` less the page's index in the slot, which is below 512
    #[inline(never)]
    fn fault_map_block<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        plan: &FaultPlan,
        pfn: Pfn,
        perms: Perms,
    ) -> Result<Option<MappedPages>, FaultMapError> {
        let base_va = plan.page_va & !(BLOCK_BYTES - 1);
        let first = pfn - (plan.page_va - base_va) / PAGE_SIZE;
        if !first.is_multiple_of(BLOCK_PAGES) || !mm.db.is_managed(first) {
            return Ok(None); // (not a block of the allocator's: not reached for a LARGE VMO)
        }
        let undo = |mm: &mut Mm<M>, n: u64| {
            for k in 0..n {
                let dropped = mm.db.dec(first + k);
                debug_assert!(
                    dropped.is_ok(),
                    "the references just taken must be droppable"
                );
            }
        };
        for k in 0..BLOCK_PAGES {
            if mm.db.inc(first + k).is_err() {
                undo(mm, k);
                return Err(FaultMapError::Fault(FaultError::NoMemory));
            }
        }
        // (an unmetered space's fault may build the tables above the leaf: in one frame operation, as `fault_map`'s)
        let held = self.meter.is_none() && mm.db.frames_hold();
        let r = self.table.map_large(mm, base_va, first, 1, perms);
        mm.db.frames_release(held);
        match r {
            Ok(()) => Ok(Some(MappedPages {
                first: base_va,
                last: base_va,
                replaced: 0,
                exec: u64::from(perms.exec),
            })),
            Err(MapError::HugeConflict) => {
                undo(mm, BLOCK_PAGES);
                Ok(None)
            }
            Err(e) => {
                undo(mm, BLOCK_PAGES);
                Err(FaultMapError::Fault(match e {
                    MapError::NoMemory => FaultError::NoMemory,
                    other => FaultError::MapFailed(other),
                }))
            }
        }
    }

    /// `fault_map`'s map of the page and of its neighbours (fault-around). A frame of its own (KT13).
    #[inline(never)]
    fn fault_map_held<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        vmos: &mut Vmos,
        plan: &FaultPlan,
        (pfn, perms, managed): (Pfn, Perms, bool),
        around: &mut Around,
    ) -> Result<MappedPages, FaultMapError> {
        let (page_va, vmo) = (plan.page_va, plan.vmo);
        if let Err(e) = self.table.map(mm, page_va, pfn, perms) {
            if managed {
                let dropped = mm.db.dec(pfn);
                debug_assert!(
                    dropped.is_ok(),
                    "the reference just taken must be droppable"
                );
            }
            return Err(FaultMapError::Fault(match e {
                MapError::NoMemory => FaultError::NoMemory,
                other => FaultError::MapFailed(other),
            }));
        }
        let mut out = MappedPages {
            first: page_va,
            last: page_va,
            replaced: 0,
            exec: u64::from(perms.exec),
        };
        if vmos.kind(vmo.id) == Some(VmoKind::Device) {
            return Ok(out);
        }
        self.fault_around(mm, vmos, plan, &mut out, around);
        Ok(out)
    }

    /// A fault on bytes that are fixed for good (`Vmos::frozen`) maps nothing under the family's lock: it takes the neighbours' references (the faulting
    /// page's is taken) and notes them in `around`, for `map_owed`. `None`, and nothing taken, when the window is not the one looked at.
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: window arithmetic on page-aligned addresses inside the region
    #[inline(never)]
    fn owe_window<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        vmos: &Vmos,
        plan: &FaultPlan,
        (pfn, perms): (Pfn, Perms),
        around: &mut Around,
    ) -> Option<MappedPages> {
        let (lo, page_va) = (around.lo, plan.page_va);
        let at = page_va.checked_sub(lo)? / PAGE_SIZE;
        if at >= FAULT_AROUND_WINDOW_PAGES {
            return None;
        }
        // (the frames of the neighbours that have none yet, the window's pages all in one walk)
        let n = 64 - u64::from(around.absent.leading_zeros());
        let (mask, _) = vmos.window_lookup(
            plan.vmo.id,
            plan.vmo_page + (lo - plan.start) / PAGE_SIZE,
            &mut around.pfns[..n as usize],
        )?;
        let mut out = MappedPages {
            first: page_va,
            last: page_va,
            replaced: 0,
            exec: u64::from(perms.exec),
        };
        let owed = 1u64 << at
            | self.owe_neighbours(
                mm,
                mask & around.absent & !(1 << at),
                perms,
                &mut out,
                around,
            );
        around.pfns[at as usize] = pfn;
        around.perms = perms;
        around.owed = owed;
        Some(out)
    }

    /// A reference on each neighbour of `want` (`owe_window`), `out` growing to cover them: the pages that got one. A frame of its own (KT13).
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: a set bit of `want` is a page of the window, below its length
    #[inline(never)]
    fn owe_neighbours<M: PhysMem>(
        &self,
        mm: &mut Mm<M>,
        mut want: u64,
        perms: Perms,
        out: &mut MappedPages,
        around: &Around,
    ) -> u64 {
        let mut owed = 0;
        while want != 0 {
            let i = want.trailing_zeros();
            want &= want - 1;
            let q = around.pfns[i as usize];
            if mm.db.is_managed(q) && mm.db.inc(q).is_err() {
                break;
            }
            owed |= 1 << i;
            let va = around.lo + u64::from(i) * PAGE_SIZE;
            out.first = out.first.min(va);
            out.last = out.last.max(va);
            out.exec += u64::from(perms.exec);
        }
        owed
    }

    /// Fault-around (`fault_map`): the pages the VMO has committed in the 64 KiB aligned window of `plan`'s page, clipped to the region, that
    /// are not mapped yet are mapped, until one cannot be; `out` grows to cover them. A VMO that inherits nothing, or only shows a root, is looked up once
    /// for the whole window (`Vmos::window_lookup`); any other's pages one by one. A frame of its own (KT13).
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: the window arithmetic is on page-aligned addresses inside the region
    #[inline(never)]
    fn fault_around<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        vmos: &Vmos,
        plan: &FaultPlan,
        out: &mut MappedPages,
        around: &mut Around,
    ) {
        let (start, page_va, vmo) = (plan.start, plan.page_va, plan.vmo.id);
        let window = FAULT_AROUND_WINDOW_PAGES * PAGE_SIZE;
        let lo = (page_va & !(window - 1)).max(start);
        let hi = ((page_va & !(window - 1)) + window).min(start + plan.pages * PAGE_SIZE);
        let first = plan.vmo_page + (lo - start) / PAGE_SIZE;
        let n = ((hi - lo) / PAGE_SIZE) as usize;
        // (the frames go into the space's scratch, not the stack: KT13)
        let found = vmos.window_lookup(vmo, first, &mut around.pfns[..n]);
        // (every page of the window but the faulting one; with an index to ask, those with a frame in it)
        let mut want = found.map_or(u64::MAX >> (64 - n), |(mask, _)| mask)
            & !(1 << ((page_va - lo) / PAGE_SIZE));
        // (those seen mapped before the family's lock need no frame)
        if around.lo == lo {
            want &= around.absent;
        }
        let writable = found.map(|(_, writable)| writable);
        self.fault_around_pages(mm, vmos, plan, (lo, first, want, writable), out, around);
    }

    /// The pages `want` of the window at `lo` (`fault_around`), one after another: their frames from the window's lookup, `around.pfns` with
    /// `writable`, or, with none, asked of the VMO page by page (`first`: the VMO's page at `lo`). A frame of its own (KT13).
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: a set bit of `want` is a page of the window, below its length
    #[inline(never)]
    fn fault_around_pages<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        vmos: &Vmos,
        plan: &FaultPlan,
        (lo, first, mut want, writable): (u64, u64, u64, Option<u64>),
        out: &mut MappedPages,
        around: &Around,
    ) {
        while want != 0 {
            let i = u64::from(want.trailing_zeros());
            want &= want - 1;
            let frame = match writable {
                Some(w) => Some((around.pfns[i as usize], w >> i & 1 != 0)),
                None => vmos.neighbour_frame(plan.vmo.id, first + i),
            };
            let q = lo + i * PAGE_SIZE;
            if frame.is_some_and(|f| self.fault_around_page(mm, plan, q, f, out)) {
                break;
            }
        }
    }

    /// One neighbour `q` of a fault-around (`fault_around`), whose frame the VMO gave: mapped if it is not mapped yet. Whether
    /// the fault-around is to stop (a reference or a table could not be had). A frame of its own (KT13).
    #[inline(never)]
    fn fault_around_page<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        plan: &FaultPlan,
        q: u64,
        (qpfn, qown): (Pfn, bool),
        out: &mut MappedPages,
    ) -> bool {
        // (as `fault_map`: a page the VMO only inherits is mapped read-only)
        let perms = Perms {
            write: plan.perms.write && qown,
            ..plan.perms
        };
        if self.table.translate(mm, q).is_some() {
            return false;
        }
        debug_assert!(
            self.meter.is_none() || self.table.tables_missing(mm, q, 1) == 0,
            "a fault-around in a metered address space would build a page table nobody was charged for"
        );
        let qmanaged = mm.db.is_managed(qpfn);
        if qmanaged && mm.db.inc(qpfn).is_err() {
            return true;
        }
        if self.table.map(mm, q, qpfn, perms).is_err() {
            if qmanaged {
                let _ = mm.db.dec(qpfn);
            }
            return true;
        }
        out.first = out.first.min(q);
        out.last = out.last.max(q);
        out.exec = out.exec.saturating_add(u64::from(perms.exec));
        false
    }

    /// Unmap everything and free the tables of a process whose table shares the kernel's
    /// upper half (`PageTable::new_with_kernel_half`): the shared half is left alone.
    pub fn destroy_user<M: PhysMem>(self, mm: &mut Mm<M>, vmos: &mut Vmos, jobs: &mut dyn JobsAt) {
        self.destroy_user_in(&mut crate::vmofam::Single::new(mm, vmos, jobs));
    }

    /// `destroy_user` with each VMO reached through its family (T305 B).
    pub fn destroy_user_in<M: PhysMem>(mut self, mem: &mut dyn crate::vmofam::MemAccess<M>) {
        let starts: alloc::vec::Vec<u64> = self.regions.keys().copied().collect();
        for start in starts {
            let _ = self.unmap_region_in(mem, start);
        }
        self.table.destroy_user(mem.mm());
    }

    /// Unmap up to `budget` pages of a dying address space, lowest first, and say whether nothing is left mapped (L19: a process's teardown runs in
    /// chunks, with the memory locks let go between them, so that no section is proportional to what the process mapped). Only a space no thread can
    /// run in or fault in (its process is gone from the table): nothing is kept consistent for a fault in between, and a region is cut from the front as
    /// its pages go. A region's reference on its VMO is dropped with its last page, as `unmap_region` drops it.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: n <= region.pages and the region's range was checked when it was inserted; budget >= n
    pub fn destroy_user_chunk<M: PhysMem>(
        &mut self,
        mm: &mut Mm<M>,
        vmos: &mut Vmos,
        jobs: &mut dyn JobsAt,
        budget: u64,
    ) -> bool {
        let mut mem = crate::vmofam::Single::new(mm, vmos, jobs);
        let mut gone = Gone::new();
        let done = self.destroy_user_chunk_in(&mut mem, budget, &mut gone);
        gone.release(&mut mem); // (one store, its locks the caller's throughout: as before T305 B)
        done
    }

    /// `destroy_user_chunk` with each VMO reached through its family (T305 B). The references of the regions that went are put in `gone`, for
    /// the caller to give back after its shootdown (TLB2, as `unmap_step_in`); the chunk stops when `gone` is full.
    pub fn destroy_user_chunk_in<M: PhysMem>(
        &mut self,
        mem: &mut dyn crate::vmofam::MemAccess<M>,
        budget: u64,
        gone: &mut Gone,
    ) -> bool {
        let (mut ptes, mut scan) = (budget, budget.saturating_mul(SCAN_PER_PTE));
        while ptes > 0 && scan > 0 && !gone.is_full() {
            let Some((&start, _)) = self.regions.iter().next() else {
                return true;
            };
            self.clear_front(mem, start, &mut ptes, &mut scan, gone);
        }
        self.regions.is_empty()
    }

    /// Free up to `budget` of a dying space's page tables (after `destroy_user_chunk` said it is done), and say whether none is left: the tables of a
    /// huge sparse mapping go in slices, as its pages did (T297, X4). `finish_destroy_user` then frees the root.
    pub fn destroy_tables_chunk<M: PhysMem>(&mut self, mm: &mut Mm<M>, budget: u64) -> bool {
        self.batch.note_tables();
        self.table.free_user_tables_step(mm, budget)
    }

    /// The end of `destroy_user_chunk`'s work, once it has said it is done: free the tables of a process whose
    /// table shares the kernel's upper half.
    pub fn finish_destroy_user<M: PhysMem>(self, mm: &mut Mm<M>) {
        self.table.destroy_user(mm);
    }

    /// `finish_destroy_user` on a space the caller keeps (NR5: the kernel's teardown passes the space by reference, which holds one copy of it on the stack, not
    /// three, KT13): its table is freed, and what stays is a vacant one.
    pub fn finish_destroy_user_in_place<M: PhysMem>(&mut self, mm: &mut Mm<M>) {
        core::mem::replace(&mut self.table, PageTable::vacant()).destroy_user(mm);
    }

    /// Unmap everything and free the tables.
    pub fn destroy<M: PhysMem>(self, mm: &mut Mm<M>, vmos: &mut Vmos, jobs: &mut dyn JobsAt) {
        self.destroy_in(&mut crate::vmofam::Single::new(mm, vmos, jobs));
    }

    /// `destroy` with each VMO reached through its family (T305 B).
    pub fn destroy_in<M: PhysMem>(mut self, mem: &mut dyn crate::vmofam::MemAccess<M>) {
        let starts: alloc::vec::Vec<u64> = self.regions.keys().copied().collect();
        for start in starts {
            let _ = self.unmap_region_in(mem, start);
        }
        self.table.destroy(mem.mm());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::job::{Jobs, Limits};

    /// The audit refuses a copy-log entry that names a hidden node (OD285 (5): a logged node is a writer's, never hidden): the entry is planted here, where the
    /// log is reachable, since no call of the store can make one (`kcore/tests/subtree_cursor.rs` runs the calls that must never make one).
    #[test]
    fn the_audit_refuses_an_entry_that_names_a_hidden_node() {
        let (mut vmos, mut jobs) = (Vmos::new(), Jobs::new());
        let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
        vmos.reserve_n(2).unwrap();
        let src = vmos
            .create_in(&mut jobs, 4, job, vmos.host_uids(1))
            .unwrap();
        let child = vmos
            .child_prepare(
                &mut jobs,
                src.id,
                0,
                4,
                job,
                ChildMode::Snapshot,
                vmos.host_uids(2),
            )
            .unwrap();
        vmos.child_attach(&mut jobs, child.id, src.id, 0, 4, ChildMode::Snapshot);
        let hidden = vmos
            .parent_of(src.id)
            .expect("a hidden node over the source");
        assert!(vmos.is_hidden(hidden));
        assert_eq!(vmos.audit_families(true), Ok(()));
        let uid = vmos.uid(hidden).unwrap();
        vmos.copy_log.reserve(7).unwrap();
        vmos.copy_log.log(7, (hidden, uid), 0);
        assert_eq!(
            vmos.audit_families(true),
            Err("a copy-log entry names a hidden node")
        );
    }
}
