//! Deferred work, the pure half (ODV1, `Q-TAILDRAIN` answer 1; SCHED-SMP-SPEC amendment 2026-12-06 (e), exception 2): the rules of the items, the owed kick,
//! the lift and the pending set, as functions over atomics, so that the host and the loom and shuttle models run the kernel's own code.
//!
//! * **An item** (`klock::workq::Item`) is queued at most once at a time: [`try_queue`] is the once-only guard (`swap` to `QUEUED`), and [`begin_run`] puts it back
//!   to `IDLE` **before** the item's `run` starts, so a queue made during the run is a new entry and runs again (no work is lost).
//! * **The kick** is the wake of the kind's worker thread. A producer that holds a lock (or is in a context where a wake is not legal) cannot make it: it
//!   sets the kind's bit in its hart's [`KickWord`] and the hart makes the wake at the next point where it holds no lock (`deferred::kick_owed`).
//! * **The lift** ([`Lift`]) is the priority a waiter that must wait for a worker lends it: `(waiters << 8) | prio`. [`Lift::apply`] sets the worker's base
//!   priority to the larger of its own and the lift's, and is safe against a lift being added or taken away by another hart at the same time: the last
//!   `apply` to end has seen the word as it is at quiescence.
//! * **The pending set** ([`PendingSet`]) is a set of small indices (a placement or move request per device vector slot, ODV2), set from any context and
//!   taken by the one consumer.
//!
//! The model checks are `tests/deferred_model.rs` (loom and shuttle, with negative controls) and the unit tests below.
use crate::sync::{AtomicU64, AtomicU8, AtomicUsize, Ordering};
use alloc::boxed::Box;
use alloc::vec::Vec;

/// What an item's `run` says: finished, or more to do (the item is queued again, at the tail, so a long item interleaves with the others).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Unit {
    Done,
    More,
}

/// An item that is not on a queue.
pub const IDLE: u8 = 0;
/// An item that is on a queue (or in a batch taken from one and not started yet).
pub const QUEUED: u8 = 1;

/// The once-only guard of a queue: true when this call took the item from `IDLE` to `QUEUED` (it is newly queued, and the caller pushes it); false when it was
/// queued already (a no-op). `AcqRel`: the producer's writes before the queue are seen by the consumer that runs the item.
#[inline]
pub fn try_queue(state: &AtomicU8) -> bool {
    state.swap(QUEUED, Ordering::AcqRel) != QUEUED
}

/// The consumer's step before an item's `run`: `IDLE`, so a queue made from now on pushes it again. A **swap** (`AcqRel`), not a store: a producer that stored its
/// work and then found the item `QUEUED` (so did not push it) is ordered before this swap on the state word, so the work it stored is seen by the `run` that
/// follows (a store here would let the run's read of the work be reordered before it, the store-buffering shape, and lose the work).
#[inline]
pub fn begin_run(state: &AtomicU8) {
    let _ = state.swap(IDLE, Ordering::AcqRel);
}

/// The kinds of worker, as bits of a [`KickWord`].
pub const KIND_DEVICE: u8 = 1 << 0;
pub const KIND_MEMORY: u8 = 1 << 1;
pub const KIND_TEARDOWN: u8 = 1 << 2;

/// A hart's owed kicks: one bit per kind of worker. Set by the hart's own code (interrupts off, or at least with no switch), taken by the same hart, and read by
/// other harts for the report only.
pub struct KickWord(AtomicU8);

impl KickWord {
    #[cfg(not(any(loom, shuttle)))]
    pub const fn new() -> KickWord {
        KickWord(AtomicU8::new(0))
    }
    #[cfg(any(loom, shuttle))]
    pub fn new() -> KickWord {
        KickWord(AtomicU8::new(0))
    }

    /// Owe a kick of the kinds in `bits`.
    #[inline]
    pub fn owe(&self, bits: u8) {
        self.0.fetch_or(bits, Ordering::AcqRel);
    }

    /// Is any kick owed? One load.
    #[inline]
    pub fn owed(&self) -> bool {
        self.0.load(Ordering::Acquire) != 0
    }

    /// Take every owed kick (the bits, 0 for none).
    #[inline]
    pub fn take(&self) -> u8 {
        if self.0.load(Ordering::Relaxed) == 0 {
            return 0;
        }
        self.0.swap(0, Ordering::AcqRel)
    }
}

impl Default for KickWord {
    fn default() -> Self {
        KickWord::new()
    }
}

/// The lift of a worker thread: `(waiters << 8) | prio` in one word.
pub struct Lift(AtomicU64);

impl Lift {
    #[cfg(not(any(loom, shuttle)))]
    pub const fn new() -> Lift {
        Lift(AtomicU64::new(0))
    }
    #[cfg(any(loom, shuttle))]
    pub fn new() -> Lift {
        Lift(AtomicU64::new(0))
    }

    /// The word (`SeqCst`: see [`Lift::apply`]).
    #[inline]
    pub fn word(&self) -> u64 {
        self.0.load(Ordering::SeqCst)
    }

    /// The waiters in a word.
    #[inline]
    pub const fn waiters_of(w: u64) -> u64 {
        w >> 8
    }

    /// The priority in a word (0 with no waiter).
    #[inline]
    pub const fn prio_of(w: u64) -> u8 {
        (w & 0xff) as u8
    }

    /// The worker's base priority for a word: its own, or the lift's when that is more.
    #[inline]
    pub const fn target(w: u64, base: u8) -> u8 {
        let p = Lift::prio_of(w);
        if p > base {
            p
        } else {
            base
        }
    }

    /// A waiter of effective priority `prio` begins waiting for the worker: the waiter count up by one and the lift's priority the larger.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: the waiter count is far below 2^56 (one per thread that waits)
    pub fn raise(&self, prio: u8) {
        let mut w = self.0.load(Ordering::SeqCst);
        loop {
            let p = Lift::prio_of(w).max(prio);
            let n = ((Lift::waiters_of(w) + 1) << 8) | u64::from(p);
            match self
                .0
                .compare_exchange_weak(w, n, Ordering::SeqCst, Ordering::SeqCst)
            {
                Ok(_) => return,
                Err(now) => w = now,
            }
        }
    }

    /// A waiter stops waiting: the count down by one, and the priority back to 0 when no waiter is left.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: a lower follows a raise, so the count is at least one
    pub fn lower(&self) {
        // (the negative control: the reset as a plain store of what was read, so a raise between the read and the store is lost)
        if cfg!(feature = "fault-lift-plain-store") {
            let w = self.0.load(Ordering::SeqCst);
            let n = Lift::waiters_of(w).saturating_sub(1);
            let p = if n == 0 { 0 } else { Lift::prio_of(w) };
            self.0.store((n << 8) | u64::from(p), Ordering::SeqCst);
            return;
        }
        let mut w = self.0.load(Ordering::SeqCst);
        loop {
            let n = Lift::waiters_of(w).saturating_sub(1);
            let p = if n == 0 { 0 } else { Lift::prio_of(w) };
            match self.0.compare_exchange_weak(
                w,
                (n << 8) | u64::from(p),
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => return,
                Err(now) => w = now,
            }
        }
    }

    /// Set the worker's base priority to `target(word, base)` through `set`, until the word is the one it was set for: a raise or a lower on another hart
    /// meanwhile makes this call set again, so the **last** `set` of any set of overlapping calls is for the word as it is when they have all ended, and a
    /// lift is never lost or left behind. Returns the last priority set.
    pub fn apply(&self, base: u8, mut set: impl FnMut(u8)) -> u8 {
        loop {
            let w = self.word();
            let p = Lift::target(w, base);
            set(p);
            // (the store of the priority is ordered before the look at the word, and the changes of the word are `SeqCst`: a change this look misses is
            // one whose own `apply` sets after this one's `set`)
            crate::sync::fence(Ordering::SeqCst);
            if self.word() == w {
                return p;
            }
        }
    }
}

impl Default for Lift {
    fn default() -> Self {
        Lift::new()
    }
}

/// A set of indices below a limit, set from any context and taken by the consumer (`fetch_or` and `fetch_and` on the words): every index set is taken
/// exactly once after its set, or is still set.
#[derive(Debug)]
pub struct PendingSet {
    words: Box<[AtomicU64]>,
    len: usize,
}

impl PendingSet {
    /// A set of `len` indices, all clear (sized once, at boot: allocates here and never again).
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: len is a table size, far below usize::MAX - 63
    pub fn new(len: usize) -> PendingSet {
        let n = len.div_ceil(64);
        let mut v = Vec::with_capacity(n.max(1));
        for _ in 0..n.max(1) {
            v.push(AtomicU64::new(0));
        }
        PendingSet {
            words: v.into_boxed_slice(),
            len,
        }
    }

    /// The number of indices.
    pub fn len(&self) -> usize {
        self.len
    }

    /// Is the set sized for no index?
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Put `i` in the set: true when it was not in it (newly set). An index at or past the limit is refused (false).
    #[allow(clippy::indexing_slicing, clippy::arithmetic_side_effects)] // INVARIANT: i < len, so i / 64 < words.len()
    pub fn set(&self, i: usize) -> bool {
        if i >= self.len {
            return false;
        }
        let bit = 1u64 << (i % 64);
        self.words[i / 64].fetch_or(bit, Ordering::AcqRel) & bit == 0
    }

    /// Is `i` in the set now?
    #[allow(clippy::indexing_slicing, clippy::arithmetic_side_effects)] // INVARIANT: as `set`
    pub fn contains(&self, i: usize) -> bool {
        i < self.len && self.words[i / 64].load(Ordering::Acquire) & (1u64 << (i % 64)) != 0
    }

    /// Take one index at or after `from` (wrapping once round the set) out of the set: the first the scan finds that this call cleared. `None` when the
    /// set is empty. The consumer's step; it may also run on two harts at once (a bit is cleared by exactly one of them).
    pub fn take_from(&self, from: usize) -> Option<usize> {
        let from = if from >= self.len { 0 } else { from };
        self.take_range(from, self.len)
            .or_else(|| self.take_range(0, from))
    }

    /// Take the first index in `[lo, hi)`.
    #[allow(clippy::indexing_slicing, clippy::arithmetic_side_effects)] // INVARIANT: w * 64 < hi <= len, so w < words.len(); shifts are by less than 64
    fn take_range(&self, lo: usize, hi: usize) -> Option<usize> {
        let mut w = lo / 64;
        while w * 64 < hi {
            loop {
                let mut m = self.words[w].load(Ordering::Acquire);
                if w * 64 < lo {
                    m &= !0u64 << (lo - w * 64);
                }
                if (w + 1) * 64 > hi {
                    m &= (1u64 << (hi - w * 64)) - 1;
                }
                if m == 0 {
                    break;
                }
                let bit = m.trailing_zeros();
                let b = 1u64 << bit;
                if self.words[w].fetch_and(!b, Ordering::AcqRel) & b != 0 {
                    return Some(w * 64 + bit as usize);
                }
            }
            w += 1;
        }
        None
    }

    /// Is any index in the set?
    pub fn any(&self) -> bool {
        self.words.iter().any(|w| w.load(Ordering::Acquire) != 0)
    }
}

/// Requests that an index (a source) be moved to a file, made from any context with no lock and taken by a worker (ODV2): [`Wants::ask`] stores the file asked
/// for, then sets the index in the set; [`Wants::take`] takes an index out of the set, then loads the file. So a request is never lost: an `ask` that comes
/// after the worker's take sets the index again, and the worker's load sees the file of the latest `ask` that stored before the take. [`Wants::withdraw`] cancels
/// an index's request (an explicit move that came later).
#[derive(Debug)]
pub struct Wants {
    file: Box<[AtomicUsize]>,
    set: PendingSet,
}

/// The file of an index nobody wants a move for.
pub const NO_WANT: usize = usize::MAX;

impl Wants {
    /// Requests for `len` indices, none asked (sized once, at boot).
    pub fn new(len: usize) -> Wants {
        let mut v = Vec::with_capacity(len);
        for _ in 0..len {
            v.push(AtomicUsize::new(NO_WANT));
        }
        Wants {
            file: v.into_boxed_slice(),
            set: PendingSet::new(len),
        }
    }

    /// Ask that `i` be moved to `file`. True when the worker has to be woken (the index was not in the set).
    pub fn ask(&self, i: usize, file: usize) -> bool {
        let Some(w) = self.file.get(i) else {
            return false;
        };
        // (`fault-wants-set-first`, the negative control of `wants_concurrency`: the index set, then the file stored: a take between the two acts on the old file and
        // the new one is never acted on)
        if cfg!(feature = "fault-wants-set-first") {
            let newly = self.set.set(i);
            w.store(file, Ordering::Release);
            return newly;
        }
        w.store(file, Ordering::Release);
        self.set.set(i)
    }

    /// Take one request: the index and the file asked for (`None` for the file when it was withdrawn). `None`: nothing asked.
    pub fn take(&self) -> Option<(usize, Option<usize>)> {
        let i = self.set.take_from(0)?;
        let f = self.file.get(i)?.load(Ordering::Acquire);
        Some((i, (f != NO_WANT).then_some(f)))
    }

    /// Is any request waiting?
    pub fn any(&self) -> bool {
        self.set.any()
    }

    /// Is `i`'s request still for `file` (not withdrawn or asked again since a `take` returned it)? Checked inside the section that acts on it.
    pub fn still(&self, i: usize, file: usize) -> bool {
        self.file
            .get(i)
            .is_some_and(|w| w.load(Ordering::Acquire) == file)
    }

    /// Withdraw `i`'s request (a move made some other way since): the worker finds no file.
    pub fn withdraw(&self, i: usize) {
        if let Some(w) = self.file.get(i) {
            w.store(NO_WANT, Ordering::Release);
        }
    }
}

#[cfg(all(test, not(any(loom, shuttle))))]
mod tests {
    use super::*;

    #[test]
    fn the_guard_admits_one_queue_until_the_run_begins() {
        let s = AtomicU8::new(IDLE);
        assert!(try_queue(&s));
        assert!(!try_queue(&s));
        begin_run(&s);
        assert!(try_queue(&s), "a queue after the run began is a new entry");
    }

    #[test]
    fn kicks_are_owed_by_kind_and_taken_once() {
        let k = KickWord::new();
        assert!(!k.owed());
        k.owe(KIND_DEVICE);
        k.owe(KIND_TEARDOWN);
        assert!(k.owed());
        assert_eq!(k.take(), KIND_DEVICE | KIND_TEARDOWN);
        assert_eq!(k.take(), 0);
    }

    #[test]
    fn the_lift_is_the_highest_waiter_and_resets_with_the_last() {
        let l = Lift::new();
        let mut last = 0;
        assert_eq!(l.apply(8, |p| last = p), 8);
        l.raise(20);
        l.raise(12);
        assert_eq!(l.apply(8, |p| last = p), 20);
        l.lower();
        assert_eq!(
            l.apply(8, |p| last = p),
            20,
            "one waiter left: the priority stays"
        );
        l.lower();
        assert_eq!(l.apply(8, |p| last = p), 8);
        assert_eq!(last, 8);
        assert_eq!(l.word(), 0);
    }

    #[test]
    fn the_pending_set_takes_each_index_once() {
        let p = PendingSet::new(130);
        assert!(p.set(3));
        assert!(!p.set(3));
        assert!(p.set(64));
        assert!(p.set(129));
        assert!(!p.set(130), "past the limit");
        assert_eq!(p.take_from(4), Some(64));
        assert_eq!(p.take_from(4), Some(129));
        assert_eq!(p.take_from(4), Some(3), "the scan wraps");
        assert_eq!(p.take_from(0), None);
        assert!(!p.any());
    }

    #[test]
    fn a_take_from_the_middle_of_a_word_sees_the_bits_below() {
        let p = PendingSet::new(64);
        assert!(p.set(2));
        assert_eq!(p.take_from(10), Some(2));
        assert_eq!(p.take_from(10), None);
    }
}
