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
//! the wait, the wake, the death of the pager and the PAGER exception are a pager's (`kcore::pager`), unchanged (PG1).
//!
//! **Locks** (OMM1). An [`Area`] is in its pager object's body, under that object's `OBJ`; a family's section (`VMO`) is taken under it (SCHED-SMP-SPEC
//! amendment 2026-12-08 (l)). The areas' table (`AREA_OBJ`, `AREA_NO`) is read and written with no lock; the slot map is the machine's (`kcore::swapmap`,
//! LGS2: a slot is claimed and freed by a compare-and-swap, with no lock). Nothing here waits.

use crate::aspace::{PagerNeed, VmoRef};
use crate::frame::Pfn;
use crate::job::SWAP_AREA_SHIFT;
use crate::object::ObjId;
use crate::pagetable::PhysMem;
use crate::vmofam::MemAccess;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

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

/// The wait of a thread that found the machine out of frames and a write-out under way: its `vmo` in the area's list of waiters (no VMO has this id: a family's tag is below
/// 2^32 in the high half; nor this uid: uids stop at `vmofam::UID_LIMIT`), ended by the next write that is acknowledged.
pub const ROOM_VMO: VmoRef = VmoRef {
    id: u64::MAX,
    uid: u64::MAX,
};

/// What an I/O in flight is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Page `page` of `vmo` (frame `pfn`, pinned) is being written to `slot`.
    Write,
    /// The page that is out at `slot` is being read into `pfn`, a frame allocated for it and in no index yet.
    Read,
}

/// An I/O's request is not written to the area's channel yet.
pub const IO_UNSENT: u8 = 0;
/// An I/O's request is claimed by a flusher that writes it with no lock held (OMM1, P6: the pager's claim, for an area's slots).
pub const IO_SENDING: u8 = 1;
/// An I/O's request is on the channel: the pager may answer it.
pub const IO_SENT: u8 = 2;

/// One request to the swap pager: the window page it uses is the table's index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Io {
    pub kind: Kind,
    /// The VMO whose page this is: a `VmoRef`, so an answer that comes after the VMO went (and its place was made again) finds it gone (OD415).
    pub vmo: VmoRef,
    pub page: u64,
    /// The slot, a global number (`Jobs::swap_alloc`).
    pub slot: u64,
    pub pfn: Pfn,
    /// Whether the request was written to the area's channel: [`IO_UNSENT`], [`IO_SENDING`] or [`IO_SENT`].
    pub sent: u8,
    /// The I/O's number in its area (set when it is put): a flusher's claim names the I/O by it, so the claim's end never lands on a later I/O of the
    /// same window page (the pager may answer the request before the flusher gives its claim back).
    pub seq: u64,
}

/// Writes in flight on every area (each holds a slot for a page that still has its frame): counted up under each area's lock when a write is put on its
/// window, and down **after** its frame is freed (AVR6, `crate::starved`), read with no lock (the ledger's audit, a room wait's check, the starved state's entry,
/// `debug_stat` 298).
static WRITES: AtomicU64 = AtomicU64::new(0);
/// The areas' starved marks, by slot of the areas' table (AVR6, `crate::starved`): nonzero while a read of the area's waiters found no frame; the value is
/// the best effective priority of the starved waiters plus one.
static STARVED: [AtomicU32; AREAS] = [const { AtomicU32::new(0) }; AREAS];
/// Threads waiting for a page out on swap (AVR6): a call that takes a page's slot away looks at this (one load) before it takes any pager's lock to end
/// the waits for its range.
static WAITING: AtomicU64 = AtomicU64::new(0);
/// Reads in flight on every area (each has a frame allocated for a page that is in no index yet).
static READS: AtomicU64 = AtomicU64::new(0);

/// Writes in flight on every area.
pub fn writes_all() -> u64 {
    WRITES.load(Ordering::SeqCst)
}

/// Reads in flight on every area.
pub fn reads_all() -> u64 {
    READS.load(Ordering::SeqCst)
}

/// An I/O began (`put`) or a read ended (`take`). A write's end is [`write_ended`], after its frame is freed.
fn count_io(kind: Kind, up: bool) {
    match (kind, up) {
        (Kind::Write, true) => crate::starved::write_began(&WRITES),
        (Kind::Write, false) => {}
        (Kind::Read, true) => {
            READS.fetch_add(1, Ordering::SeqCst);
        }
        (Kind::Read, false) => {
            READS.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

/// A write ended (answered, given up or undone): the count of writes in flight goes down. After the frame it frees is free (`crate::starved::write_ended`).
fn write_ended() {
    #[cfg(feature = "test-knobs")]
    if knobs::answer() {
        return;
    }
    crate::starved::write_ended(&WRITES);
}

/// The boot tests' knobs (AVR6, the feature `test-knobs`, which only the test kernels turn on: the production kernel has none of this code, no load in `write_ended`,
/// `starve`, `starved_set` or `in_begin`).
///
/// The handshake (`STALL`) **stops an entry between its two accesses while it holds the area's pager's `OBJ` and its VMO family's lock** (the spin below is inside
/// `starve`, whose caller holds them): that is the interleaving the no-lost-wake pair is for, made on purpose, and the reason it is test-only: a wait inside a lock hold
/// is what CONCURRENCY rules 5 and 8 forbid. It is bounded (`STALL_SPINS`), and a stop that ended by the bound and not by the answer is told (`entry_state` is 2), so
/// that the test does not pass on a handshake that did not happen.
#[cfg(feature = "test-knobs")]
mod knobs {
    use super::{STARVED, WRITES};
    use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

    /// Test knob (`debug_stat2` 404): `in_begin` finds no frame for a read, whatever the machine has, so that a read reaches `Fetch::NoFrame` without the machine being
    /// drained (a drained machine fails the call's own allocations first, which is a different state). Inert unless set.
    static WITHHOLD_IN: AtomicBool = AtomicBool::new(false);
    /// Test knob (`debug_stat2` 405, the argument the area's table slot plus one, 0 to clear): an entry stops between its two accesses until an answer has lowered the
    /// count and loaded the marks. `ENTRY_MID` is set by the entry (`debug_stat` 406), `ANSWER_DONE` by the answer, `TIMED_OUT` by an entry whose stop ended by the bound.
    static STALL: AtomicU32 = AtomicU32::new(0);
    static ENTRY_MID: AtomicBool = AtomicBool::new(false);
    static ANSWER_DONE: AtomicBool = AtomicBool::new(false);
    static TIMED_OUT: AtomicBool = AtomicBool::new(false);
    /// What the answer loaded from the marks while the handshake was on (`STASHED` set when there is one), for `starved_set` to answer.
    static STASH: AtomicU64 = AtomicU64::new(0);
    const STASHED: u64 = 1 << 32;
    /// The bound of the entry's stop (about a second at the emulator's speed): past it the entry goes on, and the test sees the interleaving did not happen.
    const STALL_SPINS: u32 = 1 << 26;

    pub(super) fn withhold_in() -> bool {
        WITHHOLD_IN.load(Ordering::Relaxed)
    }

    /// The answer's side: with the handshake on, lower the count, **load the marks here** (the answer holds more locks until it gets to `starved_set`, which an entry
    /// stopped between its accesses could keep it from), keep what it loaded for `starved_set`, and let the entry go on. True when it did all of that.
    pub(super) fn answer() -> bool {
        if STALL.load(Ordering::SeqCst) == 0 {
            return false;
        }
        crate::starved::write_ended(&WRITES);
        let set = crate::starved::answer_set(&STARVED);
        STASH.store(u64::from(set) | STASHED, Ordering::SeqCst);
        ANSWER_DONE.store(true, Ordering::SeqCst);
        true
    }

    /// The entry's side for area slot `slot`: the entry with its stop, when the handshake is on for that area.
    pub(super) fn starve(slot: usize, prio: u8) -> Option<u64> {
        let m = STARVED.get(slot)?;
        if STALL.load(Ordering::SeqCst) != u32::try_from(slot).unwrap_or(0).saturating_add(1) {
            return None;
        }
        Some(crate::starved::starve_hooked(m, &WRITES, prio, &mut || {
            // (only an entry that finds a write in flight stops: the first of a reader that is to make its own pass finds none, and the answer the stop waits for is
            // of the write that pass stages)
            if WRITES.load(Ordering::SeqCst) == 0 {
                return;
            }
            ENTRY_MID.store(true, Ordering::SeqCst);
            let mut n = 0u32;
            while !ANSWER_DONE.load(Ordering::SeqCst) {
                if n >= STALL_SPINS {
                    TIMED_OUT.store(true, Ordering::SeqCst);
                    return;
                }
                core::hint::spin_loop();
                n = n.saturating_add(1);
            }
        }))
    }

    /// While the handshake is on, the marks the answer loaded (every look is the answer's one load: an entry that raised its mark after it is not seen by a later look).
    pub(super) fn stashed() -> Option<u32> {
        if STALL.load(Ordering::SeqCst) == 0 {
            return None;
        }
        let v = STASH.load(Ordering::SeqCst);
        if v & STASHED != 0 {
            Some(u32::try_from(v & u64::from(u32::MAX)).unwrap_or(0))
        } else {
            None
        }
    }

    /// Set or clear the knob `which` (404: `WITHHOLD_IN` on for a nonzero `arg`; 405: `STALL` for the area whose slot is `arg - 1`, 0 clears it; either way the
    /// handshake's flags are cleared). Returns the old value.
    pub fn set_knob(which: u64, arg: u64) -> u64 {
        match which {
            404 => u64::from(WITHHOLD_IN.swap(arg != 0, Ordering::SeqCst)),
            _ => {
                ENTRY_MID.store(false, Ordering::SeqCst);
                ANSWER_DONE.store(false, Ordering::SeqCst);
                TIMED_OUT.store(false, Ordering::SeqCst);
                STASH.store(0, Ordering::SeqCst);
                u64::from(STALL.swap(u32::try_from(arg).unwrap_or(0), Ordering::SeqCst))
            }
        }
    }

    /// `debug_stat` 406: 0 no entry has stopped, 1 an entry is stopped between its two accesses (or was let go by the answer), 2 an entry's stop **ended by the bound**,
    /// not by the answer (the interleaving did not happen: the test fails on it).
    pub fn entry_state() -> u64 {
        if TIMED_OUT.load(Ordering::SeqCst) {
            2
        } else {
            u64::from(ENTRY_MID.load(Ordering::SeqCst))
        }
    }
}

#[cfg(feature = "test-knobs")]
pub use knobs::{entry_state, set_knob};

/// Does a test's knob withhold the frame from a read (`false` in every build without `test-knobs`)? The look that ends a starved read asks it, so that it sees what the
/// read saw.
pub fn frames_withheld() -> bool {
    #[cfg(feature = "test-knobs")]
    {
        knobs::withhold_in()
    }
    #[cfg(not(feature = "test-knobs"))]
    {
        false
    }
}

/// The swap figures a stall report prints: writes in flight, reads in flight, the waiters registered, the starved marks (a bitmask).
pub fn stall_figures() -> (u64, u64, u64, u64) {
    (
        WRITES.load(Ordering::SeqCst),
        READS.load(Ordering::SeqCst),
        WAITING.load(Ordering::SeqCst),
        starved_mask(),
    )
}

/// The areas' starved marks as a bitmask of the areas' table slots (`debug_stat` 403).
pub fn starved_mask() -> u64 {
    let mut m = 0u64;
    crate::starved::marked(&STARVED, &mut |i| {
        m |= 1u64.checked_shl(i as u32).unwrap_or(0)
    });
    m
}

/// The entry to the starved state for area slot `slot`: its mark set (to `prio`), then the writes in flight counted (`crate::starved::starve`). Call under the
/// area's pager's `OBJ` (the mark is only ever set and cleared under it).
pub fn starve(slot: usize, prio: u8) -> u64 {
    #[cfg(feature = "test-knobs")]
    if let Some(n) = knobs::starve(slot, prio) {
        return n;
    }
    match STARVED.get(slot) {
        Some(m) => crate::starved::starve(m, &WRITES, prio),
        None => crate::starved::in_flight(&WRITES),
    }
}

/// A waiter of priority `prio` joined an area that is marked starved (under the area's pager's `OBJ`): the mark carries the best of its waiters (AVR6, F3). Nothing
/// when the area is not marked: a read that finds no frame marks it with its own waiter's priority.
pub fn starved_raise(slot: usize, prio: u8) {
    if let Some(m) = STARVED.get(slot) {
        if crate::starved::Cell32::load_sc(m) != 0 {
            crate::starved::Cell32::raise_sc(m, u32::from(prio).saturating_add(1));
        }
    }
}

/// Is area slot `slot` marked starved?
pub fn is_starved(slot: usize) -> bool {
    STARVED
        .get(slot)
        .is_some_and(|m| crate::starved::Cell32::load_sc(m) != 0)
}

/// Area slot `slot` has no starved read left (or died): its mark goes. Under the area's pager's `OBJ`.
pub fn starved_clear(slot: usize) {
    if let Some(m) = STARVED.get(slot) {
        crate::starved::clear(m);
    }
}

/// After a write ended: `f(slot)` for each marked area (`crate::starved::marked`: the marks are loaded after the count went down).
pub fn starved_each(f: &mut dyn FnMut(usize)) {
    crate::starved::marked(&STARVED, f);
}

/// The areas a write's answer flushes (`crate::starved::answer_set`), as bits of the areas' table slots.
pub fn starved_set() -> u32 {
    #[cfg(feature = "test-knobs")]
    if let Some(v) = knobs::stashed() {
        return v;
    }
    crate::starved::answer_set(&STARVED)
}

/// The best effective priority among the starved waiters of every area, if any area is marked (the lift of the memory worker's unit).
pub fn starved_best() -> Option<u8> {
    crate::starved::best(&STARVED)
}

/// A thread is about to wait for a page out on swap (before its look at the page).
pub fn waiting_enter() {
    WAITING.fetch_add(1, Ordering::SeqCst);
}

/// A thread's wait for a page out on swap is over (every way out).
pub fn waiting_leave() {
    let mut n = WAITING.load(Ordering::SeqCst);
    while n > 0 {
        match WAITING.compare_exchange(n, n.saturating_sub(1), Ordering::SeqCst, Ordering::SeqCst) {
            Ok(_) => return,
            Err(now) => n = now,
        }
    }
}

/// Threads waiting for a page out on swap (the call that takes a slot away asks, after it did).
pub fn waiting() -> u64 {
    WAITING.load(Ordering::SeqCst)
}

/// One swap area (T324; OMM1: in the box of its pager object's body, `kcore::ipc::PagerObj::area`, under that object's `OBJ`): its window and the I/O in
/// flight on it. Its table is made at attach (its room reserved then), so no I/O allocates.
#[derive(Debug)]
pub struct Area {
    /// The area's number (its pager's id): the high bits of its slots.
    pub pager: u64,
    /// Its slot in the areas' table (`area_claim`), freed with it.
    pub slot: usize,
    /// The VMO the window is (held by the area: `Vmos::hold_swap_window`).
    window_vmo: VmoRef,
    /// The pinned frames of the window.
    window: Vec<Pfn>,
    /// One entry per window page: the I/O that has it, if one.
    io: Vec<Option<Io>>,
    /// The next I/O's number.
    next_seq: u64,
    /// A flusher was turned away by [`Area::claim`] while another held the claim: the holder, when it gives the claim back, looks again once (AVR1's rule for the
    /// pagers' waiters, `kcore::pager::claim`): a reader that made room and flushed found the claim held, and the holder's refused write was made before that room.
    again: bool,
}

/// What `Area::new` refuses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttachError {
    NoMemory,
    Exists,
}

impl Area {
    /// Area `pager` with the frames of its window (the caller pinned them). On a refusal the frames are handed back (to unpin).
    #[allow(clippy::result_large_err)]
    pub fn new(
        pager: u64,
        window_vmo: VmoRef,
        window: Vec<Pfn>,
    ) -> Result<Area, (AttachError, Vec<Pfn>)> {
        let mut io: Vec<Option<Io>> = Vec::new();
        if io.try_reserve_exact(window.len()).is_err() {
            return Err((AttachError::NoMemory, window));
        }
        io.resize(window.len(), None);
        Ok(Area {
            pager,
            slot: AREAS,
            next_seq: 1,
            again: false,
            window_vmo,
            window,
            io,
        })
    }

    /// The window frames of an area that never had I/O (an attach that could not finish), for the caller to unpin.
    pub fn into_window(mut self) -> Vec<Pfn> {
        core::mem::take(&mut self.window)
    }

    /// The window's VMO.
    pub fn window_vmo(&self) -> VmoRef {
        self.window_vmo
    }

    /// A window page with no I/O on it (the lowest).
    pub fn free_index(&self) -> Option<usize> {
        self.io.iter().position(Option::is_none)
    }

    /// How many reads are in flight on the window (T389: the read-ahead keeps a share of the window for the reads that threads wait for).
    pub fn reads_in_flight(&self) -> usize {
        self.io
            .iter()
            .filter(|s| s.is_some_and(|i| i.kind == Kind::Read))
            .count()
    }

    /// The window's frame for index `idx`.
    pub fn window_pfn(&self, idx: usize) -> Option<Pfn> {
        self.window.get(idx).copied()
    }

    /// How many pages the window holds.
    pub fn window_len(&self) -> usize {
        self.window.len()
    }

    /// The I/O on window page `idx`.
    pub fn io(&self, idx: usize) -> Option<Io> {
        self.io.get(idx).copied().flatten()
    }

    fn put(&mut self, idx: usize, mut io: Io) -> bool {
        io.seq = self.next_seq;
        match self.io.get_mut(idx).filter(|s| s.is_none()) {
            Some(s) => {
                self.next_seq = self.next_seq.wrapping_add(1);
                *s = Some(io);
                count_io(io.kind, true);
                true
            }
            None => false,
        }
    }

    fn take(&mut self, idx: usize) -> Option<Io> {
        let io = self.io.get_mut(idx)?.take()?;
        count_io(io.kind, false);
        Some(io)
    }

    /// Host tests only (`std-cells`: the kernel never turns it on): an I/O put on a free window page as it is, counted, for a race hook that has no memory to begin one
    /// with. The window index.
    #[cfg(feature = "std-cells")]
    pub fn put_for_test(&mut self, io: Io) -> Option<usize> {
        let idx = self.free_index()?;
        self.put(idx, io).then_some(idx)
    }

    /// Host tests only: the I/O `put_for_test` put, taken off again (a write's count goes down as an answer's does).
    #[cfg(feature = "std-cells")]
    pub fn take_for_test(&mut self, idx: usize) {
        if let Some(io) = self.take(idx) {
            if io.kind == Kind::Write {
                write_ended();
            }
        }
    }

    /// The index of the read in flight for page `page` of `vmo`, if one (a second reader of the page joins it).
    pub fn find_read(&self, vmo: VmoRef, page: u64) -> Option<usize> {
        self.io
            .iter()
            .position(|s| s.is_some_and(|i| i.kind == Kind::Read && i.vmo == vmo && i.page == page))
    }

    /// The oldest request not yet written to the area's channel, with its window index (the lowest index first: the kernel writes them in that order).
    pub fn unsent(&self) -> Option<(usize, Io)> {
        self.io
            .iter()
            .enumerate()
            .find_map(|(i, s)| s.filter(|io| io.sent == IO_UNSENT).map(|io| (i, io)))
    }

    /// The flusher's claim (OMM1, P6): the oldest unsent request becomes sending, to be written with no lock held. `None` when one is being written already
    /// (the requests go out in their order) or none is unsent.
    pub fn claim(&mut self) -> Option<(usize, Io)> {
        if self
            .io
            .iter()
            .any(|s| s.is_some_and(|i| i.sent == IO_SENDING))
        {
            // (turned away while the holder writes: the holder is told when it gives the claim back, so that a flush that came for room it was just given is not lost. T382)
            if !cfg!(feature = "fault-area-no-again") {
                self.again = true;
            }
            return None;
        }
        let (idx, io) = self.unsent()?;
        if let Some(Some(s)) = self.io.get_mut(idx) {
            s.sent = IO_SENDING;
        }
        Some((idx, io))
    }

    /// The claimed request `seq` on window page `idx` was written (`written`) or not (it is unsent again). An I/O the area no longer has there (answered or
    /// undone meanwhile, and perhaps a later one put on the page) is left alone.
    /// Whether a flusher was turned away while this claim was held (`claim`): the holder looks again once (`false` for a claim the area no longer has).
    pub fn claim_done(&mut self, idx: usize, seq: u64, written: bool) -> bool {
        if let Some(Some(io)) = self.io.get_mut(idx) {
            if io.sent == IO_SENDING && io.seq == seq {
                io.sent = if written { IO_SENT } else { IO_UNSENT };
                return core::mem::take(&mut self.again);
            }
        }
        false
    }

    /// Is an I/O in flight on this area for page `page` of VMO `vmo` (a read or a write)? A page is never put out again while one is (on any area: the
    /// stage asks each area in turn): the answer of the first could be taken for the second's, when the page was dropped and made again meanwhile.
    pub fn busy(&self, vmo: VmoRef, page: u64) -> bool {
        self.io
            .iter()
            .any(|s| s.is_some_and(|i| i.vmo == vmo && i.page == page))
    }

    /// The request on window page `idx` was written (a step the host models take in one go).
    pub fn mark_sent(&mut self, idx: usize) {
        if let Some(Some(io)) = self.io.get_mut(idx) {
            io.sent = IO_SENT;
        }
    }

    /// Writes in flight on the area.
    pub fn writes(&self) -> usize {
        self.io
            .iter()
            .filter(|s| s.is_some_and(|i| i.kind == Kind::Write))
            .count()
    }

    /// Reads in flight on the area.
    pub fn reads(&self) -> usize {
        self.io
            .iter()
            .filter(|s| s.is_some_and(|i| i.kind == Kind::Read))
            .count()
    }

    /// I/O in flight on the area.
    pub fn in_flight(&self) -> usize {
        self.io.iter().filter(|s| s.is_some()).count()
    }

    /// Is there a request waiting for room in the area's channel?
    pub fn has_unsent(&self) -> bool {
        self.unsent().is_some()
    }

    /// AVR6: the request `seq` on window page `idx` could not be written for a reason no read will clear (the channel's refusals other than full and closed): the I/O
    /// is taken off the table for the caller to undo ([`undo`]). `claimed`: only while the flusher's claim is still held (`IO_SENDING`), so that no other flusher
    /// can have written it meanwhile (F1); `None` when the area no longer has that I/O there (answered or undone meanwhile). (`claimed` false is the negative control
    /// `fault-area-refused-two-holds`, where the claim was given back first.)
    pub fn abandon(&mut self, idx: usize, seq: u64, claimed: bool) -> Option<Io> {
        match self.io.get(idx) {
            Some(Some(io)) if io.seq == seq && (!claimed || io.sent == IO_SENDING) => {
                self.take(idx)
            }
            _ => None,
        }
    }

    /// Take one I/O off the table (the caller undoes it): `None` when none is left.
    fn take_any(&mut self) -> Option<Io> {
        let idx = self.io.iter().position(Option::is_some)?;
        self.take(idx)
    }
}

/// The areas' table (OMM1, F5's id table): slot `i` names the pager object of an area (`AREA_IDX`, its index plus one, 0 free, and `AREA_GEN`, its
/// generation: an `ObjId` is two words) and its number (`AREA_NO`). No lock: an attach claims a slot by a compare-and-swap of `AREA_IDX[i]` from 0 and
/// then stores the generation and publishes the number (`Release`); a death clears the number and then the index. A reader loads the index, the number
/// (`Acquire`: the generation stored before it is seen), the generation and the index again, and skips a slot that changed or has no number yet; what it
/// finds is checked under the object's `OBJ` (the body's number and its area, `alive`), so a look that straddled a death and a new claim names no area.
static AREA_IDX: [AtomicU64; AREAS] = [const { AtomicU64::new(0) }; AREAS];
static AREA_GEN: [AtomicU64; AREAS] = [const { AtomicU64::new(0) }; AREAS];
static AREA_NO: [AtomicU64; AREAS] = [const { AtomicU64::new(0) }; AREAS];

/// Slots of the areas' table (`abi::swap::AREAS_MAX`).
pub const AREAS: usize = 32;

const _: () = assert!(AREAS as u64 == abi::swap::AREAS_MAX);

/// Claim a slot of the areas' table for pager object `obj`: the slot, or `None` when all are taken.
pub fn area_claim(obj: ObjId) -> Option<usize> {
    let [index, gen] = obj.to_words();
    let word = index.saturating_add(1);
    let slot = AREA_IDX.iter().position(|c| {
        c.compare_exchange(0, word, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok()
    })?;
    if let Some(g) = AREA_GEN.get(slot) {
        g.store(gen, Ordering::Release);
    }
    Some(slot)
}

/// Publish area number `no` in the slot `area_claim` gave (its box complete: a reader that sees the number sees the area).
pub fn area_publish(slot: usize, no: u64) {
    if let Some(c) = AREA_NO.get(slot) {
        c.store(no, Ordering::Release);
    }
}

/// Free slot `slot` (an attach that could not finish, or the area's death): the number, then the claim.
pub fn area_clear(slot: usize) {
    // (AVR6: a dead area is starved no more; its waiters were ended by its death)
    starved_clear(slot);
    if let (Some(n), Some(c)) = (AREA_NO.get(slot), AREA_IDX.get(slot)) {
        n.store(0, Ordering::Release);
        c.store(0, Ordering::Release);
    }
}

/// The area in slot `i`: `(number, object)` when the slot is published and did not change under the look.
pub fn area_at(i: usize) -> Option<(u64, ObjId)> {
    let (x, g, n) = (AREA_IDX.get(i)?, AREA_GEN.get(i)?, AREA_NO.get(i)?);
    let word = x.load(Ordering::Acquire);
    if word == 0 {
        return None;
    }
    let no = n.load(Ordering::Acquire);
    let gen = g.load(Ordering::Acquire);
    if no == 0 || x.load(Ordering::Acquire) != word {
        return None;
    }
    Some((no, ObjId::from_words([word.saturating_sub(1), gen])?))
}

/// The pager object of area number `no` (a swap slot's area, a room wait's), by a scan of the table.
pub fn area_obj(no: u64) -> Option<ObjId> {
    (0..AREAS).find_map(|i| area_at(i).filter(|&(n, _)| n == no).map(|(_, o)| o))
}

/// Is any area attached (a cheap look: the sweep runs only then)?
pub fn any_area() -> bool {
    (0..AREAS).any(|i| area_at(i).is_some())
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
pub fn out_begin<M: PhysMem>(mem: &mut dyn MemAccess<M>, id: VmoRef, page: u64) -> Option<Pfn> {
    let s = mem.fam(id);
    let pfn = {
        let db = &s.mm.db;
        s.vmos.swap_begin(id.id, page, &|f| db.is_pinned(f))?
    };
    if s.mm.db.pin(pfn).is_err() {
        s.vmos.swap_cancel(id.id, page, pfn);
        return None;
    }
    STAGING.fetch_add(1, Ordering::AcqRel);
    Some(pfn)
}

/// Give up a write-out that began (`out_begin`) and was not staged: the page is clean again if it is still in transit, and the pin is given back (the frame
/// is freed if the page went and the pin was all that held it).
pub fn out_abandon<M: PhysMem>(mem: &mut dyn MemAccess<M>, id: VmoRef, page: u64, pfn: Pfn) {
    mem.fam(id).vmos.swap_cancel(id.id, page, pfn);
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
    id: VmoRef,
    page: u64,
    pfn: Pfn,
) -> Result<u64, Stage> {
    let s = mem.fam(id);
    let held = s.vmos.swap_transit_frame(id.id, page) == Some(pfn)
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
/// page are taken, the frame is copied into the window page and the request is queued (`Area::unsent`). Otherwise the write-out is given up. The caller
/// asked every other area whether the page is `busy` there first (an area at a time, each under its own lock: an I/O of the page cannot begin on any while
/// it is in transit for this stage, and one that ends meanwhile only makes the answer stale in the safe direction).
pub fn out_stage<M: PhysMem>(
    mem: &mut dyn MemAccess<M>,
    swap: &mut Area,
    id: VmoRef,
    page: u64,
    pfn: Pfn,
) -> Stage {
    let area = swap.pager;
    if swap.busy(id, page) {
        out_abandon(mem, id, page, pfn);
        return Stage::GivenUp;
    }
    let Some(idx) = swap.free_index() else {
        out_abandon(mem, id, page, pfn);
        return Stage::Full;
    };
    let Some(wpfn) = swap.window_pfn(idx) else {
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
        sent: IO_UNSENT,
        seq: 0,
    };
    // (the index was free: `free_index` said so)
    let _ = swap.put(idx, io);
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
    swap: &mut Area,
    idx: usize,
    ok: bool,
) -> Outcome {
    match swap.io(idx) {
        Some(io) if io.kind == Kind::Write => {}
        _ => return Outcome::Stray,
    }
    let Some(io) = swap.take(idx) else {
        return Outcome::Stray;
    };
    let s = mem.fam(io.vmo);
    // (the index's reference is the frame's only holder: a mapping made since (a fault-around, a takeover's copy) or a pin means a store may be in the frame that the copy
    // lacks, or the frame is another page's now)
    let alone = s.mm.db.refs(io.pfn) == Some(1) && s.mm.db.pins(io.pfn) == Some(0);
    if ok && alone && s.vmos.swap_commit(io.vmo.id, io.page, io.pfn, io.slot) {
        // (the page is the slot's now; the index's reference was all that held the frame)
        let _ = s.mm.db.dec(io.pfn);
        WRITTEN.fetch_add(1, Ordering::Relaxed);
        // (AVR6: the count of writes in flight goes down after the frame is free: a starved read's entry that sees the count without this write sees the frame)
        write_ended();
        return Outcome::Swapped;
    }
    s.vmos.swap_cancel(io.vmo.id, io.page, io.pfn);
    s.jobs.machine().swap().free(io.slot);
    GIVEN_UP.fetch_add(1, Ordering::Relaxed);
    write_ended();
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
/// many wait. The frame it is read into is allocated now (the page is committed: it is paid for) and is in no index until `in_done`. The caller holds the
/// area's lock and found it alive (a dead area's waits end as its pager's death ends them).
pub fn in_begin<M: PhysMem>(mem: &mut dyn MemAccess<M>, swap: &mut Area, need: PagerNeed) -> Fetch {
    if swap.pager != u64::from(need.pager) {
        return Fetch::Dead;
    }
    let s = mem.fam(need.vmo);
    let Some(slot) = s.vmos.swap_still_needed(need) else {
        return Fetch::Gone;
    };
    if swap.find_read(need.vmo, need.page).is_some() {
        return Fetch::Joined;
    }
    let Some(idx) = swap.free_index() else {
        return Fetch::NoWindow;
    };
    #[cfg(feature = "test-knobs")]
    if knobs::withhold_in() {
        return Fetch::NoFrame;
    }
    let Some(pfn) = s.mm.db.alloc() else {
        return Fetch::NoFrame;
    };
    let io = Io {
        kind: Kind::Read,
        vmo: need.vmo,
        page: need.page,
        slot,
        pfn,
        sent: IO_UNSENT,
        seq: 0,
    };
    if !swap.put(idx, io) {
        let _ = s.mm.db.dec(pfn);
        return Fetch::NoWindow;
    }
    Fetch::Started(idx)
}

/// What the swap pager's answer to a read did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Read {
    /// The page is in a frame again, in its place; the waiters are owed a wake (`ksys::pager::end_waits`).
    Brought {
        vmo: VmoRef,
        page: u64,
    },
    /// The read failed: the page is still out on swap (its slot kept), its frame is freed; the waiters fail.
    Failed {
        vmo: VmoRef,
        page: u64,
    },
    /// The page went (its VMO was destroyed or decommitted) while the read was in flight: the frame is freed; the waiters are woken to look again.
    Gone {
        vmo: VmoRef,
        page: u64,
    },
    Stray,
}

/// The read of `io` is done and its frame holds the page: if the page still waits for this very slot the frame becomes the page's and the slot goes back
/// (`true`); else nothing changes. A frame of its own (KT13).
#[inline(never)]
fn read_lands<M: PhysMem>(mem: &mut dyn MemAccess<M>, io: &Io) -> bool {
    let (vmo, page) = (io.vmo, io.page);
    let s = mem.fam(vmo);
    if s.vmos.swap_slot_at(vmo.id, page) == Some(io.slot)
        && s.vmos.swap_in_page(vmo.id, page, io.pfn) == Some(io.slot)
    {
        s.jobs.machine().swap().free(io.slot);
        READ.fetch_add(1, Ordering::Relaxed);
        return true;
    }
    false
}

/// The swap pager says the read on window page `idx` of `area` is done.
pub fn in_done<M: PhysMem>(
    mem: &mut dyn MemAccess<M>,
    swap: &mut Area,
    idx: usize,
    ok: bool,
) -> Read {
    match swap.io(idx) {
        Some(io) if io.kind == Kind::Read => {}
        _ => return Read::Stray,
    }
    let wpfn = swap.window_pfn(idx);
    let Some(io) = swap.take(idx) else {
        return Read::Stray;
    };
    let (vmo, page) = (io.vmo, io.page);
    match wpfn {
        Some(w) if ok => {
            crate::aspace::copy_frame(mem.mm(), w, io.pfn);
            if read_lands(mem, &io) {
                return Read::Brought { vmo, page };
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

/// One I/O of a dead area is undone (a write: the page keeps its frame and the slot goes back; a read: its frame is freed). A frame of its own (KT13).
#[inline(never)]
fn undo_io<M: PhysMem>(mem: &mut dyn MemAccess<M>, io: &Io) {
    let s = mem.fam(io.vmo);
    match io.kind {
        Kind::Write => {
            s.vmos.swap_cancel(io.vmo.id, io.page, io.pfn);
            s.jobs.machine().swap().free(io.slot);
            GIVEN_UP.fetch_add(1, Ordering::Relaxed);
            write_ended();
        }
        Kind::Read => {
            let _ = mem.mm().db.dec(io.pfn);
            FAILED.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// AVR6: one I/O taken off a live area by [`Area::abandon`] is undone, as a dead area's are ([`die`]). The caller ends the family section this opened.
pub fn undo<M: PhysMem>(mem: &mut dyn MemAccess<M>, io: &Io) {
    undo_io(mem, io);
}

/// Area `area`'s swap pager died (T324; KERNEL-V1-SPEC 4.4 and 4.7 as amended 2026-12-01): every I/O in flight is undone (a write: the page keeps its frame,
/// its slot goes back, its pin is given up; a read: its frame is freed and the page stays out on swap, where a touch is a PAGER exception from now on), the
/// window is unpinned, and the commit limit falls by the area's slots. Nothing committed is taken away. The area is the caller's (taken out of its pager's
/// body under its lock, with `alive` cleared in the same hold), so this runs once per area. Returns the slots the area had.
pub fn die<M: PhysMem>(mem: &mut dyn MemAccess<M>, mut swap: Area) -> u64 {
    while let Some(io) = swap.take_any() {
        undo_io(mem, &io);
    }
    // (the window frames were pinned at attach: the pins go now, and the area's hold on the window VMO)
    let (area, wv) = (swap.pager, swap.window_vmo);
    let frames = swap.into_window();
    {
        let db = &mut mem.mm().db;
        for pfn in frames {
            let _ = db.unpin(pfn);
        }
    }
    let f = mem.fam(wv);
    f.vmos.release_swap_window(f.mm, f.jobs, wv.id);
    // (a dead area has no I/O and no window: what was on it fails as a page of a dead pager does)
    mem.jobs().swap_kill(area)
}

/// The area a slot names (`slot >> SWAP_AREA_SHIFT`).
pub fn area_of(slot: u64) -> u64 {
    slot >> SWAP_AREA_SHIFT
}

#[cfg(test)]
mod tests {
    use super::*;

    fn io(kind: Kind, page: u64) -> Io {
        Io {
            kind,
            vmo: crate::aspace::VmoRef { id: 1, uid: 1 },
            page,
            slot: 5,
            pfn: 7,
            sent: IO_UNSENT,
            seq: 0,
        }
    }

    /// OMM1 (the re-review's finding 1): a flusher's claim is named by the I/O's number, so its end never lands on a later I/O of the same window page (the
    /// pager answered the first before the flusher gave its claim back, and a second was put on the page and claimed by another flusher).
    #[test]
    fn a_stale_claim_end_leaves_a_later_io_alone() {
        let mut a = Area::new(
            1,
            crate::aspace::VmoRef { id: 0, uid: 0 },
            alloc::vec![1, 2],
        )
        .unwrap();
        assert!(a.put(0, io(Kind::Write, 3)));
        let (idx, first) = a.claim().unwrap();
        assert_eq!(idx, 0);
        // (the pager answers the request being written: it leaves the table)
        assert!(a.take(0).is_some());
        assert!(a.put(0, io(Kind::Write, 4)));
        let (_, second) = a.claim().unwrap();
        assert_ne!(first.seq, second.seq);
        // the first flusher's end, late: nothing changes
        a.claim_done(0, first.seq, true);
        assert_eq!(a.io(0).unwrap().sent, IO_SENDING);
        // the second's: its write failed, so the request is unsent again
        a.claim_done(0, second.seq, false);
        assert_eq!(a.io(0).unwrap().sent, IO_UNSENT);
        assert!(a.take(0).is_some());
    }

    /// VID1 (OD415): a read in flight is found by VMO **and** uid: the same id with another uid is another VMO's page.
    #[test]
    fn a_read_in_flight_is_found_by_the_uid_as_well_as_the_id() {
        use crate::aspace::VmoRef;
        let mut a = Area::new(1, VmoRef { id: 0, uid: 0 }, alloc::vec![1, 2]).unwrap();
        let mut r = io(Kind::Read, 2);
        r.vmo = VmoRef { id: 4, uid: 40 };
        assert!(a.put(0, r));
        assert_eq!(a.find_read(VmoRef { id: 4, uid: 40 }, 2), Some(0));
        assert_eq!(
            a.find_read(VmoRef { id: 4, uid: 41 }, 2),
            None,
            "another uid at the same id"
        );
        assert_eq!(a.find_read(VmoRef { id: 5, uid: 40 }, 2), None);
    }
}
