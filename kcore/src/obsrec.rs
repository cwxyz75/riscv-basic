//! The observer records (OSP4 phase 2, SCHED-SMP-SPEC amendment of 2026-12-04 (b)): one per admitted thread, in a table of **fixed capacity** that lives
//! in a registry's [`crate::object::Shared`], so a call reaches them with a shared reference. Each field is an atomic: a record is read and written only by
//! the holder of the lock of the object whose list it is on (or, for a record on no list, by its own thread's admission and registration, under the
//! registry's owner), so the atomics need no ordering stronger than `Relaxed` of their own; the lock that is held orders them. The one exception is a
//! waiter's look at its own record after it was woken, with no lock (`View::forget` of a record that reads unregistered, then the matched word): `on`
//! is stored with `Release`, and a look with no lock that reads a record unregistered makes an `Acquire` fence ([`RecArena::unlisted_fence`]), so it
//! shows the word the match wrote before it unlinked the record (OLF5). The walks under a lock need no ordering of their own. That pair (`on`, the
//! matched word and the fence) is loom's under `--cfg loom` (`latch`); `hot_concurrency`'s latch model checks it.
//!
//! The capacity is set when the table is made (the kernel: the thread backstop, at boot, before the table is shared; the host tests: a small default,
//! grown while the registry is its only owner). A record is handed out at a thread's admission and given back at its retirement.

use crate::object::ObjId;
use crate::observe::{ObsKind, Tid, Via};
use alloc::boxed::Box;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};

/// The atomics of the latch (OLF5): the `on` flag, the matched word, and the fence of a look with no lock. Loom's under `--cfg loom`, so that the model
/// checks their orderings; `core`'s otherwise, shuttle included ([`crate::sync`] is not used: shuttle is sequentially consistent and could check no
/// ordering here, and more scheduling points would move the seeded schedules of the models that use these records).
mod latch {
    #[cfg(not(loom))]
    pub use core::sync::atomic::{fence, AtomicBool as Flag, AtomicU32 as Word, Ordering};
    #[cfg(loom)]
    pub use loom::sync::atomic::{fence, AtomicBool as Flag, AtomicU32 as Word, Ordering};

    /// The ordering of every store of `on`; the one that matters is the unlink's, after the writer of a matched word.
    #[cfg(not(feature = "fault-latch-on-relaxed"))]
    pub const UNLINKED: Ordering = Ordering::Release;
    /// Negative control (`fault-latch-on-relaxed`): the unlink publishes nothing, so a look that reads it may still read the word of before the match.
    /// (The registration's store is relaxed with it, which the model does not see: it is made before the threads start.)
    #[cfg(feature = "fault-latch-on-relaxed")]
    pub const UNLINKED: Ordering = Ordering::Relaxed;
}

/// No record (the end of a list or a chain).
pub const NIL: u32 = u32::MAX;

/// An object's list of observers (arrival order): its first and last records, `NIL` for none. Kept where the object's waiters are locked: in its slot
/// (under `OBJ`), or, for a port, with its ready list (under `PORTQ`, `Object::q_list`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ObsList {
    pub head: u32,
    pub tail: u32,
}

impl ObsList {
    pub const EMPTY: ObsList = ObsList {
        head: NIL,
        tail: NIL,
    };
}

impl Default for ObsList {
    fn default() -> Self {
        ObsList::EMPTY
    }
}

/// What a registered record waits on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct On {
    pub obj: ObjId,
    pub kind: ObsKind,
    pub via: Via,
}

/// A copy of one record.
#[derive(Clone, Copy, Debug)]
pub struct Rec {
    pub thread: Tid,
    pub on: Option<On>,
    /// The next and the previous record on the object's list (arrival order).
    pub next: u32,
    pub prev: u32,
    /// The record is on a list kept under the object's second lock (a port's waiters, `PORTQ`), not in its slot.
    pub q: bool,
}

impl Rec {
    pub const fn fresh(thread: Tid) -> Rec {
        Rec {
            thread,
            on: None,
            next: NIL,
            prev: NIL,
            q: false,
        }
    }
}

/// One record's cell.
struct Cell {
    thread: AtomicU64,
    on: latch::Flag,
    q: AtomicBool,
    obj_index: AtomicU32,
    obj_gen: AtomicU64,
    /// The kind's tag in the high half, its mask or transaction id in the low.
    kind: AtomicU64,
    via_table: AtomicU64,
    via_handle: AtomicU64,
    next: AtomicU32,
    prev: AtomicU32,
    /// The call a `Call` registration waits for (CALL2: the call's reply id, 64 bits; the kind word holds only its tag).
    call: AtomicU64,
    /// The signal word that matched the record's `Mask` and removed it (OLF5; 0: none). Written by the mutation that unlinks the record, under the
    /// object's lock, before it unlinks it; cleared at registration; taken by the record's own thread when its wait ends.
    matched: latch::Word,
    /// The priority bucket of a port waiter's record, or the grant its port's rule left it (`observe::PortWaiters`, IPF2). Written under the port's
    /// `PORTQ` and by the record's own thread.
    bucket: AtomicU32,
    /// The record's place on a hart's list of port waiters whose thread's priority changed (`portwait::PortHooks`), and whether it is on one.
    refile_next: AtomicU32,
    refile_queued: AtomicBool,
    /// The record's place on the chain of an answer whose wake vector had no room (`observe::Answer`), and whether it is on one. Not part of [`Rec`]: a
    /// registration or a retirement never touches them.
    /// (The model checkers' atomics, so that they interleave a claim with the owner's drain.)
    wake_next: crate::sync::AtomicU32,
    wake_queued: crate::sync::AtomicBool,
    /// The next free record while this one is on the free stack ([`RecArena::pop_free`]; meaningless otherwise).
    free_next: AtomicU32,
}

impl Cell {
    fn new() -> Cell {
        Cell {
            thread: AtomicU64::new(u64::MAX),
            on: latch::Flag::new(false),
            q: AtomicBool::new(false),
            obj_index: AtomicU32::new(0),
            obj_gen: AtomicU64::new(0),
            kind: AtomicU64::new(0),
            via_table: AtomicU64::new(0),
            via_handle: AtomicU64::new(0),
            next: AtomicU32::new(NIL),
            prev: AtomicU32::new(NIL),
            call: AtomicU64::new(0),
            matched: latch::Word::new(0),
            bucket: AtomicU32::new(0),
            refile_next: AtomicU32::new(NIL),
            refile_queued: AtomicBool::new(false),
            wake_next: crate::sync::AtomicU32::new(NIL),
            wake_queued: crate::sync::AtomicBool::new(false),
            free_next: AtomicU32::new(NIL),
        }
    }
}

fn kind_word(k: ObsKind) -> u64 {
    match k {
        ObsKind::Mask(m) => u64::from(m),
        ObsKind::Poller(m) => (1u64 << 32) | u64::from(m),
        ObsKind::Call(_) => 2u64 << 32,
        ObsKind::Count(m, _) => (3u64 << 32) | u64::from(m),
    }
}

fn kind_of(w: u64, call: u64) -> ObsKind {
    let arg = w as u32;
    match w >> 32 {
        0 => ObsKind::Mask(arg),
        1 => ObsKind::Poller(arg),
        // (D32: the count is in the `call` word, which a `Call` uses for its id and nothing else uses)
        3 => ObsKind::Count(arg, call),
        _ => ObsKind::Call(call),
    }
}

/// The free stack's head word: the tag in the high half, the index of the top record in the low.
#[cfg(not(feature = "fault-obs-stack-no-tag"))]
fn pack_free(tag: u32, top: u32) -> u64 {
    (u64::from(tag) << 32) | u64::from(top)
}

/// Negative control (`fault-obs-stack-no-tag`, `observer_concurrency` must fail with it): the head without its tag, so a pop whose top was taken and put
/// back meanwhile succeeds, and a record is handed out twice (ABA).
#[cfg(feature = "fault-obs-stack-no-tag")]
fn pack_free(_tag: u32, top: u32) -> u64 {
    u64::from(top)
}

/// [`pack_free`]'s two halves.
fn unpack_free(h: u64) -> (u32, u32) {
    ((h >> 32) as u32, h as u32)
}

/// Told of every record that goes on an answer's chain and comes off it (a debug kernel's check of the rule of [`crate::observe::Answer::drain_wakes`]:
/// a hart that owes a wake passes no preemption point, window or sleep and does not turn its interrupts on). Both calls are made on the hart that owes
/// the wake, with no allocation and no lock.
pub trait ChainWatch: Sync {
    /// A record was claimed for a chain.
    fn claimed(&self);
    /// A record came off a chain.
    fn drained(&self);
}

/// The records (see the module comment).
pub struct RecArena {
    /// The debug kernel's check of the chains ([`ChainWatch`]).
    #[cfg(debug_assertions)]
    watch: Option<&'static dyn ChainWatch>,
    /// The head of the stack of free records (ORG2, K22: admission has no map and no list under a lock): the index in the low 32 bits ([`NIL`]: none), a
    /// **tag** in the high 32 bits, bumped by every push and pop, so that a pop whose top was taken and put back meanwhile fails its compare-and-swap
    /// (ABA). A free record is one whose thread is `u64::MAX` (`Rec::fresh(u64::MAX)`); the stack links them through `Cell::free_next`.
    free: crate::sync::AtomicU64,
    /// Blocks of at most a block's bytes each (`chunkvec::BLOCK_BYTES`, OD227 point 7: no table grows as one run past the stated order), made
    /// once with the arena; they never move or grow, so a record is reached with `&self` from any hart.
    blocks: Box<[Box<[Cell]>]>,
    len: usize,
}

/// Records in one block of the arena.
const PER_BLOCK: usize = {
    let n = crate::chunkvec::BLOCK_BYTES / core::mem::size_of::<Cell>();
    if n == 0 {
        1
    } else {
        n
    }
};

impl RecArena {
    /// A table of `cap` records.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: PER_BLOCK is at least 1; the counts are at most `cap`
    pub fn new(cap: usize) -> RecArena {
        let nblocks = cap.div_ceil(PER_BLOCK);
        let mut blocks = alloc::vec::Vec::with_capacity(nblocks);
        let mut left = cap;
        while left > 0 {
            let n = left.min(PER_BLOCK);
            let mut v = alloc::vec::Vec::with_capacity(n);
            v.resize_with(n, Cell::new);
            blocks.push(v.into_boxed_slice());
            left -= n;
        }
        let a = RecArena {
            #[cfg(debug_assertions)]
            watch: None,
            free: crate::sync::AtomicU64::new(pack_free(0, NIL)),
            blocks: blocks.into_boxed_slice(),
            len: cap,
        };
        a.rebuild_free();
        a
    }

    /// The free stack made again from the records: every one whose thread is `u64::MAX`, the lowest index on top (only while the table has no other
    /// user: it is made, or grown at boot or in a test).
    fn rebuild_free(&self) {
        self.free
            .store(pack_free(0, NIL), crate::sync::Ordering::SeqCst);
        for i in (0..self.len).rev() {
            if self.thread(i as u32) == Some(u64::MAX) {
                self.push_free(i as u32);
            }
        }
    }

    /// A free record's index, for the thread that is being admitted (ORG2, K22: the whole of admission's shared part: one compare-and-swap on the
    /// stack's head). `None` when every record is in use: the caller's wait polls (NO_MEMORY). The record still holds its last state: the caller
    /// stores its own with [`RecArena::set`].
    pub fn pop_free(&self) -> Option<u32> {
        use crate::sync::Ordering::{Acquire, Relaxed, SeqCst};
        let mut h = self.free.load(Acquire);
        loop {
            let (tag, top) = unpack_free(h);
            if top == NIL {
                return None;
            }
            // (read before the swap: a stale link is caught by the tag, which has moved if the top was popped and pushed back meanwhile)
            let next = self.cell(top as usize)?.free_next.load(Relaxed);
            match self.free.compare_exchange(
                h,
                pack_free(tag.wrapping_add(1), next),
                SeqCst,
                Acquire,
            ) {
                Ok(_) => return Some(top),
                Err(now) => h = now,
            }
        }
    }

    /// Give record `i` back to the free stack (its thread already set to `u64::MAX`).
    pub fn push_free(&self, i: u32) {
        use crate::sync::Ordering::{Acquire, Relaxed, SeqCst};
        let Some(c) = self.cell(i as usize) else {
            return;
        };
        let mut h = self.free.load(Acquire);
        loop {
            let (tag, top) = unpack_free(h);
            c.free_next.store(top, Relaxed);
            match self
                .free
                .compare_exchange(h, pack_free(tag.wrapping_add(1), i), SeqCst, Acquire)
            {
                Ok(_) => return,
                Err(now) => h = now,
            }
        }
    }

    /// The records on the free stack, counted by walking it (an audit: the table has no other user while it runs, or the answer may be torn).
    pub fn free_len(&self) -> usize {
        let (_, mut cur) = unpack_free(self.free.load(crate::sync::Ordering::SeqCst));
        let mut n = 0usize;
        while cur != NIL && n <= self.len {
            n = n.saturating_add(1);
            cur = self
                .cell(cur as usize)
                .map_or(NIL, |c| c.free_next.load(Relaxed));
        }
        n
    }

    /// How many records the table holds.
    pub fn capacity(&self) -> usize {
        self.len
    }

    /// Record `i`'s cell.
    fn cell(&self, i: usize) -> Option<&Cell> {
        self.blocks.get(i / PER_BLOCK)?.get(i % PER_BLOCK)
    }

    /// A copy of record `i` (None past the capacity).
    pub fn get(&self, i: u32) -> Option<Rec> {
        let c = self.cell(i as usize)?;
        let on = c.on.load(latch::Ordering::Relaxed).then(|| On {
            obj: ObjId::from_parts(c.obj_index.load(Relaxed), c.obj_gen.load(Relaxed)),
            kind: kind_of(c.kind.load(Relaxed), c.call.load(Relaxed)),
            via: Via {
                table: c.via_table.load(Relaxed),
                handle: c.via_handle.load(Relaxed),
            },
        });
        Some(Rec {
            thread: c.thread.load(Relaxed),
            on,
            next: c.next.load(Relaxed),
            prev: c.prev.load(Relaxed),
            q: c.q.load(Relaxed),
        })
    }

    /// Store `r` as record `i` (nothing past the capacity).
    pub fn set(&self, i: u32, r: Rec) {
        let Some(c) = self.cell(i as usize) else {
            return;
        };
        c.thread.store(r.thread, Relaxed);
        self.set_on(i, r.on);
        c.next.store(r.next, Relaxed);
        c.prev.store(r.prev, Relaxed);
        c.q.store(r.q, Relaxed);
    }

    /// Whether record `i` is on a list under the object's second lock.
    pub fn set_q(&self, i: u32, q: bool) {
        if let Some(c) = self.cell(i as usize) {
            c.q.store(q, Relaxed);
        }
    }

    /// What record `i` waits on.
    pub fn set_on(&self, i: u32, on: Option<On>) {
        let Some(c) = self.cell(i as usize) else {
            return;
        };
        if let Some(on) = on {
            c.obj_index.store(on.obj.index(), Relaxed);
            c.obj_gen.store(on.obj.gen(), Relaxed);
            c.kind.store(kind_word(on.kind), Relaxed);
            match on.kind {
                ObsKind::Call(id) => c.call.store(id, Relaxed),
                ObsKind::Count(_, n) => c.call.store(n, Relaxed),
                _ => {}
            }
            c.via_table.store(on.via.table, Relaxed);
            c.via_handle.store(on.via.handle, Relaxed);
        }
        c.on.store(on.is_some(), latch::UNLINKED);
    }

    /// Record `i` goes on the list headed by `head` (one hart's, pushed and popped by it alone), unless it is on a list already.
    pub(crate) fn refile_push(&self, i: u32, head: &crate::sync::AtomicU32) {
        let Some(c) = self.cell(i as usize) else {
            return;
        };
        if c.refile_queued.swap(true, crate::sync::Ordering::AcqRel) {
            return;
        }
        c.refile_next
            .store(head.load(crate::sync::Ordering::Relaxed), Relaxed);
        head.store(i, crate::sync::Ordering::Relaxed);
    }

    /// The next record off the list headed by `head`, free to be queued again: a change of priority after this queues it once more.
    pub(crate) fn refile_pop(&self, head: &crate::sync::AtomicU32) -> Option<u32> {
        let i = head.load(crate::sync::Ordering::Relaxed);
        let c = self.cell(i as usize)?;
        head.store(c.refile_next.load(Relaxed), crate::sync::Ordering::Relaxed);
        c.refile_queued.store(false, crate::sync::Ordering::Release);
        crate::sync::fence(crate::sync::Ordering::SeqCst);
        Some(i)
    }

    /// The object record `i` was last registered on (kept after it is unlisted: a port's grant names its port by it).
    pub fn obj(&self, i: u32) -> ObjId {
        self.cell(i as usize).map_or(ObjId::NONE, |c| {
            ObjId::from_parts(c.obj_index.load(Relaxed), c.obj_gen.load(Relaxed))
        })
    }

    /// Record `i`'s bucket word.
    pub fn bucket(&self, i: u32) -> u32 {
        self.cell(i as usize).map_or(0, |c| c.bucket.load(Relaxed))
    }

    pub fn set_bucket(&self, i: u32, v: u32) {
        if let Some(c) = self.cell(i as usize) {
            c.bucket.store(v, Relaxed);
        }
    }

    /// A look with no lock read a record as unregistered: what the unlinker wrote before it unlinked it is visible after this (OLF5).
    pub fn unlisted_fence() {
        // (the negative control `fault-latch-no-fence`: the look orders nothing, so it may read the word of before the match)
        if !cfg!(feature = "fault-latch-no-fence") {
            latch::fence(latch::Ordering::Acquire);
        }
    }

    /// Write the word record `i` was matched with (OLF5; `View::settle`'s evaluation, under the object's lock, before it unlinks the record). 0
    /// clears it.
    pub fn set_matched(&self, i: u32, word: u32) {
        if let Some(c) = self.cell(i as usize) {
            c.matched.store(word, latch::Ordering::Release);
        }
    }

    /// The word record `i` was matched with and nobody has taken (0: none).
    pub fn matched(&self, i: u32) -> u32 {
        self.cell(i as usize)
            .map_or(0, |c| c.matched.load(latch::Ordering::Acquire))
    }

    /// [`RecArena::matched`], taken: the record has none afterwards.
    pub fn take_matched(&self, i: u32) -> u32 {
        // (a look first: the usual wait has none, and pays no write)
        let word = self.matched(i);
        if word != 0 {
            self.set_matched(i, 0);
        }
        word
    }

    /// The thread of record `i`.
    pub fn thread(&self, i: u32) -> Option<Tid> {
        self.cell(i as usize).map(|c| c.thread.load(Relaxed))
    }

    /// The link fields of record `i`.
    pub fn next(&self, i: u32) -> u32 {
        self.cell(i as usize).map_or(NIL, |c| c.next.load(Relaxed))
    }
    pub fn set_next(&self, i: u32, v: u32) {
        if let Some(c) = self.cell(i as usize) {
            c.next.store(v, Relaxed);
        }
    }
    pub fn set_prev(&self, i: u32, v: u32) {
        if let Some(c) = self.cell(i as usize) {
            c.prev.store(v, Relaxed);
        }
    }

    /// Claim record `i` for an answer's chain (every wake goes on one, A3): true when the caller owns it now, and then it must link it and drain it
    /// ([`RecArena::wake_unchain`]); false when it is on some answer's chain already, whose owner wakes it after its delivery clears the flag, so after
    /// the caller's match wrote its word and unlinked the record.
    pub(crate) fn wake_chain_claim(&self, i: u32) -> bool {
        let Some(c) = self.cell(i as usize) else {
            debug_assert!(false, "a record off a list is past the table");
            return false;
        };
        // (a `swap` and not a compare-exchange: a claim that loses must still write, so that the owner's clear reads from it and takes in what the
        // loser wrote before it)
        // (the negative control `fault-wake-chain-no-flag`: the append takes a record that is on another answer's chain, and rewrites its link)
        if cfg!(feature = "fault-wake-chain-no-flag") {
            c.wake_queued.store(true, crate::sync::Ordering::Release);
        } else if c.wake_queued.swap(true, crate::sync::Ordering::AcqRel) {
            return false;
        }
        c.wake_next.store(NIL, crate::sync::Ordering::Relaxed);
        #[cfg(debug_assertions)]
        if let Some(w) = self.watch {
            w.claimed();
        }
        true
    }

    /// Link record `next` after record `i` on a chain the caller owns both records of.
    pub(crate) fn set_wake_next(&self, i: u32, next: u32) {
        if let Some(c) = self.cell(i as usize) {
            c.wake_next.store(next, crate::sync::Ordering::Relaxed);
        }
    }

    /// Take record `i` off the chain the caller owns: the next record on it, and `i` is free to be chained again. The link is read **before** the flag
    /// is cleared, so a collector that claims the record afterwards cannot change what the owner follows. The clear is a swap (`AcqRel`), not a store:
    /// it takes in what a collector that lost the claim wrote before it (its match, a new thread's admission), which the thread's read and the wake that
    /// follow must see.
    pub(crate) fn wake_unchain(&self, i: u32) -> u32 {
        let Some(c) = self.cell(i as usize) else {
            return NIL;
        };
        let next = c.wake_next.load(crate::sync::Ordering::Relaxed);
        c.wake_queued.swap(false, crate::sync::Ordering::AcqRel);
        #[cfg(debug_assertions)]
        if let Some(w) = self.watch {
            w.drained();
        }
        next
    }

    /// Tell `w` of every claim and drain from now on (debug builds; nothing in a release build).
    pub fn set_chain_watch(&mut self, w: &'static dyn ChainWatch) {
        #[cfg(debug_assertions)]
        {
            self.watch = Some(w);
        }
        let _ = w;
    }

    /// Is record `i` on the chain of some answer?
    pub fn wake_queued(&self, i: u32) -> bool {
        self.cell(i as usize)
            .is_some_and(|c| c.wake_queued.load(crate::sync::Ordering::Relaxed))
    }

    /// A table of `cap` records holding this one's first records (growth, while the registry is the table's only owner).
    pub fn grown(&self, cap: usize) -> RecArena {
        #[cfg_attr(not(debug_assertions), allow(unused_mut))]
        let mut a = RecArena::new(cap.max(self.capacity()));
        #[cfg(debug_assertions)]
        {
            a.watch = self.watch;
        }
        for i in 0..self.capacity() {
            let i = i as u32;
            if let Some(r) = self.get(i) {
                a.set(i, r);
            }
            // (only while the registry is the table's only owner: no section is between its wakes and their delivery)
            debug_assert!(!self.wake_queued(i), "a table grown with a wake on a chain");
            a.set_matched(i, self.matched(i));
        }
        a.rebuild_free();
        a
    }
}
