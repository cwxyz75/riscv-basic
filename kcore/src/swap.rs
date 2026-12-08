//! Swap in the kernel (T324, KERNEL-V1-SPEC 4.3 and 4.7 as amended 2026-12-01, OD254): anonymous pages written out to a swap area through a user-mode swap
//! pager and read back on a fault. Pure: the kernel blocks and wakes the threads, takes a page's mappings away and writes the request messages; this decides
//! which page is where, and it is the one place a page's frame is freed for swap.
//!
//! **A page lives in exactly one place** (the rule of docs/prompts/reclaim.md): a frame (its entry in the family's page index is the frame), a slot (the entry
//! is `Entry::Swap`), or in transit (the entry is the frame, the page is in the transit state, the frame is pinned, and the slot is reserved: a write is in
//! flight). A frame is freed only by [`out_done`], when the swap pager acknowledged the write and the page was not touched since.
//!
//! **The window.** A swap pager registers an area with a *window*: pages of its own VMO, pinned by the kernel for as long as the area lives, in which the
//! kernel stages one page of a write (copied in before the request is sent) or one page of a read (copied out when the pager says it is done). The window
//! is the bound on the pages in flight, and it is the memory the I/O of a real swap pager is mapped to once. A request is five words on the area's channel
//! (`abi::swap`); the pager answers with `swap_done(area, index, status)`.
//!
//! **A read-back is a pager's request.** A touch of a page that is out on swap is a [`crate::aspace::PagerNeed`] whose pager is the area the slot names, so
//! the wait, the wake, the death of the pager and the PAGER exception are `kcore::pager::Pagers`'s, unchanged (PG1).
//!
//! **Locks.** `Swap` is held under the object lock with the family's section of the page it acts on; the slot map is the machine's (`kcore::swapmap`,
//! LGS2: a slot is claimed and freed by a compare-and-swap, with no lock). Nothing here waits.

use crate::aspace::PagerNeed;
use crate::frame::Pfn;
use crate::job::SWAP_AREA_SHIFT;
use crate::pagetable::PhysMem;
use crate::vmofam::MemAccess;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// Swap has been attached at least once since boot (set by the first `swap_attach`, never cleared): the sweeps look for anonymous pages only then, so
/// a system that never attaches an area does no work for swap.
static ON: AtomicBool = AtomicBool::new(false);

/// Is swap on (an area was attached once)?
pub fn on() -> bool {
    ON.load(Ordering::Relaxed)
}

/// Swap is on from now.
pub fn set_on() {
    ON.store(true, Ordering::Relaxed);
}

/// Some family may hold a resident anonymous page the swap-out sweep can take (the kernel's list of such families is not empty): the idle loop's cheap test.
pub static SWAP_PENDING: AtomicBool = AtomicBool::new(false);

/// The idle loops' backoff for the swap-out sweep (the reclaim sweep's, `reclaim::IDLE`, with its own state: a batch that queued nothing leaves swap alone for a while).
pub static IDLE: crate::reclaim::IdleBackoff = crate::reclaim::IdleBackoff::new();

/// Write-outs between `out_begin` and the end of `out_stage`/`out_abandon`: a frame is pinned for the write-out and its page may have left its VMO meanwhile, in
/// which case the pin is the frame's only holder and no term of the ledger counts it (J6 L1). The audit waits for this to be 0.
static STAGING: AtomicU64 = AtomicU64::new(0);

/// How many write-outs are between their begin and their stage (the ledger's audit is not read while any is).
pub fn staging() -> u64 {
    STAGING.load(Ordering::Acquire)
}

static WRITTEN: AtomicU64 = AtomicU64::new(0);
static READ: AtomicU64 = AtomicU64::new(0);
static GIVEN_UP: AtomicU64 = AtomicU64::new(0);
static FAILED: AtomicU64 = AtomicU64::new(0);

/// Pages written out and acknowledged, read back, write-outs given up (the page was touched, moved, or the write failed), and read-backs that failed.
pub fn counts() -> (u64, u64, u64, u64) {
    (
        WRITTEN.load(Ordering::Relaxed),
        READ.load(Ordering::Relaxed),
        GIVEN_UP.load(Ordering::Relaxed),
        FAILED.load(Ordering::Relaxed),
    )
}

/// The most pages a window holds (the most pages in flight for one area).
pub const WINDOW_MAX: usize = 64;

/// The wait of a thread that found the machine out of frames and a write-out under way: its `vmo` in `Pagers` (no VMO has this id: a family's tag is below
/// 2^32 in the high half), ended by the next write that is acknowledged.
pub const ROOM_VMO: u64 = u64::MAX;

/// What an I/O in flight is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Page `page` of `vmo` (frame `pfn`, pinned) is being written to `slot`.
    Write,
    /// The page that is out at `slot` is being read into `pfn`, a frame allocated for it and in no index yet.
    Read,
}

/// One request to the swap pager: the window page it uses is the table's index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Io {
    pub kind: Kind,
    pub vmo: u64,
    pub page: u64,
    /// The slot, a global number (`Jobs::swap_alloc`).
    pub slot: u64,
    pub pfn: Pfn,
    /// The request was written to the area's channel.
    pub sent: bool,
}

struct Area {
    pager: u64,
    /// The VMO the window is (held by the area: `Vmos::hold_swap_window`).
    window_vmo: u64,
    /// The pinned frames of the window.
    window: Vec<Pfn>,
    /// One entry per window page: the I/O that has it, if one.
    io: Vec<Option<Io>>,
    alive: bool,
}

/// Every swap area and the I/O in flight on it. The tables are made at attach (their room reserved then), so no I/O allocates.
#[derive(Default)]
pub struct Swap {
    areas: Vec<Area>,
}

/// What `Swap::attach` refuses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttachError {
    NoMemory,
    Exists,
}

impl Swap {
    pub fn new() -> Swap {
        Swap::default()
    }

    /// Register area `pager` with the frames of its window (the caller pinned them). Nothing changes on an error.
    pub fn attach(
        &mut self,
        pager: u64,
        window_vmo: u64,
        window: Vec<Pfn>,
    ) -> Result<(), AttachError> {
        if self.areas.iter().any(|a| a.pager == pager) {
            return Err(AttachError::Exists);
        }
        let mut io: Vec<Option<Io>> = Vec::new();
        io.try_reserve_exact(window.len())
            .map_err(|_| AttachError::NoMemory)?;
        io.resize(window.len(), None);
        self.areas
            .try_reserve(1)
            .map_err(|_| AttachError::NoMemory)?;
        self.areas.push(Area {
            pager,
            window_vmo,
            window,
            io,
            alive: true,
        });
        Ok(())
    }

    /// Remove an area that was just attached and has no I/O (the attach's caller could not finish: nothing else was done): its window frames, for the caller to unpin.
    pub fn detach(&mut self, pager: u64) -> Vec<Pfn> {
        match self.areas.iter().position(|a| a.pager == pager) {
            Some(i) => self.areas.remove(i).window,
            None => Vec::new(),
        }
    }

    fn area(&self, pager: u64) -> Option<&Area> {
        self.areas.iter().find(|a| a.pager == pager)
    }

    fn area_mut(&mut self, pager: u64) -> Option<&mut Area> {
        self.areas.iter_mut().find(|a| a.pager == pager)
    }

    /// Is `pager` a swap area (alive or dead)?
    pub fn is_area(&self, pager: u64) -> bool {
        self.area(pager).is_some()
    }

    /// Is the area alive?
    pub fn alive(&self, pager: u64) -> bool {
        self.area(pager).is_some_and(|a| a.alive)
    }

    /// Is any area alive?
    pub fn any_alive(&self) -> bool {
        self.areas.iter().any(|a| a.alive)
    }

    /// The ids of the areas, for a caller to walk (a small table).
    pub fn area_ids(&self) -> impl Iterator<Item = u64> + '_ {
        self.areas.iter().map(|a| a.pager)
    }

    /// A window page with no I/O on it (the lowest), of an area that is alive.
    pub fn free_index(&self, pager: u64) -> Option<usize> {
        let a = self.area(pager).filter(|a| a.alive)?;
        a.io.iter().position(Option::is_none)
    }

    /// The window's frame for index `idx`.
    pub fn window_pfn(&self, pager: u64, idx: usize) -> Option<Pfn> {
        self.area(pager)?.window.get(idx).copied()
    }

    /// How many pages the window holds.
    pub fn window_len(&self, pager: u64) -> usize {
        self.area(pager).map_or(0, |a| a.window.len())
    }

    /// The I/O on window page `idx`.
    pub fn io(&self, pager: u64, idx: usize) -> Option<Io> {
        self.area(pager)?.io.get(idx).copied().flatten()
    }

    fn put(&mut self, pager: u64, idx: usize, io: Io) -> bool {
        match self
            .area_mut(pager)
            .and_then(|a| a.io.get_mut(idx))
            .filter(|s| s.is_none())
        {
            Some(s) => {
                *s = Some(io);
                true
            }
            None => false,
        }
    }

    fn take(&mut self, pager: u64, idx: usize) -> Option<Io> {
        self.area_mut(pager)?.io.get_mut(idx)?.take()
    }

    /// The index of the read in flight for page `page` of `vmo`, if one (a second reader of the page joins it).
    pub fn find_read(&self, pager: u64, vmo: u64, page: u64) -> Option<usize> {
        self.area(pager)?
            .io
            .iter()
            .position(|s| s.is_some_and(|i| i.kind == Kind::Read && i.vmo == vmo && i.page == page))
    }

    /// The oldest request not yet written to the area's channel, with its window index (the lowest index first: the kernel writes them in that order).
    pub fn unsent(&self, pager: u64) -> Option<(usize, Io)> {
        let a = self.area(pager)?;
        a.io.iter()
            .enumerate()
            .find_map(|(i, s)| s.filter(|io| !io.sent).map(|io| (i, io)))
    }

    /// Is an I/O in flight for page `page` of VMO `vmo` on any area (a read or a write)? A page is never put out again while one is: the answer of the first
    /// could be taken for the second's, when the page was dropped and made again meanwhile.
    pub fn busy(&self, vmo: u64, page: u64) -> bool {
        self.areas.iter().any(|a| {
            a.io.iter()
                .any(|s| s.is_some_and(|i| i.vmo == vmo && i.page == page))
        })
    }

    /// The request on window page `idx` was written.
    pub fn mark_sent(&mut self, pager: u64, idx: usize) {
        if let Some(Some(io)) = self.area_mut(pager).and_then(|a| a.io.get_mut(idx)) {
            io.sent = true;
        }
    }

    /// Writes in flight on the area.
    pub fn writes(&self, pager: u64) -> usize {
        self.area(pager).map_or(0, |a| {
            a.io.iter()
                .filter(|s| s.is_some_and(|i| i.kind == Kind::Write))
                .count()
        })
    }

    /// Writes in flight on every area (the audit: each holds a slot for a page that still has its frame).
    pub fn writes_all(&self) -> u64 {
        self.areas.iter().map(|a| self.writes(a.pager) as u64).sum()
    }

    /// Reads in flight on every area (each has a frame allocated for a page that is in no index yet).
    pub fn reads_all(&self) -> u64 {
        self.areas
            .iter()
            .map(|a| {
                a.io.iter()
                    .filter(|s| s.is_some_and(|i| i.kind == Kind::Read))
                    .count() as u64
            })
            .sum()
    }

    /// I/O in flight on every area.
    pub fn in_flight(&self) -> usize {
        self.areas
            .iter()
            .map(|a| a.io.iter().filter(|s| s.is_some()).count())
            .sum()
    }

    /// Is there a request waiting for room in the channel of `pager`?
    pub fn has_unsent(&self, pager: u64) -> bool {
        self.unsent(pager).is_some()
    }

    /// Take one I/O of an area off the table (the caller undoes it): `None` when none is left.
    fn take_any(&mut self, pager: u64) -> Option<Io> {
        let a = self.area_mut(pager)?;
        a.io.iter_mut().find_map(Option::take)
    }

    /// The window frames of an area, taken off it (the caller unpins them).
    fn take_window(&mut self, pager: u64) -> Vec<Pfn> {
        self.area_mut(pager)
            .map(|a| core::mem::take(&mut a.window))
            .unwrap_or_default()
    }
}

/// What `out_stage` says about a page's write-out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    /// The request is queued: window index, and the slot's local number (what the request carries).
    Staged { idx: usize, local: u64 },
    /// Given up: the page is as it was (clean, its frame unpinned) and nothing is reserved.
    GivenUp,
    /// Given up for want of a window page or a slot: the caller stops starting writes on this area for now.
    Full,
}

/// Begin the write-out of page `page` of VMO `id` (T324): the page is put in transit and its frame is pinned, in one section of the family (so the
/// page and its pin cannot part). `None`, and nothing changed, when the page is not one the sweep may take (see `Vmos::swap_begin`) or the pin cannot be
/// had. The caller now takes every mapping of the page away and has every hart drop its translations (TLB2), then `out_stage`s it.
pub fn out_begin<M: PhysMem>(mem: &mut dyn MemAccess<M>, id: u64, page: u64) -> Option<Pfn> {
    let s = mem.fam(id);
    let pfn = {
        let db = &s.mm.db;
        s.vmos.swap_begin(id, page, &|f| db.is_pinned(f))?
    };
    if s.mm.db.pin(pfn).is_err() {
        s.vmos.swap_cancel(id, page, pfn);
        return None;
    }
    STAGING.fetch_add(1, Ordering::AcqRel);
    Some(pfn)
}

/// Give up a write-out that began (`out_begin`) and was not staged: the page is clean again if it is still in transit, and the pin is given back (the frame
/// is freed if the page went and the pin was all that held it).
pub fn out_abandon<M: PhysMem>(mem: &mut dyn MemAccess<M>, id: u64, page: u64, pfn: Pfn) {
    mem.fam(id).vmos.swap_cancel(id, page, pfn);
    unpin_staging(mem, pfn);
    GIVEN_UP.fetch_add(1, Ordering::Relaxed);
}

/// The pin of a write-out that ends its staging (the page is staged, or the write-out is given up) goes, and the write-out is no longer between its begin and
/// its stage. The frame may be the pin's alone (its page left its VMO meanwhile): it is freed here, under the frame lock and no family's section, since no
/// family counts it.
fn unpin_staging<M: PhysMem>(mem: &mut dyn MemAccess<M>, pfn: Pfn) {
    let _ = mem.mm().db.unpin(pfn);
    STAGING.fetch_sub(1, Ordering::AcqRel);
}

/// `out_stage`'s claim: the page is still in transit with frame `pfn`, held by nothing but its index and the pin (the frame has the index's reference and the
/// pin's and no other: nothing maps it and nothing else holds it), and a slot of `area` is free: the slot. Otherwise the write-out is given up and `Err` says
/// how. A frame of its own (KT13).
#[inline(never)]
fn stage_claim<M: PhysMem>(
    mem: &mut dyn MemAccess<M>,
    area: u64,
    id: u64,
    page: u64,
    pfn: Pfn,
) -> Result<u64, Stage> {
    let s = mem.fam(id);
    let held = s.vmos.swap_transit_frame(id, page) == Some(pfn)
        && s.mm.db.refs(pfn) == Some(2)
        && s.mm.db.pins(pfn) == Some(1);
    if !held {
        out_abandon(mem, id, page, pfn);
        return Err(Stage::GivenUp);
    }
    let Some(slot) = s.jobs.machine().swap().alloc(area) else {
        out_abandon(mem, id, page, pfn);
        return Err(Stage::Full);
    };
    Ok(slot)
}

/// Stage the write of page `page` of VMO `id` (frame `pfn`, begun with `out_begin`, its mappings gone) on `area`: if the page is still in transit with that
/// frame and held by nothing but its index and the pin (no mapping, no device: a mapping made since would have ended the transit), a slot and a window
/// page are taken, the frame is copied into the window page and the request is queued (`Swap::unsent`). Otherwise the write-out is given up.
pub fn out_stage<M: PhysMem>(
    mem: &mut dyn MemAccess<M>,
    swap: &mut Swap,
    area: u64,
    id: u64,
    page: u64,
    pfn: Pfn,
) -> Stage {
    if swap.busy(id, page) {
        out_abandon(mem, id, page, pfn);
        return Stage::GivenUp;
    }
    let Some(idx) = swap.free_index(area) else {
        out_abandon(mem, id, page, pfn);
        return Stage::Full;
    };
    let Some(wpfn) = swap.window_pfn(area, idx) else {
        out_abandon(mem, id, page, pfn);
        return Stage::Full;
    };
    let slot = match stage_claim(mem, area, id, page, pfn) {
        Ok(slot) => slot,
        Err(stage) => return stage,
    };
    crate::aspace::copy_frame(mem.fam(id).mm, pfn, wpfn);
    // (the copy is made: the frame is held by its index alone from here, and the page's own changes, which end the transit, are what the answer checks)
    unpin_staging(mem, pfn);
    let io = Io {
        kind: Kind::Write,
        vmo: id,
        page,
        slot,
        pfn,
        sent: false,
    };
    // (the index was free: `free_index` said so)
    let _ = swap.put(area, idx, io);
    Stage::Staged {
        idx,
        local: slot & ((1 << SWAP_AREA_SHIFT) - 1),
    }
}

/// What the swap pager's answer to a write did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// The page is out on swap and its frame is free (the waiters for room are owed a wake).
    Swapped,
    /// The page is where it was (touched, moved, or the write failed): its slot went back and its frame was unpinned.
    Kept,
    /// No I/O of that kind on that index (a stray or repeated answer): nothing changed.
    Stray,
}

/// The swap pager says the write on window page `idx` of `area` is done: `ok` it was written. If so and the page was not touched since, its entry becomes
/// the slot and **only now is the frame freed** (the pin and the index's reference go in this section). Otherwise the page keeps its frame, the slot goes back
/// and the pin is given up.
pub fn out_done<M: PhysMem>(
    mem: &mut dyn MemAccess<M>,
    swap: &mut Swap,
    area: u64,
    idx: usize,
    ok: bool,
) -> Outcome {
    match swap.io(area, idx) {
        Some(io) if io.kind == Kind::Write => {}
        _ => return Outcome::Stray,
    }
    let Some(io) = swap.take(area, idx) else {
        return Outcome::Stray;
    };
    let s = mem.fam(io.vmo);
    // (the index's reference is the frame's only holder: a mapping made since (a fault-around, a takeover's copy) or a pin means a store may be in the frame that the copy
    // lacks, or the frame is another page's now)
    let alone = s.mm.db.refs(io.pfn) == Some(1) && s.mm.db.pins(io.pfn) == Some(0);
    if ok && alone && s.vmos.swap_commit(io.vmo, io.page, io.pfn, io.slot) {
        // (the page is the slot's now; the index's reference was all that held the frame)
        let _ = s.mm.db.dec(io.pfn);
        WRITTEN.fetch_add(1, Ordering::Relaxed);
        return Outcome::Swapped;
    }
    s.vmos.swap_cancel(io.vmo, io.page, io.pfn);
    s.jobs.machine().swap().free(io.slot);
    GIVEN_UP.fetch_add(1, Ordering::Relaxed);
    Outcome::Kept
}

/// What `in_begin` found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fetch {
    /// A read was queued (window index): the waiter registers and the request is flushed.
    Started(usize),
    /// A read of the page is in flight already: the waiter joins it.
    Joined,
    /// The page is not out on swap any more (it was read back, or its VMO went): nothing to wait for.
    Gone,
    /// The area is dead or not one: the wait fails as a pager's death does.
    Dead,
    /// No window page is free: wait for one (any answer frees one).
    NoWindow,
    /// No frame for the page: the machine is full (the caller makes room by writing pages out, and waits).
    NoFrame,
}

/// A thread needs page `need.page` of `need.vmo`, which is out on swap at the slot of area `need.pager` (T324): queue a read of it, once per page however
/// many wait. The frame it is read into is allocated now (the page is committed: it is paid for) and is in no index until `in_done`.
pub fn in_begin<M: PhysMem>(mem: &mut dyn MemAccess<M>, swap: &mut Swap, need: PagerNeed) -> Fetch {
    let area = need.pager;
    if !swap.alive(area) {
        return Fetch::Dead;
    }
    let s = mem.fam(need.vmo);
    let Some(slot) = s.vmos.swap_still_needed(need) else {
        return Fetch::Gone;
    };
    if swap.find_read(area, need.vmo, need.page).is_some() {
        return Fetch::Joined;
    }
    let Some(idx) = swap.free_index(area) else {
        return Fetch::NoWindow;
    };
    let Some(pfn) = s.mm.db.alloc() else {
        return Fetch::NoFrame;
    };
    let io = Io {
        kind: Kind::Read,
        vmo: need.vmo,
        page: need.page,
        slot,
        pfn,
        sent: false,
    };
    if !swap.put(area, idx, io) {
        let _ = s.mm.db.dec(pfn);
        return Fetch::NoWindow;
    }
    Fetch::Started(idx)
}

/// What the swap pager's answer to a read did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Read {
    /// The page is in a frame again, in its place; the waiters are owed a wake (`Pagers::supply`).
    Brought {
        vmo: u64,
        page: u64,
    },
    /// The read failed: the page is still out on swap (its slot kept), its frame is freed; the waiters fail.
    Failed {
        vmo: u64,
        page: u64,
    },
    /// The page went (its VMO was destroyed or decommitted) while the read was in flight: the frame is freed; the waiters are woken to look again.
    Gone {
        vmo: u64,
        page: u64,
    },
    Stray,
}

/// The swap pager says the read on window page `idx` of `area` is done.
pub fn in_done<M: PhysMem>(
    mem: &mut dyn MemAccess<M>,
    swap: &mut Swap,
    area: u64,
    idx: usize,
    ok: bool,
) -> Read {
    match swap.io(area, idx) {
        Some(io) if io.kind == Kind::Read => {}
        _ => return Read::Stray,
    }
    let wpfn = swap.window_pfn(area, idx);
    let Some(io) = swap.take(area, idx) else {
        return Read::Stray;
    };
    let (vmo, page) = (io.vmo, io.page);
    match wpfn {
        Some(w) if ok => {
            crate::aspace::copy_frame(mem.mm(), w, io.pfn);
            // (the page still waits for this very slot: the frame becomes the page's, and the slot goes back)
            {
                let s = mem.fam(vmo);
                if s.vmos.swap_slot_at(vmo, page) == Some(io.slot)
                    && s.vmos.swap_in_page(vmo, page, io.pfn) == Some(io.slot)
                {
                    s.jobs.machine().swap().free(io.slot);
                    READ.fetch_add(1, Ordering::Relaxed);
                    return Read::Brought { vmo, page };
                }
            }
            // (a frame of no family's: its VMO may be gone with its family, so it goes back under the frame lock alone)
            let _ = mem.mm().db.dec(io.pfn);
            Read::Gone { vmo, page }
        }
        _ => {
            let _ = mem.mm().db.dec(io.pfn);
            FAILED.fetch_add(1, Ordering::Relaxed);
            Read::Failed { vmo, page }
        }
    }
}

/// Area `area`'s swap pager died (T324; KERNEL-V1-SPEC 4.4 and 4.7 as amended 2026-12-01): every I/O in flight is undone (a write: the page keeps its frame,
/// its slot goes back, its pin is given up; a read: its frame is freed and the page stays out on swap, where a touch is a PAGER exception from now on), the
/// window is unpinned, and the commit limit falls by the area's slots. Nothing committed is taken away. Idempotent. Returns the slots the area had.
pub fn die<M: PhysMem>(mem: &mut dyn MemAccess<M>, swap: &mut Swap, area: u64) -> u64 {
    let was_alive = swap
        .area_mut(area)
        .is_some_and(|a| core::mem::replace(&mut a.alive, false));
    if !was_alive {
        return 0;
    }
    while let Some(io) = swap.take_any(area) {
        let s = mem.fam(io.vmo);
        match io.kind {
            Kind::Write => {
                s.vmos.swap_cancel(io.vmo, io.page, io.pfn);
                s.jobs.machine().swap().free(io.slot);
                GIVEN_UP.fetch_add(1, Ordering::Relaxed);
            }
            Kind::Read => {
                let _ = mem.mm().db.dec(io.pfn);
                FAILED.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
    // (the window frames were pinned at attach: the pins go now, and the area's hold on the window VMO)
    let window_vmo = swap.area(area).map(|a| a.window_vmo);
    let frames = swap.take_window(area);
    {
        let db = &mut mem.mm().db;
        for pfn in frames {
            let _ = db.unpin(pfn);
        }
    }
    if let Some(wv) = window_vmo {
        let f = mem.fam(wv);
        f.vmos.release_swap_window(f.mm, f.jobs, wv);
    }
    // (a dead area has no I/O and no window: it is gone from the table, and what was on it fails as a page of a dead pager does)
    swap.areas.retain(|a| a.pager != area);
    mem.jobs().swap_kill(area)
}

/// The area a slot names (`slot >> SWAP_AREA_SHIFT`).
pub fn area_of(slot: u64) -> u64 {
    slot >> SWAP_AREA_SHIFT
}
