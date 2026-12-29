#![allow(clippy::arithmetic_side_effects)]
// INVARIANT: every count is bounded by `MAX_PAGES` (17), `PAGE` (4,096), `SOCKET_IO_MAX` or the capacity (rounded with a saturating add); a subtraction is of a part from the whole it was taken from; the work counters are a host test's statics
//! The data of one socket end, in pages (IPK2).
//!
//! What the end holds is what its *peer* wrote, in blocks of `PAGE` (4,096) bytes of the kernel heap: a queue of pages, each with the bytes in it
//! (`Page { block, start }`, and the bytes it holds are `block[start..]`). A page is what a socket is **charged** in (the maker's job, `KernelBytes`,
//! [`PAGE`] each) and what its capacity is counted in. The end owns **one page from its creation, the reserve**: made and paid for with the object, so an empty
//! end always takes a write, whatever the job's limit or the heap says. A read gives pages back; the last one it gives back is the reserve again.
//!
//! This module is the pure part: the queue, the room and the signals' rules. It never takes a lock, never allocates and never frees under the caller's lock
//! (the pages a call gives back are handed to the caller, which drops them after its locks; the one exception is a read whose claim list the heap refused, which frees the up to
//! [`MAX_PAGES`] pages it gives back at its commit, so that its list is the end's again and a read never fails for the heap), and every operation moves at most [`MAX_PAGES`] pages and copies
//! at most one page of bytes, whatever the capacity and the queue's length are (the one allocation, `FMap::fit_for` on a write that finds the queue's map
//! short, is the caller's to allow: `WriteCx::may_grow`, and is a few chunks of a bounded size). `forbid(unsafe_code)`.
//!
//! The rules, with `unread` the bytes queued and the bytes a read holds out:
//!
//! * **room**: what a write can count on: the tail page's free bytes, the reserve if it is free, and, unless `charge_refused`, the pages not yet taken up to
//!   the capacity. **WRITABLE** (the peer's) is exactly `room >= need`, `need` being 1, or the size of the all-or-nothing write that was refused, back to 1 when
//!   `room` reaches it (never on a read alone).
//! * **`charge_refused`**: a write refused for a charge (the job's limit) or for the heap sets it, and a read that gives back a page, or empties the queue,
//!   clears it: without it a job at its limit with a half-full buffer would see WRITABLE up and SHOULD_WAIT in turn.
//! * **READABLE** is `queued > 0` and no read holds pages out: a second reader is told SHOULD_WAIT and woken again when the first one commits. With a **low-water
//!   mark** (`SO_RCVLOWAT`, T410) it also needs `queued >= watermark`, unless the stream has ended (the caller says: [`SockBuf::readable_with`]) or the peer's writes can
//!   go no further (`!writable()`: a mark above what the queue can hold, or a queue of tiny pages that is full at fewer bytes, would otherwise leave a reader and a writer
//!   each waiting for the other). A read is not changed by it: it takes what is there.

use crate::fmap::{FMap, NoMem};
use abi::limits::{SOCKET_IO_MAX, SOCKET_PAGE, SOCKET_RIGHTS_MAX};
use alloc::vec::Vec;

/// The bytes of one page.
pub const PAGE: usize = SOCKET_PAGE;
/// The most pages one call moves: a write of `SOCKET_IO_MAX` bytes (and one more for its first page, which starts partway), a read's claim.
pub const MAX_PAGES: usize = SOCKET_IO_MAX / PAGE + 1;
/// The entries the queue's map is kept able to take with no allocation, whatever the queue holds: one call's pages, the reserve's and one more.
pub const FLOOR_ENTRIES: usize = MAX_PAGES + 2;
/// The writes up to this many bytes are staged on the caller's stack (no page is made for them before the locks).
pub const SMALL: usize = 256;
/// The pages a destroyed end's body frees with its drop; more go to the dying list in slices of [`SockBuf::shed`].
pub const INLINE_DROP_PAGES: usize = 16;

/// One block of socket data and where its bytes start.
#[derive(Debug)]
pub struct Page {
    /// The bytes written into the block (never more than [`PAGE`]); the block's capacity is `PAGE` and is never grown.
    block: Vec<u8>,
    /// The first byte not yet read: the page holds `block[start..]`.
    start: usize,
}

impl Page {
    /// A new, empty page: one block of the heap. `Err` when the heap has none.
    pub fn new() -> Result<Page, NoMem> {
        let mut block: Vec<u8> = Vec::new();
        block.try_reserve_exact(PAGE).map_err(|_| NoMem)?;
        Ok(Page { block, start: 0 })
    }

    /// A page holding `src` (at most [`PAGE`] bytes) at its start.
    pub fn from_slice(src: &[u8]) -> Result<Page, NoMem> {
        let mut p = Page::new()?;
        p.append(src);
        Ok(p)
    }

    /// The bytes it holds.
    pub fn len(&self) -> usize {
        self.block.len().saturating_sub(self.start)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The bytes that can still be written after what it holds.
    pub fn free(&self) -> usize {
        PAGE.saturating_sub(self.block.len())
    }

    /// The bytes it holds.
    pub fn bytes(&self) -> &[u8] {
        self.block.get(self.start..).unwrap_or(&[])
    }

    /// Write `src` after what it holds; at most `free()` bytes of it are taken (never grows the block). How many.
    pub fn append(&mut self, src: &[u8]) -> usize {
        let n = src.len().min(self.free());
        if let Some(part) = src.get(..n) {
            self.block.extend_from_slice(part); // (room: the capacity is PAGE and n <= free)
        }
        n
    }

    /// The block's bytes, to be filled by a copy that appends to it (at most [`PAGE`] in all).
    pub fn block_mut(&mut self) -> &mut Vec<u8> {
        &mut self.block
    }

    /// Empty it before a fill (a claimed reserve is empty already).
    pub fn reset_for_fill(&mut self) {
        self.reset();
    }

    /// Skip `n` of the bytes it holds (they were read, or went to another page).
    fn skip(&mut self, n: usize) {
        self.start = self.start.saturating_add(n).min(self.block.len());
    }

    /// Empty again, keeping the block.
    fn reset(&mut self) {
        self.block.clear();
        self.start = 0;
    }
}

/// The bytes copied and the pages moved (linked into or out of a queue) under an end's lock since the process began (feature `count-visits`, host tests): a call's
/// work under the lock is bounded by the page and by [`MAX_PAGES`], whatever the capacity or the queue's length (`kcore --test sockbuf_work`).
#[cfg(feature = "count-visits")]
static WORK_COPIED: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
#[cfg(feature = "count-visits")]
static WORK_MOVED: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// `(bytes copied, pages moved)` under the end's lock since the process began (see the statics).
#[cfg(feature = "count-visits")]
pub fn work() -> (u64, u64) {
    use core::sync::atomic::Ordering::Relaxed;
    (WORK_COPIED.load(Relaxed), WORK_MOVED.load(Relaxed))
}

#[inline(always)]
#[allow(unused_variables)]
fn note_work(copied: usize, moved: usize) {
    #[cfg(feature = "count-visits")]
    {
        use core::sync::atomic::Ordering::Relaxed;
        WORK_COPIED.fetch_add(copied as u64, Relaxed);
        WORK_MOVED.fetch_add(moved as u64, Relaxed);
    }
}

/// The pages a write staged before any lock: the first in the struct itself (a write of one page, the claimed reserve's, allocates nothing for its list) and the rest in a
/// list made with room for them and for one more (the block of a reserve a staged page takes the place of), so that no call under a lock allocates.
#[derive(Debug, Default)]
pub struct Stage {
    head: Option<Page>,
    rest: Vec<Page>,
}

impl Stage {
    /// No pages, no list.
    pub fn new() -> Stage {
        Stage::default()
    }

    /// A stage of `page` alone (no allocation).
    pub fn one(page: Page) -> Stage {
        Stage {
            head: Some(page),
            rest: Vec::new(),
        }
    }

    /// An empty stage with room for `n` pages and one more.
    pub fn try_with_room(n: usize) -> Result<Stage, NoMem> {
        let mut rest = Vec::new();
        rest.try_reserve_exact(n).map_err(|_| NoMem)?;
        Ok(Stage { head: None, rest })
    }

    /// Add `page` at the end (the room was made).
    pub fn push(&mut self, page: Page) {
        if self.head.is_none() && self.rest.is_empty() {
            self.head = Some(page);
        } else {
            self.rest.push(page);
        }
    }

    /// The first page's block, to fill (a stage of one page: a claimed reserve's).
    pub fn head_block_mut(&mut self) -> Option<&mut Vec<u8>> {
        self.head.as_mut().map(Page::block_mut)
    }

    /// The first page emptied, to be filled.
    pub fn reset_head(&mut self) {
        if let Some(p) = self.head.as_mut() {
            p.reset_for_fill();
        }
    }

    /// The first page, taken back (a claimed reserve that was not used).
    pub fn take_head(&mut self) -> Option<Page> {
        self.head.take()
    }

    /// The pages held.
    pub fn len(&self) -> usize {
        usize::from(self.head.is_some()).saturating_add(self.rest.len())
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn get(&self, i: usize) -> Option<&Page> {
        match (&self.head, i) {
            (Some(h), 0) => Some(h),
            (Some(_), i) => self.rest.get(i - 1),
            (None, i) => self.rest.get(i),
        }
    }

    /// Take the first page.
    fn take_first(&mut self) -> Option<Page> {
        if self.head.is_some() {
            self.head.take()
        } else if self.rest.is_empty() {
            None
        } else {
            Some(self.rest.remove(0))
        }
    }

    /// Hand the first `n` pages to `f`, in order (no allocation).
    fn drain_front(&mut self, n: usize, mut f: impl FnMut(Page)) {
        let mut left = n;
        if left > 0 {
            if let Some(h) = self.head.take() {
                f(h);
                left -= 1;
            }
        }
        let k = left.min(self.rest.len());
        for pg in self.rest.drain(..k) {
            f(pg);
        }
    }
}

/// What a write brings, staged before any lock.
pub enum Payload<'a> {
    /// At most [`SMALL`] bytes on the caller's stack.
    Bytes(&'a [u8]),
    /// Pages the caller filled before any lock. With no `head`, page `i` holds the bytes `[i * PAGE, (i + 1) * PAGE)` of the write that fall below `len` (every
    /// page but the last is full), so the write's first `t` bytes, which the tail page takes, leave the first page's `start` at `t`: **a dead head of `t` bytes
    /// in a page that is counted whole** (T409: the queue held 62 to 82 percent of its capacity under writes of 1,460 to 10,000 bytes). With a `head`, the write's
    /// first `head.len()` bytes are the head's and page `i` holds the bytes `[head.len() + i * PAGE, ...)`: the caller staged the write for a tail page with
    /// `head.len()` free bytes (the writer's guess, [`SockBuf::tail_free`] at its last write or at the read that last changed the tail), the tail takes the head, and
    /// every page is linked whole. The guess is checked under the lock ([`WriteErr::Restage`]: nothing changed, stage again with no head). `reserve`: the first
    /// page is the end's reserve, claimed by this writer ([`SockBuf::claim_reserve`]) and filled with no lock held: it costs no charge, and what is not used
    /// goes back (never with a head).
    Pages {
        pages: &'a mut Stage,
        len: usize,
        reserve: bool,
        head: &'a [u8],
    },
}

impl Payload<'_> {
    /// The bytes staged apart for the tail page (0 for none).
    fn head_len(&self) -> usize {
        match self {
            Payload::Bytes(_) => 0,
            Payload::Pages { head, .. } => head.len(),
        }
    }

    /// The bytes of the write that `link` pages carry, the tail having taken `t`: with no head, pages `0..link` cover the write's bytes `[0, link * PAGE)`, of which the
    /// tail took the first `t`; with one, they cover `[head, head + link * PAGE)` and the tail took the head. (A `Bytes` write has the rest, `len - t`, in one page.)
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: t <= len, head < len, link <= MAX_PAGES
    #[inline(never)]
    fn linked_bytes(&self, link: usize, t: usize) -> usize {
        match self {
            Payload::Bytes(b) => b.len() - t,
            Payload::Pages { len, head, .. } if !head.is_empty() => {
                (link * PAGE).min(*len - head.len())
            }
            Payload::Pages { len, .. } => (link * PAGE).min(*len) - t,
        }
    }

    /// The bytes of the write.
    pub fn len(&self) -> usize {
        match self {
            Payload::Bytes(b) => b.len(),
            Payload::Pages { len, .. } => *len,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The bytes `[at, at + n)` of the write, appended to `dst` (`at + n` at most `len`; `n` at most `dst.free()`).
    fn copy_into(&self, at: usize, n: usize, dst: &mut Page) {
        note_work(n, 0);
        match self {
            Payload::Bytes(b) => {
                if let Some(src) = b.get(at..at.saturating_add(n)) {
                    dst.append(src);
                }
            }
            Payload::Pages { pages, head, .. } => {
                let (mut at, mut left) = (at, n);
                let h = head.len();
                if at < h {
                    // (the head's bytes: the first of the write)
                    let take = left.min(h - at);
                    if let Some(src) = head.get(at..at + take) {
                        dst.append(src);
                    }
                    left -= take;
                    at += take;
                }
                while left > 0 {
                    let rel = at - h;
                    let (pi, po) = (rel / PAGE, rel % PAGE);
                    let Some(pg) = pages.get(pi) else { return };
                    let take = left.min(PAGE - po);
                    let Some(src) = pg.block.get(po..po.saturating_add(take)) else {
                        return;
                    };
                    dst.append(src);
                    left -= take;
                    at += take;
                }
            }
        }
    }
}

/// The charge of pages to the end's maker: the ledger, reached under the end's lock a page at a time (`kcore::job::Resource::KernelBytes`, [`PAGE`] each).
pub trait Charger {
    /// Charge one page; false: refused (the maker's limit), nothing charged.
    fn charge(&mut self) -> bool;
    /// Give back `pages` pages' charge.
    fn credit(&mut self, pages: usize);
}

/// What a write is given besides its bytes. (What it does not use stays in the payload's `pages`, with the reserve a staged page took the place of: the
/// caller drops them after its locks. `pages` has room for one more than it holds, so nothing allocates.)
pub struct WriteCx<'a> {
    /// The all-or-nothing write (`socket_write_flags::ATOMIC`): its bytes are at most [`PAGE`].
    pub atomic: bool,
    /// Staging stopped short for the heap (the caller made fewer pages than the write's bytes need): the refusal is for the heap, which the end remembers
    /// (`charge_refused`).
    pub short: bool,
    /// The caller may allocate under its lock (the registry's own view, not a hot call): a queue map that is short is made here ([`WriteErr::Full`] otherwise).
    pub may_grow: bool,
    /// Charges a page to the end's maker (nothing is charged for a page that is not linked).
    pub pay: &'a mut dyn Charger,
}

/// Why a write took nothing; nothing changed but the end's flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteErr {
    /// No room now (the capacity, a charge refused, the reserve claimed by another writer): the writer waits for WRITABLE.
    ShouldWait,
    /// A small write that needs a page the end has not got in its reserve, and the charge allows one: the caller stages a page (before its locks) and
    /// writes again with it.
    NeedPage,
    /// The queue's map has no room for the pages and the caller may not allocate: the full path writes.
    Full,
    /// The write was staged for a tail page with `head.len()` free bytes and the tail has not: nothing changed; the caller stages it again with no head (T409).
    Restage,
    /// The queue's map could not be made (the heap).
    NoMemory,
}

/// The bytes of a read that the end handed out: whole pages, still the end's (counted as taken), with the keys they had.
#[derive(Debug, Default)]
pub struct Claim {
    pages: Vec<(u64, Page)>,
    /// (a `u32`: at most `MAX_PAGES` pages; the frames of the read calls stay small, KT13)
    bytes: u32,
    /// `pages` is the end's own spare list, taken because the heap refused one (IPK2: a read gives pages back, so it must not need the heap): the commit or the abort
    /// puts it back.
    spare: bool,
}

impl Claim {
    /// A claim with room for the pages one read takes (made before any lock: the claim itself allocates nothing). When the heap has no room for the list the claim
    /// is made without one, and [`SockBuf::claim`] gives it the end's spare: a read never fails for the heap.
    pub fn new() -> Claim {
        let mut pages = Vec::new();
        let _ = pages.try_reserve_exact(MAX_PAGES);
        Claim {
            pages,
            bytes: 0,
            spare: false,
        }
    }

    /// The bytes the pages hold.
    pub fn bytes(&self) -> usize {
        self.bytes as usize
    }

    /// The first `n` of those bytes, as the pages' slices in order.
    pub fn slices(&self, n: usize) -> impl Iterator<Item = &[u8]> + '_ {
        let mut left = n;
        self.pages.iter().map_while(move |(_, p)| {
            if left == 0 {
                return None;
            }
            let b = p.bytes();
            let take = b.len().min(left);
            left -= take;
            b.get(..take)
        })
    }

    /// The bytes of the claim from `at`, to the end of the page `at` is in and at most `max` of them (empty when `at` is past the claim's bytes).
    pub fn slice_from(&self, at: usize, max: usize) -> &[u8] {
        let mut skip = at;
        for (_, p) in &self.pages {
            let b = p.bytes();
            if skip >= b.len() {
                skip -= b.len();
                continue;
            }
            let part = b.get(skip..).unwrap_or(&[]);
            return part.get(..part.len().min(max)).unwrap_or(&[]);
        }
        &[]
    }

    /// Copy the bytes `[at, at + dst.len())` of the claim to `dst`; false if the claim holds fewer.
    pub fn copy_to(&self, at: usize, dst: &mut [u8]) -> bool {
        let mut skip = at;
        let mut off = 0usize;
        for (_, p) in &self.pages {
            let b = p.bytes();
            if skip >= b.len() {
                skip -= b.len();
                continue;
            }
            let src = b.get(skip..).unwrap_or(&[]);
            skip = 0;
            let n = src.len().min(dst.len() - off);
            if let (Some(s), Some(d)) = (src.get(..n), dst.get_mut(off..off + n)) {
                d.copy_from_slice(s);
            }
            off += n;
            if off == dst.len() {
                return true;
            }
        }
        off == dst.len()
    }
}

/// What a read's commit did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Committed {
    /// Pages given back to the heap (the caller drops them after its locks) and credited: not the page that became the reserve.
    pub freed: usize,
}

/// What one page of a socket end costs its maker in kernel bytes (IPK2): the block's [`PAGE`] bytes and the page's share of the queue's map (`fmap::entry_bytes`: an
/// entry is a key and a page's three words), so a queue that grows is paid for as it grows. `abi::limits::SOCKET_PAGE_COST` is this number for the programs.
pub const PAGE_COST: u64 =
    PAGE as u64 + crate::fmap::entry_bytes(core::mem::size_of::<(u64, Page)>());

/// The data of a socket end (see the module).
pub struct SockBuf {
    /// The queued pages in order, by a counter that only grows (a read that takes pages out keeps their keys, and puts back what it did not use at the front).
    q: FMap<u64, Page>,
    next_key: u64,
    /// The bytes in `q`.
    queued: usize,
    /// The pages a read holds out, and their bytes (they are still counted: the end owns them and the maker is charged for them).
    out_pages: usize,
    out_bytes: usize,
    reading: bool,
    /// The reserve, when it is in the end: free to be used. `None` while it is the queue's page, or claimed by a writer.
    reserve: Option<Page>,
    claimed: bool,
    /// The list a read uses when the heap has none for it ([`Claim::new`]): made with the end, charged in its floor, back after every read.
    spare: Option<Vec<(u64, Page)>>,
    /// The most bytes the end holds (a whole number of pages, at least one).
    capacity: usize,
    /// The low-water mark in bytes (T410, `SO_RCVLOWAT`): at least 1.
    watermark: usize,
    charge_refused: bool,
    /// The heap refused a write (a page or a slab to stage with): the end's tail room is no room until a read gives pages back, or a writer would be told SHOULD_WAIT
    /// with WRITABLE up and spin. Cleared with `charge_refused`.
    heap_refused: bool,
    need: u32,
    /// The bytes ever queued to this end and the bytes ever taken from it (IPK3: the SOCKET topic's `written` and `read`; `written - read` is what is unread). The
    /// stream's position of the first byte the end holds is `taken` (plus the bytes a read holds out).
    written: u64,
    taken: u64,
}

impl SockBuf {
    /// The end's data at its creation: the reserve and the queue's map made to take [`FLOOR_ENTRIES`] with no allocation. `Err` when the heap has no room;
    /// nothing is charged here.
    pub fn new() -> Result<SockBuf, NoMem> {
        let reserve = Page::new()?;
        let mut spare = Vec::new();
        spare.try_reserve_exact(MAX_PAGES).map_err(|_| NoMem)?;
        let mut q = FMap::new();
        q.fit_for(FLOOR_ENTRIES)?;
        Ok(SockBuf {
            q,
            next_key: 0,
            queued: 0,
            out_pages: 0,
            out_bytes: 0,
            reading: false,
            reserve: Some(reserve),
            claimed: false,
            spare: Some(spare),
            capacity: abi::limits::SOCKET_CAPACITY_DEFAULT,
            watermark: 1,
            charge_refused: false,
            heap_refused: false,
            need: 1,
            written: 0,
            taken: 0,
        })
    }

    /// The kernel heap the map of an end holds whatever its queue: `FLOOR_ENTRIES` entries' blocks, and the lists. What `SOCKET_END_BYTES` charges with the reserve.
    pub const fn floor_bytes() -> u64 {
        crate::fmap::blocks_for(FLOOR_ENTRIES) as u64
            * crate::job::charged_bytes(
                (crate::fmap::CHUNK * core::mem::size_of::<(u64, Page)>()) as u64,
            )
            + crate::job::charged_bytes((MAX_PAGES * core::mem::size_of::<(u64, Page)>()) as u64)
            + 1024
    }

    /// The pages the end owns, each charged to its maker: the queue's, those a read holds out, the reserve (free or claimed). A destroyed end credits this many.
    pub fn pages_owned(&self) -> usize {
        self.q
            .len()
            .saturating_add(self.out_pages)
            .saturating_add(usize::from(self.reserve.is_some()))
            .saturating_add(usize::from(self.claimed))
    }

    /// The bytes queued for a reader (not those a read holds out).
    pub fn queued(&self) -> usize {
        self.queued
    }

    /// The bytes queued and the bytes a read holds out: what a refusal for room is told apart by (a read will free some).
    pub fn unread(&self) -> usize {
        self.queued.saturating_add(self.out_bytes)
    }

    /// Does a read hold pages out?
    pub fn reading(&self) -> bool {
        self.reading
    }

    /// A read can take bytes now: the signal READABLE.
    pub fn readable(&self) -> bool {
        self.queued > 0 && !self.reading
    }

    /// READABLE with the low-water mark (T410): a read can take bytes now **and** the mark is reached, the stream has `ended` (the peer is gone or shut its write side: no more
    /// bytes will come, so what is queued is all there will be), or the peer's writes can go no further (`!writable()`).
    pub fn readable_with(&self, ended: bool) -> bool {
        // (the negative control `fault-socket-watermark-strict`: the mark is passed, not reached)
        let reached = if cfg!(feature = "fault-socket-watermark-strict") {
            self.queued > self.watermark
        } else {
            self.queued >= self.watermark
        };
        self.readable() && (reached || ended || !self.writable())
    }

    /// The **fill** of the end (D32): what a waiter's own byte count is compared with, so that a wait carries its threshold and the end's mark is no wait's to change. 0 while a read
    /// can take nothing (`!readable()`: nothing queued, or a read holds the pages out); `usize::MAX` when what is queued is all there will be or all the peer can add (the stream
    /// has `ended`, or `!writable()`: the cases in which a reader is told whatever the mark, [`SockBuf::readable_with`]); else the bytes queued. A waiter with the count `n`
    /// (at least 1) is told READABLE exactly when `fill() >= n` (`Shown::for_min`); the end's own READABLE is the same test with the end's mark.
    pub fn fill(&self, ended: bool) -> usize {
        if !self.readable() {
            0
        } else if ended || !self.writable() {
            usize::MAX
        } else {
            self.queued
        }
    }

    /// The low-water mark in bytes (1 until set).
    pub fn watermark(&self) -> usize {
        self.watermark
    }

    /// Set the low-water mark (at least 1; the caller refuses 0).
    pub fn set_watermark(&mut self, bytes: usize) {
        self.watermark = bytes.max(1);
    }

    /// The capacity in bytes.
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// Is the reserve in the end, free to be used?
    pub fn reserve_free(&self) -> bool {
        self.reserve.is_some()
    }

    /// Has a writer claimed the reserve?
    pub fn reserve_claimed(&self) -> bool {
        self.claimed
    }

    /// `charge_refused` and `need` (the tests' look).
    pub fn flags(&self) -> (u8, u32) {
        (
            u8::from(self.charge_refused) | (u8::from(self.heap_refused) << 1),
            self.need,
        )
    }

    /// The pages in the queue (the tests' look).
    pub fn queue_len(&self) -> usize {
        self.q.len()
    }

    /// The pages a write may add under the capacity: the capacity's pages less those taken. `own` is whether the writer holds the claimed reserve (which is
    /// then its own page, not another's).
    fn free_pages(&self, own: bool) -> usize {
        let taken = self
            .q
            .len()
            .saturating_add(self.out_pages)
            .saturating_add(usize::from(self.claimed && !own));
        (self.capacity / PAGE).saturating_sub(taken)
    }

    /// The free bytes of the queue's last page (0 with none): what a write's first bytes fill before it takes a page, and the figure a writer stages its next write for
    /// (`Payload::Pages::head`).
    pub fn tail_free(&self) -> usize {
        self.q.last_key_value().map_or(0, |(_, p)| p.free())
    }

    /// What a write can count on (see the module).
    pub fn room(&self) -> usize {
        let free = self.free_pages(false);
        let pages = if self.charge_refused || self.heap_refused {
            free.min(usize::from(self.reserve.is_some()))
        } else {
            free
        };
        // (after a refusal for the heap even the tail's room is not counted: a write needs a slab or a page to stage with, and would be refused)
        let tail = if self.heap_refused {
            0
        } else {
            self.tail_free()
        };
        tail.saturating_add(pages.saturating_mul(PAGE))
    }

    /// The peer's WRITABLE: a write of `need` bytes would be taken whole.
    pub fn writable(&self) -> bool {
        self.room() >= self.need as usize
    }

    /// `need` goes back to 1 once the room reaches it; called at the end of every change of the end (never on the strength of a read alone).
    fn refresh(&mut self) {
        if self.need > 1 && self.room() >= self.need as usize {
            self.need = 1;
        }
    }

    /// Set the capacity: at least one page, rounded up to a whole page. Below what is queued is allowed: nothing is lost and WRITABLE stays low until the end
    /// drains.
    pub fn set_capacity(&mut self, bytes: u64) {
        let page = PAGE as u64;
        let rounded = bytes.max(page).saturating_add(page - 1) / page * page;
        self.capacity = usize::try_from(rounded).unwrap_or(usize::MAX / PAGE * PAGE);
        self.refresh();
    }

    /// A refusal for the heap that no write was part of (a heap that has no page to stage): remembered as a refused charge is.
    pub fn note_short(&mut self) {
        if self.unread() > 0 || self.claimed {
            self.heap_refused = true;
        }
    }

    /// How many bytes a read of up to `max` would deliver now (the claim's rule, without taking anything): 0 when a read holds pages out.
    pub fn peek(&self, max: usize) -> usize {
        if self.reading {
            return 0;
        }
        let mut bytes = 0usize;
        for p in self.q.values().take(MAX_PAGES) {
            if bytes >= max {
                break;
            }
            bytes = bytes.saturating_add(p.len());
        }
        bytes.min(max)
    }

    /// The bytes ever queued to this end (IPK3).
    pub fn written(&self) -> u64 {
        self.written
    }

    /// The bytes ever taken from this end (IPK3): a read that has not committed has taken none.
    pub fn taken(&self) -> u64 {
        self.taken
    }

    /// The stream position of the first byte in the queue: what has been taken, and what a read holds out.
    pub fn front_pos(&self) -> u64 {
        self.taken.saturating_add(self.out_bytes as u64)
    }

    /// Where a peek of up to `max` bytes starts and how many bytes it covers (IPK3): the stream position of the front of the queue, and `min(max, the bytes in
    /// the first [`MAX_PAGES`] pages)`, the number a read of `max` would deliver. `None`: nothing to read now (the queue is empty, or a read holds pages out). A
    /// peek takes nothing and changes nothing, so a read that runs beside it is not told to wait or to start again.
    pub fn peek_start(&self, max: usize) -> Option<(u64, usize)> {
        if self.reading || self.queued == 0 || max == 0 {
            return None;
        }
        Some((self.front_pos(), self.peek(max)))
    }

    /// Copy the stream's bytes from position `pos` into `dst` (at most as many as fit and as the queue holds from there, within its first [`MAX_PAGES`] pages):
    /// how many. 0 when `pos` is no longer in the queue (a read took it, or holds it out) or is past its end. At most `MAX_PAGES` pages are stepped over and
    /// at most `dst.len()` bytes copied: the caller's slices are a page.
    pub fn peek_copy(&self, pos: u64, dst: &mut [u8]) -> usize {
        let front = self.front_pos();
        if pos < front {
            return 0;
        }
        let mut skip = usize::try_from(pos - front).unwrap_or(usize::MAX);
        let mut off = 0usize;
        for p in self.q.values().take(MAX_PAGES) {
            let b = p.bytes();
            if skip >= b.len() {
                skip -= b.len();
                continue;
            }
            let src = b.get(skip..).unwrap_or(&[]);
            skip = 0;
            let n = src.len().min(dst.len() - off);
            if let (Some(s), Some(d)) = (src.get(..n), dst.get_mut(off..off + n)) {
                d.copy_from_slice(s);
            }
            note_work(n, 0);
            off += n;
            if off == dst.len() {
                break;
            }
        }
        off
    }

    /// The entries the queue's map must be able to take for one more call that links `n` pages.
    fn entries_with(&self, n: usize) -> usize {
        self.q
            .len()
            .saturating_add(self.out_pages)
            .saturating_add(usize::from(self.claimed))
            .saturating_add(n)
            .saturating_add(1)
    }

    /// Make sure the map can take `n` more pages with no allocation. `Full`: it cannot, and the caller may not allocate; `NoMemory`: the heap.
    fn make_room(&mut self, n: usize, may_grow: bool) -> Result<(), WriteErr> {
        let want = self.entries_with(n);
        if self.q.fits(want) {
            return Ok(());
        }
        if !may_grow {
            return Err(WriteErr::Full);
        }
        // (with one call's worth of slack, so the next writes find the room made)
        self.q
            .fit_for(want.saturating_add(FLOOR_ENTRIES))
            .map_err(|_| WriteErr::NoMemory)
    }

    /// Claim the reserve for a write that fills it with no lock held. `None`: it is not free (the queue has it, or another writer has claimed it). The map is
    /// made to take it. Give it back with [`SockBuf::link_claimed`] (via `write`) or [`SockBuf::return_reserve`].
    pub fn claim_reserve(&mut self, may_grow: bool) -> Result<Option<Page>, WriteErr> {
        if self.reserve.is_none() {
            return Ok(None);
        }
        // (the room for the claimed page's own link and one more call's: what `write` asks for with `claimed` set. Another writer may link pages between the claim
        // and the write and use it up; then that write is `Full` or a wait, never a loss: the reserve goes back)
        match self.make_room(2, may_grow) {
            Ok(()) => {}
            // (the heap refused with bytes unread: a read will give pages back, so it is a wait, as in `write`)
            Err(WriteErr::NoMemory) if self.unread() > 0 => {
                self.note_short();
                return Err(WriteErr::ShouldWait);
            }
            Err(e) => return Err(e),
        }
        self.claimed = true;
        Ok(self.reserve.take())
    }

    /// A claimed reserve goes back unused (the copy failed, the end is full, the writer must wait for a page of its buffer).
    pub fn return_reserve(&mut self, mut page: Page) {
        page.reset();
        self.claimed = false;
        if self.reserve.is_none() {
            self.reserve = Some(page);
        }
        self.refresh();
    }

    /// A write. `Ok(n)` with `n >= 1` bytes queued (a short write when the room or the charge ran out), or why none were. Nothing is allocated unless
    /// `cx.may_grow`, and nothing is freed: what is not used stays in the payload's pages.
    pub fn write(&mut self, mut src: Payload<'_>, cx: &mut WriteCx<'_>) -> Result<usize, WriteErr> {
        let len = src.len();
        if len == 0 {
            return Ok(0);
        }
        let own = matches!(&src, Payload::Pages { reserve: true, .. });
        let staged = match &src {
            Payload::Bytes(_) => 1,
            Payload::Pages { pages, .. } => pages.len().min(MAX_PAGES),
        };
        let r = match self.make_room(staged, cx.may_grow) {
            Ok(()) => self.write_in(&mut src, cx, own, len),
            Err(e) => Err(e),
        };
        // (the heap refused with bytes unread or the reserve claimed: a read will give pages back, so it is a wait, remembered as a refused charge is)
        let r = match r {
            Err(WriteErr::NoMemory) if self.unread() > 0 || (self.claimed && !own) => {
                self.note_short();
                Err(WriteErr::ShouldWait)
            }
            r => r,
        };
        // (a claimed reserve the write did not link goes back, whatever the answer)
        self.give_back(&mut src);
        self.refresh();
        r
    }

    /// The reserve a refused write claimed goes back (OQ2 review: a write the caller's own end refuses before it reaches [`SockBuf::write`], a full ring of rights records or a
    /// shut write side, must give it back as a write does, or the end's reserve is lost and its heap-less writers wait for ever). `true` if a page went back. Nothing
    /// for a payload that is not the claimed reserve's.
    pub fn give_back(&mut self, src: &mut Payload<'_>) -> bool {
        if !matches!(src, Payload::Pages { reserve: true, .. }) || !self.claimed {
            return false;
        }
        let Payload::Pages { pages, .. } = src else {
            return false;
        };
        match pages.take_first() {
            Some(p) => {
                self.return_reserve(p);
                true
            }
            None => false,
        }
    }

    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: t <= len, the pages and the bytes are bounded by SOCKET_IO_MAX
    fn write_in(
        &mut self,
        src: &mut Payload<'_>,
        cx: &mut WriteCx<'_>,
        own: bool,
        len: usize,
    ) -> Result<usize, WriteErr> {
        let free_pages = self.free_pages(own);
        let t = len.min(self.tail_free());
        // (a write staged for a tail of `head.len()` free bytes needs exactly that tail; nothing has changed yet)
        if src.head_len() > 0 && (t != src.head_len() || len <= src.head_len()) {
            return Err(WriteErr::Restage);
        }
        let rest = len - t;
        let want_pages = match &*src {
            _ if rest == 0 => 0,
            Payload::Bytes(_) => 1,
            Payload::Pages { pages, .. } => pages.len().min(MAX_PAGES),
        };
        let limit = want_pages.min(free_pages);
        let mut refused_charge = false;
        let refused_heap = cx.short;
        // Phase A: decide, charging what is charged; nothing is mutated yet.
        let mut charged = 0usize;
        let mut link = 0usize;
        let mut use_reserve = false;
        if limit > 0 {
            match &*src {
                Payload::Bytes(_) => {
                    if self.reserve.is_some() {
                        use_reserve = true;
                        link = 1;
                    } else if !self.charge_refused && !self.heap_refused {
                        // (a page of its own to stage and charge: the caller makes one before its locks and writes again)
                        return Err(WriteErr::NeedPage);
                    }
                }
                Payload::Pages { reserve, .. } => {
                    if *reserve {
                        use_reserve = true;
                        link = 1;
                    } else if cx.pay.charge() {
                        charged += 1;
                        link = 1;
                    } else {
                        refused_charge = true;
                        if self.reserve.is_some() {
                            use_reserve = true;
                            link = 1;
                        }
                    }
                    while link > 0 && link < limit {
                        if cx.pay.charge() {
                            charged += 1;
                            link += 1;
                        } else {
                            refused_charge = true;
                            break;
                        }
                    }
                }
            }
        }
        let linked_bytes = if link == 0 {
            0
        } else {
            src.linked_bytes(link, t)
        };
        let n = t + linked_bytes;
        if n == 0 || (cx.atomic && n < len) {
            if charged > 0 {
                cx.pay.credit(charged);
            }
            if refused_charge {
                self.charge_refused = true;
            }
            if refused_heap {
                self.heap_refused = true;
            }
            if cx.atomic {
                self.need = u32::try_from(len).unwrap_or(u32::MAX).max(1);
            }
            return Err(WriteErr::ShouldWait);
        }
        // Phase B: mutate. The tail takes its bytes, the pages are linked.
        if t > 0 {
            if let Some(key) = self.q.last_key_value().map(|(k, _)| *k) {
                if let Some(tail) = self.q.get_mut(&key) {
                    src.copy_into(0, t, tail);
                }
            }
        }
        if link > 0 {
            self.link_pages(src, t, link, use_reserve);
        }
        self.queued = self.queued.saturating_add(n);
        self.written = self.written.saturating_add(n as u64);
        if refused_charge {
            self.charge_refused = true;
        }
        if refused_heap {
            self.heap_refused = true;
        }
        Ok(n)
    }

    /// Link the first `link` pages of the payload (or the reserve) after the tail, the first starting at byte `t` of the write.
    fn link_pages(&mut self, src: &mut Payload<'_>, t: usize, link: usize, use_reserve: bool) {
        match src {
            Payload::Bytes(_) => {
                // (the reserve takes the bytes the tail did not)
                let Some(mut pg) = self.reserve.take() else {
                    return;
                };
                src.copy_into(t, src.len() - t, &mut pg);
                self.push(pg);
            }
            Payload::Pages {
                pages,
                reserve,
                head,
                ..
            } => {
                let n = link.min(pages.len());
                // (the linked pages leave the staged list in order: no allocation, at most MAX_PAGES moves; with no head the first starts at byte `t` of the write)
                let mut first = head.is_empty();
                pages.drain_front(n, |mut pg| {
                    if first {
                        pg.skip(t);
                        first = false;
                    }
                    self.push(pg);
                });
                if use_reserve {
                    if *reserve {
                        // (the claimed reserve was the first page)
                        self.claimed = false;
                        *reserve = false;
                    } else if let Some(old) = self.reserve.take() {
                        // (the staged page took the reserve's place: the old block goes back to the heap with the caller's staged list, the charge stays)
                        pages.push(old);
                    }
                }
            }
        }
    }

    /// Append `pg` at the back of the queue (the map's room was made).
    fn push(&mut self, pg: Page) {
        note_work(0, 1);
        let key = self.next_key;
        self.next_key = self.next_key.wrapping_add(1);
        self.q.insert_reserved(key, pg).ok();
    }

    /// Take pages for a read of up to `max` bytes (at least 1): at most [`MAX_PAGES`] whole pages from the front, until `max` bytes are covered. The bytes the
    /// read can deliver are `min(claim.bytes(), max)`. `None`: nothing to read now (the queue is empty, or another read holds pages out). `claim` has room
    /// for [`MAX_PAGES`] (made before any lock).
    pub fn claim(&mut self, max: usize, claim: &mut Claim) -> Option<usize> {
        if self.reading || self.queued == 0 || max == 0 {
            return None;
        }
        if claim.pages.capacity() < MAX_PAGES {
            // (the heap refused the claim's list: the end's own, made with it; there is one whenever no read holds the end)
            claim.pages = self.spare.take()?;
            claim.spare = true;
        }
        claim.pages.clear();
        claim.bytes = 0;
        while (claim.bytes as usize) < max && claim.pages.len() < MAX_PAGES {
            let Some(key) = self.q.first_key_value().map(|(k, _)| *k) else {
                break;
            };
            let Some(pg) = self.q.remove(&key) else { break };
            note_work(0, 1);
            claim.bytes = claim.bytes.saturating_add(pg.len() as u32);
            claim.pages.push((key, pg));
        }
        self.out_pages = claim.pages.len();
        self.out_bytes = claim.bytes as usize;
        self.queued = self.queued.saturating_sub(claim.bytes as usize);
        self.reading = true;
        Some((claim.bytes as usize).min(max))
    }

    /// The read copied `n` bytes of its claim: they are taken. The pages wholly read are given back (left in `claim` for the caller to drop after its locks,
    /// except the last page given back when the end then holds nothing, which becomes the reserve again), the rest are put back at the front.
    pub fn commit(&mut self, claim: &mut Claim, n: usize) -> Committed {
        let claim_bytes = claim.bytes as usize;
        let mut remaining = n.min(claim_bytes);
        let mut whole = 0usize;
        for (_, pg) in &claim.pages {
            let l = pg.len();
            if remaining >= l {
                remaining -= l;
                whole += 1;
            } else {
                break;
            }
        }
        if remaining > 0 {
            if let Some((_, pg)) = claim.pages.get_mut(whole) {
                pg.skip(remaining);
            }
        }
        // (put back at the front, with the keys they had: the map's room is the one they left)
        for (key, pg) in claim.pages.drain(whole..) {
            note_work(0, 1);
            self.queued = self.queued.saturating_add(pg.len());
            self.q.insert_reserved(key, pg).ok();
        }
        self.out_pages = 0;
        self.out_bytes = 0;
        self.reading = false;
        self.taken = self.taken.saturating_add(n.min(claim_bytes) as u64);
        // the last page given back is the reserve again when the end then holds nothing (it is not credited and not dropped)
        if self.q.is_empty() && self.reserve.is_none() && !self.claimed {
            self.take_reserve_from(claim);
        }
        let freed = claim.pages.len();
        claim.bytes = 0;
        if claim.spare {
            // (the heap had no list for this read: the pages it gives back go to the heap now, a few under the lock on this rare path, and the list is the end's again)
            claim.pages.clear();
            self.spare = Some(core::mem::take(&mut claim.pages));
            claim.spare = false;
        }
        if freed > 0 || self.q.is_empty() {
            self.charge_refused = false;
            self.heap_refused = false;
        }
        // (the negative control `fault-socket-need-cleared-on-read`: a read clears `need` whether or not the room reached it)
        if cfg!(feature = "fault-socket-need-cleared-on-read") {
            self.need = 1;
        }
        // the room the map kept beyond what the queue and one more call need is let go, a few blocks at a time (never allocates)
        self.q
            .lower_for(self.entries_with(0).saturating_add(FLOOR_ENTRIES));
        self.refresh();
        Committed { freed }
    }

    /// The last page of the claim becomes the reserve again (a frame of its own: KT13).
    #[inline(never)]
    fn take_reserve_from(&mut self, claim: &mut Claim) {
        if let Some((_, mut pg)) = claim.pages.pop() {
            pg.reset();
            self.reserve = Some(pg);
        }
    }

    /// The read copied nothing (a failed copy, a caller that went): every page goes back, the end as it was.
    pub fn abort(&mut self, claim: &mut Claim) {
        for (key, pg) in claim.pages.drain(..) {
            note_work(0, 1);
            self.queued = self.queued.saturating_add(pg.len());
            self.q.insert_reserved(key, pg).ok();
        }
        claim.bytes = 0;
        if claim.spare {
            self.spare = Some(core::mem::take(&mut claim.pages));
            claim.spare = false;
        }
        self.out_pages = 0;
        self.out_bytes = 0;
        self.reading = false;
        self.refresh();
    }

    /// Free up to `max` pages of a destroyed end's queue (no allocation); true while any remain.
    pub fn shed(&mut self, max: usize) -> bool {
        for _ in 0..max {
            let Some(key) = self.q.first_key_value().map(|(k, _)| *k) else {
                break;
            };
            drop(self.q.remove(&key));
        }
        let n = self.q.len();
        self.q.lower_for(n);
        !self.q.is_empty()
    }

    /// The pages the body frees with its drop beyond [`INLINE_DROP_PAGES`], for the dying list to free in slices.
    pub fn shell_units(&self) -> usize {
        if self.q.len() > INLINE_DROP_PAGES {
            self.q.len()
        } else {
            0
        }
    }

    /// The queue's own audit: the counters are the walk's, the room is made for the entries.
    pub fn audit(&self) -> Result<(), &'static str> {
        let bytes: usize = self.q.values().map(Page::len).sum();
        if bytes != self.queued {
            return Err("the bytes queued are not the pages' bytes");
        }
        if self.written.saturating_sub(self.taken) != self.unread() as u64 {
            return Err("the bytes ever written less those ever taken are not the bytes unread");
        }
        if self.q.short_inserts() != 0 {
            return Err("an insert found no room in the queue's map");
        }
        if self.reading != (self.out_pages > 0) {
            return Err("a read's pages are out with no read, or the reverse");
        }
        if self.q.is_empty() && self.out_pages == 0 && self.reserve.is_none() && !self.claimed {
            return Err("an empty end with no reserve");
        }
        Ok(())
    }
}

/// One rights record of a socket end (OD464): `span` bytes of the stream from position `pos` were written by the one call that also sent `e`, the object the record carries.
#[derive(Debug)]
pub struct RightsRec<E> {
    /// The stream position of the first byte the call wrote: [`SockBuf::written`] at that write.
    pub pos: u64,
    /// The bytes that call wrote (at least 1).
    pub span: u32,
    /// The carried entry (the kernel's: a handle's object, counted as in flight).
    pub e: E,
}

/// The rights records of one socket end (OD464, the one-queue plan 2.3): a **fixed ring of [`SOCKET_RIGHTS_MAX`] records**, made once with the end and never grown, so a write
/// that carries a handle never allocates and never fails for the heap (the maker paid for the ring at creation). Records are in stream order: the first is the next one a read
/// meets. Pure: it takes no lock, frees nothing (the entry a take hands back is the caller's to release after its locks) and never panics; `forbid(unsafe_code)`.
///
/// The rules a socket end relies on:
///
/// * **A read ends at the end of a record's span.** [`RightsQ::bound`] says how many bytes a read that starts at `front_pos` may take for it to take at most one record, and to end
///   where that record's bytes end; whether the read takes the record's first byte.
/// * **A record is delivered with the read that takes its first byte, once.** [`RightsQ::take_front_if_before`] at the commit, with the position the commit leaves the front at. A
///   peek and an abort never call it.
/// * **A full ring refuses a record**, and remembers that it did ([`RightsQ::wait`]): the end's WRITABLE is low until a record leaves the ring (any take or pop clears it).
#[derive(Debug)]
pub struct RightsQ<E> {
    slots: Vec<Option<RightsRec<E>>>,
    head: usize,
    len: usize,
    wait: bool,
}

impl<E> RightsQ<E> {
    /// A ring of [`SOCKET_RIGHTS_MAX`] empty slots, in one allocation. `NoMem` if the heap refuses it (the caller answers NO_MEMORY and the pair is not made).
    pub fn new() -> Result<RightsQ<E>, NoMem> {
        let mut slots = Vec::new();
        slots
            .try_reserve_exact(SOCKET_RIGHTS_MAX)
            .map_err(|_| NoMem)?;
        slots.resize_with(SOCKET_RIGHTS_MAX, || None);
        Ok(RightsQ {
            slots,
            head: 0,
            len: 0,
            wait: false,
        })
    }

    /// The bytes the ring costs its maker for entries of type `E`: the slots and the header. The kernel charges [`abi::limits::SOCKET_RIGHTS_BYTES`] and holds it at least this.
    pub const fn cost() -> usize {
        SOCKET_RIGHTS_MAX * core::mem::size_of::<Option<RightsRec<E>>>()
            + core::mem::size_of::<RightsQ<E>>()
    }

    /// The records queued.
    pub fn len(&self) -> usize {
        self.len
    }

    /// Whether no record is queued.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Whether the ring holds [`SOCKET_RIGHTS_MAX`] records: the next [`RightsQ::push`] is refused.
    pub fn is_full(&self) -> bool {
        self.len == SOCKET_RIGHTS_MAX
    }

    /// Whether a push was refused for a full ring and no record has left since (the end's `rights_wait`): WRITABLE of the writer's end is low while it and [`RightsQ::is_full`] hold.
    pub fn wait(&self) -> bool {
        self.wait
    }

    fn slot(&self, i: usize) -> usize {
        // (`head` and `i` are below the ring's size, so the sum cannot overflow)
        (self.head.saturating_add(i)) % SOCKET_RIGHTS_MAX
    }

    /// A rights write was refused for a full ring (the caller found [`RightsQ::is_full`] before it queued any byte): remembered as [`RightsQ::push`] remembers it, so the
    /// writer's WRITABLE is low until a record leaves.
    pub fn note_refused(&mut self) {
        self.wait = true;
    }

    /// Queue a record: `span` bytes (at least 1) written from stream position `pos`, in order after the last record's span. A full ring gives `e` back and sets [`RightsQ::wait`]; nothing else changes.
    pub fn push(&mut self, pos: u64, span: u32, e: E) -> Result<(), E> {
        if self.is_full() {
            self.wait = true;
            return Err(e);
        }
        debug_assert!(span > 0, "a record spans at least one byte");
        debug_assert!(
            self.last()
                .is_none_or(|l| pos >= l.pos.saturating_add(u64::from(l.span))),
            "records are in stream order and do not overlap"
        );
        let at = self.slot(self.len);
        // (`at` is below the ring's size, so the slot is there: were it not, the entry goes back and nothing changes)
        let Some(slot) = self.slots.get_mut(at) else {
            return Err(e);
        };
        *slot = Some(RightsRec { pos, span, e });
        self.len += 1;
        Ok(())
    }

    fn last(&self) -> Option<&RightsRec<E>> {
        self.at(self.len.checked_sub(1)?)
    }

    /// The first record, which the next read that reaches it takes.
    pub fn front(&self) -> Option<&RightsRec<E>> {
        self.at(0)
    }

    /// The `i`th record from the front.
    fn at(&self, i: usize) -> Option<&RightsRec<E>> {
        if i >= self.len {
            return None;
        }
        self.slots.get(self.slot(i))?.as_ref()
    }

    /// How many bytes a read that starts at stream position `front_pos` and would take at most `max` bytes may take, and whether it takes a record's first byte: `(n, hit)`.
    /// With the first record's first byte among the `max` (its position below `front_pos + max`) the read ends at the end of that record's span, or at `max` if that is sooner,
    /// and `hit`; otherwise it takes `max` and no record. So one read takes at most one record and never goes on past the bytes written with it. A record is never before `front_pos`
    /// (each commit takes the record its bytes pass: [`RightsQ::take_front_if_before`]); one that is (a defect) is met at the read's first byte and ends the read at once after it. `max` of 0 is `(0, false)`.
    pub fn bound(&self, front_pos: u64, max: usize) -> (usize, bool) {
        let Some(r) = self.front() else {
            return (max, false);
        };
        let reach = front_pos.saturating_add(max as u64);
        if r.pos >= reach {
            return (max, false);
        }
        // (the record's first byte is among the read's)
        if cfg!(feature = "fault-rightsq-bound-max") {
            // (the negative control `fault-rightsq-bound-max`: the span's end is ignored, so a read goes on into later bytes)
            return (max, true);
        }
        let to_end = r
            .pos
            .saturating_add(u64::from(r.span))
            .saturating_sub(front_pos);
        // (`min` with `max`, a `usize`, so the conversion cannot lose bits)
        // (a record behind the front, a defect, is delivered with the read's first byte: never a read of 0 bytes, which a stream reader takes for the end)
        let n = to_end.max(1).min(max as u64) as usize;
        (n, true)
    }

    /// The commit of a read that leaves the stream's front at `new_front_pos`: the first record, if its first byte is before that position (the read took it), taken out. Clears
    /// [`RightsQ::wait`] when a record leaves. At most one: [`RightsQ::bound`] ends a read at the first record's span.
    pub fn take_front_if_before(&mut self, new_front_pos: u64) -> Option<E> {
        if self.front()?.pos >= new_front_pos {
            return None;
        }
        self.pop()
    }

    /// The first record's entry, taken out (the teardown of a destroyed end pays them one at a time). Clears [`RightsQ::wait`].
    pub fn pop(&mut self) -> Option<E> {
        if self.len == 0 {
            return None;
        }
        let r = self.slots.get_mut(self.head)?.take()?;
        self.head = self.slot(1);
        self.len -= 1;
        self.wait = false;
        Some(r.e)
    }

    /// The records in stream order.
    pub fn iter(&self) -> impl Iterator<Item = &RightsRec<E>> + '_ {
        (0..self.len).filter_map(move |i| self.at(i))
    }
}
