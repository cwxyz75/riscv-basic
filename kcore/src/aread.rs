//! The read request's record and its state word (AVR2, OD416, KERNEL-V1-SPEC's second amendment of 2026-12-16, INVARIANTS AR1). Pure: the steps that read the VMO and
//! the kernel's blocks are `ksys::aread`'s; this is the record those steps share, and the one word that says who may touch it.
//!
//! **The record** ([`ReadReq`]) is allocated at the call and never moves (a heap cell the request's object owns): the VMO, the range, the cursor, the buffer (atomic
//! bytes: nothing is shared mutably but through atomics, so no `unsafe` is needed here), the waiter node AVR1's index links ([`WaitNode`], whose first
//! word is the state word), the pager it is registered with, the job it is charged to, and the outcome.
//!
//! **The state word** ([`Word`]) is one atomic moved only by compare-and-swap. Its states are *registered* (linked in a pager's index; owned by that pager's `OBJ`),
//! *stepping* (unlinked; owned by the one thread running a step) and *complete*; each may carry the *closed* mark. A generation in its upper bits counts the
//! registrations, so that a closer that read the pager of a registration knows it read that registration's. The moves:
//!
//! * an ender, under the pager's `OBJ`: the node leaves the index and the word goes `REGISTERED -> STEPPING` ([`Word::take`]); the ender then runs the step;
//! * a step that must wait: under the next pager's `OBJ`, in the hold that looked at the page, `STEPPING -> REGISTERED` ([`Word::register`]) and the link; a
//!   step that finishes stores the outcome and goes `STEPPING -> COMPLETE` ([`Word::complete`]), **after which it touches nothing of the record**: the
//!   signal is raised by the object's id, which names nothing once the request is closed;
//! * a close ([`Word::close`]) sets the closed mark. Found `COMPLETE`, it frees. Found `STEPPING`, it returns, and the stepper, seeing the mark at its next
//!   move ([`Word::complete`] and [`Word::register`] refuse, [`Word::is_closed`]), frees instead. Found `REGISTERED`, it takes that pager's `OBJ` **and sets the mark
//!   there**, only if the word is still the one it read (no ender of that pager can move it while the lock is held), unlinks the node in the same hold and frees. The mark
//!   is what makes a request freeable, so until it is set every look at the record is at a live one. If the pager's object is gone its destroyer ends every node it holds,
//!   this one included, and its step frees.
//!
//! Nobody waits for the word and nobody spins on it: it hands ownership over, it is not a lock (CONCURRENCY rule 5). Whoever the word names the owner frees
//! the request, once ([`free`](crate) is `ksys::aread::free`: credit the charge, drop the job's use, give the memory back).

use crate::aspace::VmoRef;
use crate::job::JobId;
use crate::object::ObjId;
use crate::pager::WaitNode;
use crate::sync::{AtomicU64, AtomicUsize, Ordering};
use alloc::vec::Vec;

/// A request linked in a pager's index, waiting for a page (the state's number in `abi::info::read_request`).
pub const REGISTERED: u64 = abi::info::read_request::REGISTERED;
/// A request a thread runs a step of.
pub const STEPPING: u64 = abi::info::read_request::STEPPING;
/// A request that is finished.
pub const COMPLETE: u64 = abi::info::read_request::COMPLETE;
const STATE_MASK: u64 = 3;
/// The closed mark: the request's handle is closed.
pub const CLOSED: u64 = 4;
/// One registration in the generation (bits 3 and up are the count; the count is read by a closer to see that the pager it read is the registration it marks).
const GEN_ONE: u64 = 8;

/// What a close found (and so who frees the request).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Close {
    /// The request was complete: nothing else touches it, the closer frees it.
    Free,
    /// The request was registered and the closer unlinked it under its pager's `OBJ`: nothing else touches it, the closer frees it.
    Unlinked,
    /// A step is running (or an ender owns the request, or its pager's body is on its way out and its destroyer will end the node): the mark is set, and the one who steps it
    /// next, seeing the mark at its next move, frees it. The closer touches nothing of it from here on.
    Handed,
}

/// A request's state word (see the module comment). The node of a thread's wait carries one too, and never moves it.
#[derive(Debug)]
pub struct Word(AtomicU64);

impl Default for Word {
    fn default() -> Word {
        Word::new()
    }
}

impl Word {
    /// A word that is no request's (a thread waiter's node): never moved.
    pub fn new() -> Word {
        Word(AtomicU64::new(0))
    }

    /// The word of a request just made: a step (the creating call's first) is to run.
    pub fn stepping() -> Word {
        Word(AtomicU64::new(STEPPING))
    }

    /// The word now (`Acquire`).
    pub fn load(&self) -> u64 {
        self.0.load(Ordering::Acquire)
    }

    /// The state in `w`.
    pub const fn state_of(w: u64) -> u64 {
        w & STATE_MASK
    }

    /// Is the closed mark in `w`?
    pub const fn closed_in(w: u64) -> bool {
        w & CLOSED != 0
    }

    /// The state now.
    pub fn state(&self) -> u64 {
        Word::state_of(self.load())
    }

    /// Has the request's handle been closed (the stepper's test at each move)?
    pub fn is_closed(&self) -> bool {
        Word::closed_in(self.load())
    }

    /// The stepper, **under the pager's `OBJ`, in the hold that looked at the page**: `STEPPING -> REGISTERED`, a new generation. `false`: the request was closed
    /// (the word is unchanged): the stepper does not link, it frees.
    pub fn register(&self) -> bool {
        let mut w = self.0.load(Ordering::Acquire);
        loop {
            if Word::closed_in(w) && !cfg!(feature = "fault-aread-register-closed") {
                return false;
            }
            debug_assert_eq!(Word::state_of(w), STEPPING, "a step registers");
            let next = ((w & !STATE_MASK).wrapping_add(GEN_ONE)) | REGISTERED;
            match self
                .0
                .compare_exchange(w, next, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => return true,
                Err(now) => w = now,
            }
        }
    }

    /// An ender, **under the pager's `OBJ`**, having unlinked the node: `REGISTERED -> STEPPING`, the closed mark kept. The caller runs the step, or hands the
    /// request to whoever does.
    pub fn take(&self) {
        let mut w = self.0.load(Ordering::Acquire);
        loop {
            debug_assert_eq!(
                Word::state_of(w),
                REGISTERED,
                "an ender takes a registered request"
            );
            let next = (w & !STATE_MASK) | STEPPING;
            match self
                .0
                .compare_exchange(w, next, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => return,
                // (only the closer's mark can have changed it: once)
                Err(now) => w = now,
            }
        }
    }

    /// The stepper's last move: the outcome is stored; `STEPPING -> COMPLETE`. `false`: the request was closed meanwhile, and the stepper frees it. After a
    /// `true` the stepper touches nothing of the record.
    pub fn complete(&self) -> bool {
        let mut w = self.0.load(Ordering::Acquire);
        loop {
            // (negative control `fault-aread-complete-closed`: the closed mark is not looked at, so a request closed during its last step is completed and never freed)
            if Word::closed_in(w) && !cfg!(feature = "fault-aread-complete-closed") {
                return false;
            }
            debug_assert_eq!(Word::state_of(w), STEPPING, "a step completes");
            let next = (w & !STATE_MASK) | COMPLETE;
            match self
                .0
                .compare_exchange(w, next, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => return true,
                Err(now) => w = now,
            }
        }
    }

    /// Set the closed mark if the word is still exactly `w` (a closer's one move). `true`: the mark is set and the caller owns what the state said.
    fn mark(&self, w: u64) -> bool {
        self.0
            .compare_exchange(w, w | CLOSED, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    /// **The close** (AR1): sets the closed mark and says who frees the request. Until the mark is set nobody frees the request (only a closed request is freed), so every look
    /// here is at a live record; after it the closer touches nothing but what the answer names.
    ///
    /// * COMPLETE: the closer frees. STEPPING: the stepper frees at its next move ([`Word::register`] and [`Word::complete`] refuse a closed word).
    /// * REGISTERED with the pager `pager()` read at that word: `locked(p, mark)` runs **under `p`'s `OBJ`** (the kernel's `with_pager`) and calls `mark()` there, which sets
    ///   the mark only if the word is still exactly the one read (a registration is a new generation, so a request that moved on and came back to `p` is not taken for
    ///   this one): no ender of `p` can move the word while the lock is held, so the closer then unlinks the node in the same hold and frees. `Some(false)`: the word had moved
    ///   (an ender took the request, or it finished): look again, each look is another thread's move, nobody is waited for. `None`: `p` is not an object any more, its body is on
    ///   its way out and its destroyer ends every node it holds, this one included: the mark is set without the lock and the destroyer's step frees.
    pub fn close<P: Copy>(
        &self,
        pager: impl Fn() -> P,
        locked: impl Fn(P, &dyn Fn() -> bool) -> Option<bool>,
    ) -> Close {
        loop {
            let w = self.0.load(Ordering::Acquire);
            match Word::state_of(w) {
                COMPLETE => {
                    if self.mark(w) {
                        return Close::Free;
                    }
                }
                STEPPING => {
                    if self.mark(w) {
                        // (negative control `fault-aread-free-stepping`: the closer frees a request a step is running)
                        if cfg!(feature = "fault-aread-free-stepping") {
                            return Close::Free;
                        }
                        return Close::Handed;
                    }
                }
                _ => {
                    let p = pager();
                    match locked(p, &|| self.mark(w)) {
                        Some(true) => return Close::Unlinked,
                        Some(false) => {}
                        None => {
                            if self.mark(w) {
                                return Close::Handed;
                            }
                        }
                    }
                }
            }
        }
    }
}

/// One read request's record (see the module comment). Every field but the plain ones is an atomic; the plain ones are written before the record is shared.
pub struct ReadReq {
    /// The node AVR1's index links, **with the state word in it**; its `tid` is the creating thread's, its key the page the request waits for.
    pub node: WaitNode,
    /// The VMO read, the offset into it, and the bytes asked for.
    pub vmo: VmoRef,
    pub offset: u64,
    pub length: usize,
    /// The job charged (the record as kernel bytes, the buffer as queued data): credited, and its use dropped, by the one free.
    pub job: JobId,
    pub kbytes: u64,
    pub ibytes: u64,
    /// Made from a File that `file_create` made (STR7, STR20): the file's `outside` counts the request's object from its creation until its destruction (`ksys::aread`, `kernel::user::wake`).
    pub view: bool,
    /// Made from a File, a copy included (STR20): the read ends at the file's content size, whatever backs it.
    pub file: bool,
    /// The bytes copied into the buffer so far.
    cursor: AtomicUsize,
    /// How the read ended (`pager::encode`; 0 until complete).
    outcome: crate::sync::AtomicU32,
    /// The object that owns this record (its id names nothing once the handle is closed): two words, set once before the first step.
    obj: [AtomicU64; 2],
    /// The pager the request is registered with, as an object id's two words: written under that pager's `OBJ` before the registering move, read by a closer.
    pager: [AtomicU64; 2],
    /// The request is counted among the waiters for a page out on swap (`kcore::swap::waiting_enter`): set by the step that registered it, cleared by the next move.
    counted: crate::sync::AtomicBool,
    /// The next request of the queue of steps a thread runs after the one it is running (the address of its record, 0: none): written and read only by the thread that owns the
    /// request's step (its word says STEPPING), which is the one thread that holds the request, so the queue needs no room of its own and no allocation (AR1).
    qnext: AtomicUsize,
    /// The bytes the read has copied: atomics, so the record is shared with no `unsafe`; written only by the one stepper, read by `vmo_read_result` after COMPLETE.
    buf: Vec<AtomicU64>,
}

/// What a record is made from (small: the record itself, 264 bytes, is built in its cell and not copied through the frames of the callers, KT13).
pub struct Seed {
    pub vmo: VmoRef,
    pub offset: u64,
    pub job: JobId,
    pub kbytes: u64,
    pub ibytes: u64,
    pub tid: crate::sched::Tid,
    pub prio: u8,
    /// The bytes asked for (the buffer is made after the charge, by the creating call: QUOTA comes before NO_MEMORY).
    pub length: usize,
    /// Made from a File that `file_create` made (STR7), and counted in the file's `outside` already.
    pub view: bool,
    /// Made from a File (STR20): the read ends at the content size.
    pub file: bool,
}

/// A request's buffer: atomic words, little-endian, the first byte the lowest of word 0 (the record is shared with no `unsafe`; a word is eight bytes, so a copy of a page is
/// 512 stores, not 4096). `length` is the request's, the buffer may hold up to seven bytes more.
pub type Buffer = Vec<AtomicU64>;

/// The buffer of a read of `length` bytes (zeroed): `None` without memory for it.
pub fn buffer(length: usize) -> Option<Buffer> {
    let words = length.div_ceil(8);
    let mut buf: Vec<AtomicU64> = Vec::new();
    buf.try_reserve_exact(words).ok()?;
    buf.resize_with(words, || AtomicU64::new(0));
    Some(buf)
}

impl core::fmt::Debug for ReadReq {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("ReadReq")
    }
}

impl ReadReq {
    /// A record for a read of the buffer's length from `seed.vmo` at `seed.offset`, charged `kbytes` and `ibytes` to `job`, made by thread `tid` (priority `prio`, what a swap
    /// area's starved mark carries). Its word says STEPPING: the creating call's step is to run. Not yet placed: the caller builds it in its cell (`FBox::fill_with`) and calls
    /// [`ReadReq::bind`].
    pub fn from_seed(seed: Seed, buf: Buffer) -> ReadReq {
        ReadReq {
            node: WaitNode::request(seed.tid, seed.prio),
            vmo: seed.vmo,
            offset: seed.offset,
            length: seed.length,
            job: seed.job,
            kbytes: seed.kbytes,
            ibytes: seed.ibytes,
            view: seed.view,
            file: seed.file,
            cursor: AtomicUsize::new(0),
            outcome: crate::sync::AtomicU32::new(0),
            obj: [AtomicU64::new(0), AtomicU64::new(0)],
            pager: [AtomicU64::new(0), AtomicU64::new(0)],
            counted: crate::sync::AtomicBool::new(false),
            qnext: AtomicUsize::new(0),
            buf,
        }
    }

    /// The request after this one in the step queue of the thread that owns this request's step (0: none).
    pub fn qnext(&self) -> usize {
        self.qnext.load(Ordering::Relaxed)
    }

    /// Put `next` after this request in the step queue (its owner's thread alone writes it).
    pub fn set_qnext(&self, next: usize) {
        self.qnext.store(next, Ordering::Relaxed);
    }

    /// The record is in its cell and will not move: its node learns the record's address (what an ender hands to the step).
    pub fn bind(&self) {
        self.node.set_req(self.addr());
    }

    /// The record's address (exposed provenance), the name an index's node gives it.
    pub fn addr(&self) -> usize {
        core::ptr::from_ref(self).expose_provenance()
    }

    /// The state word.
    pub fn word(&self) -> &Word {
        self.node.state_word()
    }

    /// The object that owns the record (set by [`ReadReq::set_obj`] before the first step).
    pub fn obj(&self) -> Option<ObjId> {
        ObjId::from_words([
            self.obj[0].load(Ordering::Relaxed),
            self.obj[1].load(Ordering::Relaxed),
        ])
    }

    /// Record the owning object's id (before the record is shared).
    pub fn set_obj(&self, obj: ObjId) {
        let [a, b] = obj.to_words();
        self.obj[0].store(a, Ordering::Relaxed);
        self.obj[1].store(b, Ordering::Relaxed);
    }

    /// The pager the request is registered with, as the last registration wrote it.
    pub fn pager(&self) -> Option<ObjId> {
        ObjId::from_words([
            self.pager[0].load(Ordering::Acquire),
            self.pager[1].load(Ordering::Acquire),
        ])
    }

    /// Record the pager about to be registered with (under its `OBJ`, before [`Word::register`]).
    pub fn set_pager(&self, obj: ObjId) {
        let [a, b] = obj.to_words();
        self.pager[0].store(a, Ordering::Release);
        self.pager[1].store(b, Ordering::Release);
    }

    /// The bytes copied so far (the stepper's; any thread's look is a diagnostic).
    pub fn cursor(&self) -> usize {
        self.cursor.load(Ordering::Relaxed)
    }

    /// Set the cursor (the stepper, STEPPING).
    pub fn set_cursor(&self, n: usize) {
        self.cursor.store(n, Ordering::Relaxed);
    }

    /// The destination of a read that goes on from byte `base` of the request: the stepper's, STEPPING (`ReadDest`: bytes go from the frames to the buffer, a word at a time).
    pub fn dest(&self, base: usize) -> ReqDest<'_> {
        ReqDest { rq: self, base }
    }

    /// Set whether the request is counted as a swap waiter (the stepper, STEPPING); the old value.
    pub fn set_counted(&self, on: bool) -> bool {
        self.counted.swap(on, Ordering::Relaxed)
    }

    /// The bytes of the buffer from `at`, up to `out.len()` of them, into `out`: how many (the result's copy, under the request's `OBJ`, after COMPLETE). Never past the
    /// request's length.
    pub fn take_bytes(&self, at: usize, out: &mut [u8]) -> usize {
        if at.is_multiple_of(8) {
            self.take_words(at, out)
        } else {
            self.take_unaligned(at, out)
        }
    }

    /// [`ReadReq::take_bytes`] from a word's start (every piece of a result begins on one): a word for eight bytes, the last one a part.
    #[inline(never)]
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: `n` counts bytes of `out`
    fn take_words(&self, at: usize, out: &mut [u8]) -> usize {
        // (the common case, every piece of a result begins on a word: a word for eight bytes, the last one a part)
        let room = self.length.saturating_sub(at).min(out.len());
        let Some(out) = out.get_mut(..room) else {
            return 0;
        };
        let (words, rest) = out.as_chunks_mut::<8>();
        let mut cells = self.buf.iter().skip(at / 8);
        let mut n = 0usize;
        for (dst, cell) in words.iter_mut().zip(&mut cells) {
            // (a whole word: a fixed-size store, which is one instruction and not a call of `memcpy`)
            *dst = cell.load(Ordering::Relaxed).to_le_bytes();
            n += 8;
        }
        if let (false, Some(cell)) = (rest.is_empty(), cells.next()) {
            let word = cell.load(Ordering::Relaxed).to_le_bytes();
            let k = rest.len();
            if let Some(src) = word.get(..k) {
                rest.copy_from_slice(src);
            }
            n += k;
        }
        n
    }

    /// [`ReadReq::take_bytes`] from anywhere in a word.
    #[inline(never)]
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: `p < length` and `m <= 8 - b` bound every index; the sums are of lengths of live slices
    fn take_unaligned(&self, at: usize, out: &mut [u8]) -> usize {
        let mut n = 0usize;
        while n < out.len() {
            let p = at + n;
            if p >= self.length {
                break;
            }
            let Some(cell) = self.buf.get(p / 8) else {
                break;
            };
            let word = cell.load(Ordering::Relaxed).to_le_bytes();
            let b = p % 8;
            let m = (8 - b).min(out.len() - n).min(self.length - p);
            let (Some(dst), Some(src)) = (out.get_mut(n..n + m), word.get(b..b + m)) else {
                break;
            };
            dst.copy_from_slice(src);
            n += m;
        }
        n
    }

    /// Store how the read ended (the stepper, before [`Word::complete`], whose release publishes it).
    pub fn set_outcome(&self, o: crate::pager::Outcome) {
        self.outcome
            .store(crate::pager::encode(o), Ordering::Relaxed);
    }

    /// How the read ended, once complete.
    pub fn outcome(&self) -> Option<crate::pager::Outcome> {
        if self.word().state() != COMPLETE {
            return None;
        }
        crate::pager::decode(self.outcome.load(Ordering::Relaxed))
    }

    /// Is the read complete (a closed request is never asked: it has no handle)?
    pub fn is_complete(&self) -> bool {
        self.word().state() == COMPLETE
    }
}

/// Give the record's cell up to the raw world (the object's body keeps its address; `klock::waitlist::free_req` takes it back, once): the address.
pub fn leak(cell: crate::fbox::FBox<ReadReq>) -> usize {
    alloc::boxed::Box::into_raw(cell.into_box()).expose_provenance()
}

/// The bytes of kernel heap one request's record costs (`KernelBytes`).
pub fn record_bytes() -> u64 {
    crate::job::charged_bytes(core::mem::size_of::<ReadReq>() as u64)
}

/// The queued data a read of `length` bytes is charged: its buffer as the allocator holds it (the class or run of frames the heap gives it, `charged_bytes`).
pub fn buffer_bytes(length: usize) -> u64 {
    crate::job::charged_bytes(length as u64)
}

/// Counters the boot tests read (`debug_stat`): how often each part of the protocol ran, so that a test can see it reached the code it means to test.
pub mod stats {
    use core::sync::atomic::{AtomicU64, Ordering};
    /// Steps run (a creating call's first and an ender's).
    pub static STEPS: AtomicU64 = AtomicU64::new(0);
    /// Requests registered with a pager (a step that had to wait).
    pub static REGISTERED: AtomicU64 = AtomicU64::new(0);
    /// Requests completed.
    pub static COMPLETED: AtomicU64 = AtomicU64::new(0);
    /// Requests freed (the one free).
    pub static FREED: AtomicU64 = AtomicU64::new(0);
    /// Closes that found the request complete, in a step (the stepper frees), and registered (the closer unlinked it, or an ender had).
    pub static CLOSE_COMPLETE: AtomicU64 = AtomicU64::new(0);
    pub static CLOSE_STEPPING: AtomicU64 = AtomicU64::new(0);
    pub static CLOSE_REGISTERED: AtomicU64 = AtomicU64::new(0);
    /// Requests freed by a stepper that found the closed mark.
    pub static FREED_BY_STEPPER: AtomicU64 = AtomicU64::new(0);
    /// Read a counter by its index in this module's order (`debug_stat`); all ones past the last.
    pub fn read(i: u64) -> u64 {
        let c = [
            &STEPS,
            &REGISTERED,
            &COMPLETED,
            &FREED,
            &CLOSE_COMPLETE,
            &CLOSE_STEPPING,
            &CLOSE_REGISTERED,
            &FREED_BY_STEPPER,
        ];
        usize::try_from(i)
            .ok()
            .and_then(|i| c.get(i))
            .map_or(u64::MAX, |a| a.load(Ordering::Relaxed))
    }
}

/// Where a request's step puts the bytes it reads (`kcore::aspace::ReadDest`): the buffer from `base`, written straight from the frames.
pub struct ReqDest<'a> {
    rq: &'a ReadReq,
    base: usize,
}

impl crate::aspace::ReadDest for ReqDest<'_> {
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: `d < end <= length`, `b + m <= 8`, and `s` is a frame address plus at most a page
    fn put_frame<M: crate::pagetable::PhysMem>(&mut self, mem: &M, at: usize, pa: u64, n: usize) {
        let mut d = self.base + at;
        let end = d + n;
        let mut s = pa;
        while d < end {
            let Some(cell) = self.rq.buf.get(d / 8) else {
                return;
            };
            let b = d % 8;
            if b == 0 && end - d >= 8 && s.is_multiple_of(8) {
                // (the whole word, from an aligned word of the frame)
                cell.store(mem.read_u64(s), Ordering::Relaxed);
                d += 8;
                s += 8;
            } else {
                // (a part of a word, or a source that is not aligned with it: the bytes are merged into the word the stepper alone writes)
                let m = (8 - b).min(end - d);
                let mut tmp = [0u8; 8];
                let Some(part) = tmp.get_mut(..m) else {
                    return;
                };
                mem.read_bytes(s, part);
                let mut cur = cell.load(Ordering::Relaxed).to_le_bytes();
                let Some(into) = cur.get_mut(b..b + m) else {
                    return;
                };
                into.copy_from_slice(part);
                cell.store(u64::from_le_bytes(cur), Ordering::Relaxed);
                d += m;
                s += m as u64;
            }
        }
    }

    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: as `put_frame`
    fn put_zero(&mut self, at: usize, n: usize) {
        let mut d = self.base + at;
        let end = d + n;
        while d < end {
            let Some(cell) = self.rq.buf.get(d / 8) else {
                return;
            };
            let b = d % 8;
            let m = (8 - b).min(end - d);
            let mut cur = cell.load(Ordering::Relaxed).to_le_bytes();
            let Some(into) = cur.get_mut(b..b + m) else {
                return;
            };
            into.fill(0);
            cell.store(u64::from_le_bytes(cur), Ordering::Relaxed);
            d += m;
        }
    }
}
