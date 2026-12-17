//! The VMO store's table of families (MLK3, OD315 (4), OD347; SCHED-SMP-SPEC 3.3 as amended 2026-12-06 (e)): where a family is found by the tag of a
//! VMO id, pinned, unpinned and queued for the background consumers, with no lock on any of it.
//!
//! * **The table.** A slot per family: the address of its cell, a generation and a link word for the pool of free slots. A tag is the slot's index
//!   (plus one) and its generation ([`Famtab::tag_of`]; the split between them is chosen when the table is made); a family's death moves the generation on, and the generation **wraps** (VID2, OD415): a slot is always reused, and after
//!   its last generation it shows its first again, so a tag can name a later family of the same slot. A tag is a place, not an identifier: a lookup of a
//!   stale tag may find and pin that later family, and that is correct, because every holder of a VMO holds its uid (`VmoRef`, VID1) and the caller's
//!   resolution then finds no VMO with that uid in the family (CNT1). The free slots are a [`SlotPool`]: a family's tag
//!   comes from the hart's own cache, refilled in batches, so a create takes no shared lock but once a batch.
//! * **A lookup** ([`Famtab::lookup`]) reads the slot inside an epoch read section ([`Epoch::read`]), checks that the cell found has the tag asked for,
//!   and **pins** it by a compare-and-swap on the cell's state word, which fails once the family is dead. The pin is what keeps the cell after the
//!   section ends; the section is what keeps the cell while the lookup reads it.
//! * **A cell's state word** is its pin count and a DEAD bit ([`Hdr`]). A family that goes ([`Famtab::remove_family`]) takes one more pin for its
//!   own end and sets DEAD, which no pin can follow; the last [`Famtab::release`] of a dead cell hands it to the epoch ([`Epoch::retire`]), which
//!   frees it only when no reader that could still hold its address is inside a read section. A pin is also what a queue's membership is.
//! * **The queues** ([`Queue`], [`Private`]): a family is queued at most once on each, by a flag in its header, with an intrusive push (a Treiber
//!   stack, many producers) and a consumer side that takes the whole stack at once under the consumer's own lock and serves it first in, first
//!   out. The pusher needs no lock; the consumers (the drain, the notices, the reclaim and swap sweeps) serialise on theirs.
//!
//! The model checks are `klock/tests/famtab_concurrency.rs` (loom and shuttle; negative controls `fault-famtab-free-early`, which frees a cell at its
//! last unpin instead of retiring it, and `fault-famtab-queue-no-flag`, which looks at the flag and sets it in two steps).

use crate::slotpool::{Links, PoolConfig, SlotPool, NIL};
use crate::Machine;
use alloc::boxed::Box;
use alloc::vec::Vec;
use kcore::fmap::NoMem;
use kcore::sync::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use kcore::vmofam::{max_families, tag_gen_max, MAX_INDEX_BITS};

/// The state word's dead bit: no pin can be taken once it is set.
pub const DEAD: u32 = 1 << 31;
/// The queues a family can be on (the kernel's: drain, notice, reclaim, swap).
pub const QUEUES: usize = 4;

/// The part of a family's cell this module keeps: its tag, its state word and its places on the queues. Put one in the cell and return it from
/// [`Fam::hdr`].
pub struct Hdr {
    tag: u32,
    /// The pin count in the low 31 bits and [`DEAD`].
    state: AtomicU32,
    queued: [AtomicBool; QUEUES],
    /// The cell after this one on each queue (an address, 0 for none).
    next: [AtomicUsize; QUEUES],
}

impl Hdr {
    /// A header for the family of `tag`, with `pins` pins held.
    pub fn new(tag: u32, pins: u32) -> Hdr {
        Hdr {
            tag,
            state: AtomicU32::new(pins),
            queued: [
                AtomicBool::new(false),
                AtomicBool::new(false),
                AtomicBool::new(false),
                AtomicBool::new(false),
            ],
            next: [
                AtomicUsize::new(0),
                AtomicUsize::new(0),
                AtomicUsize::new(0),
                AtomicUsize::new(0),
            ],
        }
    }

    /// The family's tag.
    pub fn tag(&self) -> u32 {
        self.tag
    }

    /// The pins held now.
    pub fn pins(&self) -> u32 {
        self.state.load(Ordering::Acquire) & !DEAD
    }

    /// Has the family gone?
    pub fn is_dead(&self) -> bool {
        self.state.load(Ordering::Acquire) & DEAD != 0
    }

    /// Is the family on queue `q`?
    pub fn queued(&self, q: usize) -> bool {
        self.queued
            .get(q)
            .is_some_and(|f| f.load(Ordering::Acquire))
    }

    /// Pin the cell unless its family has gone.
    pub fn try_pin(&self) -> bool {
        let mut s = self.state.load(Ordering::Relaxed);
        loop {
            if s & DEAD != 0 {
                return false;
            }
            match self.state.compare_exchange_weak(
                s,
                s.saturating_add(1),
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => return true,
                Err(now) => s = now,
            }
        }
    }

    /// One more pin for a caller that already holds one or holds the family's lock, so the family cannot have gone.
    pub fn pin_again(&self) {
        let was = self.state.fetch_add(1, Ordering::AcqRel);
        debug_assert!(was & DEAD == 0, "a pin taken on a dead family's cell");
    }

    /// Give a pin back; true when it was the last of a dead cell, which the caller must hand to the epoch.
    fn unpin(&self) -> bool {
        let was = self.state.fetch_sub(1, Ordering::AcqRel);
        debug_assert!(was & !DEAD != 0, "a pin given back that was not held");
        was == DEAD | 1
    }

    /// The family goes: one pin more for its own end (given back with [`Famtab::release`]), then DEAD.
    fn kill(&self) {
        self.state.fetch_add(1, Ordering::AcqRel);
        self.state.fetch_or(DEAD, Ordering::AcqRel);
    }
}

/// A cell the table holds.
pub trait Fam {
    /// The cell's header.
    fn hdr(&self) -> &Hdr;
}

/// The epoch the cells are retired through: read sections for lookups, retire for a dead cell's end.
pub trait Epoch {
    /// Run `f` inside an epoch read section (the kernel: interrupts off, a pin of the kernel's domain).
    fn read<R>(&self, f: impl FnOnce() -> R) -> R;
    /// The cell at `addr` is out of the table, dead and unpinned: free it once no reader that could hold its address is inside a read section.
    fn retire(&self, addr: usize);
    /// Free the cell at `addr` at once (no reader can hold it: the table's own end; the negative control's wrong choice).
    fn free_now(&self, addr: usize);
}

/// One family's slot.
struct Slot {
    /// The cell's address (0: no family), stored with `Release` after the cell is built, cleared when the family goes.
    cell: AtomicUsize,
    /// The generation the slot's next tag has (moved on when the family goes).
    gen: AtomicU32,
    /// The next free slot on the pool's list.
    link: AtomicU32,
}

/// The table.
pub struct Famtab<M: Machine> {
    /// The chunks of slots, by number: the address of a leaked boxed slice of `chunk` slots, 0 until made (never freed before the table).
    dir: Box<[AtomicUsize]>,
    chunk: usize,
    max_slots: usize,
    /// Bits of a tag that name the slot (`kcore::vmofam::index_bits_for`, chosen at boot from RAM: KLIM3); the rest are the generation.
    index_bits: u32,
    /// The generation slots made from now on start at (test builds: `ff=vmotag`).
    first_gen: AtomicU32,
    pool: SlotPool<M>,
    /// Families published and not yet removed.
    live: AtomicUsize,
}

impl<M: Machine> Links for Famtab<M> {
    fn next(&self, i: u32) -> u32 {
        self.slot(i).map_or(NIL, |s| s.link.load(Ordering::Relaxed))
    }

    fn set_next(&self, i: u32, next: u32) {
        if let Some(s) = self.slot(i) {
            s.link.store(next, Ordering::Relaxed);
        }
    }
}

impl<M: Machine> Famtab<M> {
    /// An empty table for `harts` harts (a cache of free slots each), with room for `chunks` chunks of `chunk` slots, at most `max_slots` slots in all
    /// (the kernel: the table's [`max_families`]), and tags of `index_bits` bits of slot (`kcore::vmofam::index_bits_for`).
    pub fn new(
        harts: usize,
        chunk: usize,
        chunks: usize,
        max_slots: usize,
        index_bits: u32,
    ) -> Famtab<M> {
        let index_bits = index_bits.clamp(kcore::vmofam::MIN_INDEX_BITS, MAX_INDEX_BITS);
        let mut dir = Vec::with_capacity(chunks);
        dir.resize_with(chunks, || AtomicUsize::new(0));
        Famtab {
            dir: dir.into_boxed_slice(),
            chunk: chunk.max(1),
            max_slots: max_slots.min(max_families(index_bits)),
            index_bits,
            first_gen: AtomicU32::new(0),
            pool: SlotPool::new(
                harts,
                PoolConfig {
                    chunk: chunk.max(1),
                    ..PoolConfig::KERNEL
                },
            ),
            live: AtomicUsize::new(0),
        }
    }

    /// The bits of a tag that name the slot.
    pub fn index_bits(&self) -> u32 {
        self.index_bits
    }

    /// The most families at once: the slots a tag's index can name, or fewer if the table was made for fewer.
    pub fn max_families(&self) -> usize {
        self.max_slots
    }

    /// The last generation of a slot: the one after it is the first (the generation wraps, VID2).
    pub fn gen_max(&self) -> u32 {
        tag_gen_max(self.index_bits)
    }

    /// The tag of slot `i` at generation `gen`.
    pub fn tag_of(&self, i: u32, gen: u32) -> u32 {
        kcore::vmofam::make_tag(self.index_bits, i, gen)
    }

    /// The slot a tag names (`None` for a tag with no index).
    pub fn index_of(&self, tag: u32) -> Option<u32> {
        kcore::vmofam::tag_slot(self.index_bits, tag)
    }

    /// A cache of free slots for each of `harts` harts (the table was made before the machine's hart count was known: boot, one hart, `&mut self`).
    pub fn size_for(&mut self, harts: usize) {
        self.pool.size_for(harts);
    }

    /// The harts the free slots have a cache for.
    pub fn harts(&self) -> usize {
        self.pool.harts()
    }

    /// Slots made from now on start at generation `gen` (at most the last one): a test build reaches the end of the generations in a few reuses.
    pub fn set_first_generation(&self, gen: u32) {
        self.first_gen
            .store(gen.min(self.gen_max()), Ordering::Relaxed);
    }

    /// **A model hook, never called by the kernel** (VID2): the next tag slot `i` hands out has generation `gen` (at most the last), so a model that would
    /// need 2^6 to 2^12 families to bring a tag round gives a later family of the slot an earlier one's tag at once. Call it only while no family is
    /// reserved or published in the slot.
    #[doc(hidden)]
    pub fn force_generation(&self, i: u32, gen: u32) {
        if let Some(s) = self.slot(i) {
            s.gen.store(gen.min(self.gen_max()), Ordering::Relaxed);
        }
    }

    /// Slot `i`, if its chunk is made.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: division and remainder by the nonzero chunk size
    fn slot(&self, i: u32) -> Option<&Slot> {
        let i = i as usize;
        let p = self.dir.get(i / self.chunk)?.load(Ordering::Acquire);
        if p == 0 {
            return None;
        }
        // SAFETY: `p` is the address of a leaked boxed slice of `chunk` slots made by `make_chunk` (published with `Release`, read here with `Acquire`, so
        // its slots are initialised), freed only by the table's drop (`&mut self`), so it outlives this borrow. `i % chunk` < chunk.
        Some(unsafe { &*(p as *const Slot).add(i % self.chunk) })
    }

    /// Make chunk `n` of slots (the pool's growth: under its growth lock, one at a time).
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: n < dir.len() (checked), the product bounded by max_slots
    fn make_chunk(&self, n: usize) -> Result<(), NoMem> {
        let at = self.dir.get(n).ok_or(NoMem)?;
        if (n + 1) * self.chunk > self.max_slots {
            return Err(NoMem);
        }
        let mut v: Vec<Slot> = Vec::new();
        v.try_reserve_exact(self.chunk).map_err(|_| NoMem)?;
        let gen = self.first_gen.load(Ordering::Relaxed);
        for _ in 0..self.chunk {
            v.push(Slot {
                cell: AtomicUsize::new(0),
                gen: AtomicU32::new(gen),
                link: AtomicU32::new(NIL),
            });
        }
        let p = Box::into_raw(v.into_boxed_slice()) as *mut Slot as usize;
        at.store(p, Ordering::Release);
        Ok(())
    }

    /// A slot for a new family: its index and the tag it has now. From the hart's cache of free slots (a refill takes the pool's list once a batch).
    /// `None` without room. Give it back with [`Famtab::abort`] or fill it with [`Famtab::publish`].
    pub fn reserve(&self) -> Option<(u32, u32)> {
        let i = self.pool.take(self, |n| self.make_chunk(n))?;
        let gen = self.slot(i)?.gen.load(Ordering::Relaxed);
        Some((i, self.tag_of(i, gen)))
    }

    /// A reserved slot that was never published goes back as it was.
    pub fn abort(&self, i: u32) {
        self.pool.give(self, i);
    }

    /// The family of the reserved slot `i` exists: its cell at `addr` is built (with its pin for the creator).
    pub fn publish(&self, i: u32, addr: usize) {
        if let Some(s) = self.slot(i) {
            s.cell.store(addr, Ordering::Release);
            self.live.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// The family of `tag`'s cell, pinned, or `None` when no family has that tag now. No lock: the slot is read inside an epoch read section, and the pin
    /// is what holds the cell after it.
    pub fn lookup<T: Fam, E: Epoch>(&self, ep: &E, tag: u32) -> Option<usize> {
        let i = self.index_of(tag)?;
        ep.read(|| {
            let a = self.slot(i)?.cell.load(Ordering::Acquire);
            if a == 0 {
                return None;
            }
            // SAFETY: `a` was published by `publish` and is freed only by the epoch, two epochs after the last pin of a dead family went; this read section
            // began before any such retire completes, so the cell is alive for the whole of it.
            let c = unsafe { &*(a as *const T) };
            (c.hdr().tag() == tag && c.hdr().try_pin()).then_some(a)
        })
    }

    /// Give a pin on the cell at `addr` back; the last pin of a dead cell hands it to the epoch.
    pub fn release<T: Fam, E: Epoch>(&self, ep: &E, addr: usize) {
        // SAFETY: the caller holds a pin on the cell, so it is alive.
        let c = unsafe { &*(addr as *const T) };
        if c.hdr().unpin() {
            // (the negative control: a cell freed here, as if no reader could hold its address, though a lookup may be reading its state word)
            if cfg!(feature = "fault-famtab-free-early") {
                ep.free_now(addr);
            } else {
                ep.retire(addr);
            }
        }
    }

    /// The family of `c` has gone (it is empty, and its section holds its lock): no lookup finds it from now on, its slot goes back to the pool with the next
    /// generation (the first one after the last: the tag wraps, and a later family may have this one's tag; a lookup of the old tag then finds *that*
    /// family, which the caller's uid check turns into "gone", VID2), and the cell takes one more pin, for the caller to give back with [`Famtab::release`] when it has let the family's lock go.
    pub fn remove_family<T: Fam>(&self, c: &T) {
        c.hdr().kill();
        let Some(i) = self.index_of(c.hdr().tag()) else {
            return;
        };
        let Some(s) = self.slot(i) else {
            return;
        };
        s.cell.store(0, Ordering::Release);
        self.live.fetch_sub(1, Ordering::Relaxed);
        let gen = s.gen.load(Ordering::Relaxed);
        s.gen.store(
            if gen >= self.gen_max() {
                0
            } else {
                gen.saturating_add(1)
            },
            Ordering::Relaxed,
        );
        self.pool.give(self, i);
    }

    /// Chunks of slots made.
    pub fn chunks(&self) -> usize {
        self.pool.chunks()
    }

    /// Families alive.
    pub fn live(&self) -> usize {
        self.live.load(Ordering::Relaxed)
    }

    /// For each family in turn, pinned for the length of `f` (a family made or gone meanwhile may be missed or seen once, never twice).
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: chunks * chunk is at most max_slots
    pub fn each<T: Fam, E: Epoch>(&self, ep: &E, mut f: impl FnMut(usize)) {
        for i in 0..self.chunks().saturating_mul(self.chunk) {
            let Some(s) = self.slot(i as u32) else {
                continue;
            };
            let pinned = ep.read(|| {
                let a = s.cell.load(Ordering::Acquire);
                if a == 0 {
                    return None;
                }
                // SAFETY: as in `lookup`.
                let c = unsafe { &*(a as *const T) };
                c.hdr().try_pin().then_some(a)
            });
            if let Some(a) = pinned {
                f(a);
                self.release::<T, E>(ep, a);
            }
        }
    }

    /// For each family in turn, **with no pin and no read section**: the caller knows no family is made or goes meanwhile (the frame ledger's audit,
    /// which has stopped every other hart).
    ///
    /// # Safety
    /// No other hart or thread removes a family while this runs.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: chunks * chunk is at most max_slots
    pub unsafe fn each_still<T: Fam>(&self, mut f: impl FnMut(&T)) {
        for i in 0..self.chunks().saturating_mul(self.chunk) {
            let Some(s) = self.slot(i as u32) else {
                continue;
            };
            let a = s.cell.load(Ordering::Acquire);
            if a != 0 {
                // SAFETY: the caller's promise: the family is not removed, so its cell is alive.
                f(unsafe { &*(a as *const T) });
            }
        }
    }

    /// Slots made (the model checks' bound).
    pub fn slots_made(&self) -> usize {
        self.chunks().saturating_mul(self.chunk)
    }
}

impl<M: Machine> Drop for Famtab<M> {
    fn drop(&mut self) {
        for w in self.dir.iter() {
            let p = w.load(Ordering::Acquire);
            if p != 0 {
                // SAFETY: made by `make_chunk` as a leaked boxed slice of `chunk` slots, freed here once, with no borrow left (`&mut self`).
                drop(unsafe {
                    Box::from_raw(core::ptr::slice_from_raw_parts_mut(
                        p as *mut Slot,
                        self.chunk,
                    ))
                });
            }
        }
    }
}

/// A queue's producer side: a stack of cells, pushed lock-free.
pub struct Queue {
    head: AtomicUsize,
}

impl Default for Queue {
    fn default() -> Self {
        Queue::new()
    }
}

impl Queue {
    /// An empty queue.
    #[cfg(not(any(loom, shuttle)))]
    pub const fn new() -> Queue {
        Queue {
            head: AtomicUsize::new(0),
        }
    }

    /// An empty queue (the model checkers' atomics are not `const`).
    #[cfg(any(loom, shuttle))]
    pub fn new() -> Queue {
        Queue {
            head: AtomicUsize::new(0),
        }
    }

    /// Is nothing pushed and not yet taken by a consumer? Ordered with the pushes (`SeqCst`), so a consumer that clears a hint and then looks does not
    /// miss a push whose own hint it then overwrote.
    pub fn is_empty(&self) -> bool {
        self.head.load(Ordering::SeqCst) == 0
    }

    /// [`Queue::push`], and when it queued the family the queue's hint is raised (`SeqCst`, after the push: a consumer that lowers it and then looks at the queue,
    /// [`lower_and_look`], finds the family or leaves the hint up).
    pub fn push_hinted<T: Fam>(&self, c: &T, q: usize, hint: &AtomicBool) -> bool {
        let pushed = self.push(c, q);
        if pushed {
            let _ = hint.swap(true, Ordering::SeqCst);
        }
        pushed
    }

    /// Queue `c` as queue number `q` unless it is on it already (its flag): true when this call pushed it. The queue's membership is a pin on the cell,
    /// handed to the consumer that pops it. The caller holds a pin on `c` or the family's lock, so the family cannot have gone.
    pub fn push<T: Fam>(&self, c: &T, q: usize) -> bool {
        let h = c.hdr();
        let (Some(flag), Some(next)) = (h.queued.get(q), h.next.get(q)) else {
            return false;
        };
        // (the negative control: the flag looked at and set in two steps, so two pushers can both see it down and queue the family twice)
        if cfg!(feature = "fault-famtab-queue-no-flag") {
            if flag.load(Ordering::Acquire) {
                return false;
            }
            flag.store(true, Ordering::Release);
        } else if flag.swap(true, Ordering::AcqRel) {
            return false;
        }
        h.pin_again();
        let a = c as *const T as usize;
        let mut head = self.head.load(Ordering::Relaxed);
        loop {
            next.store(head, Ordering::Relaxed);
            match self
                .head
                .compare_exchange_weak(head, a, Ordering::SeqCst, Ordering::Relaxed)
            {
                Ok(_) => return true,
                Err(now) => head = now,
            }
        }
    }
}

/// (The hint's changes are read-modify-writes: they are then ordered with each other on the hint in the model checkers, whose plain `SeqCst` stores are not.)
///
/// A consumer that found its queue empty: the hint is lowered and then the queue looked at again, so a family pushed meanwhile (its push, then its raising of the
/// hint, are both after the look, or the look sees the push) is not left with the hint down. (The negative control `fault-famtab-hint-order` looks first and lowers
/// after, which loses a push that lands between.)
pub fn lower_and_look(hint: &AtomicBool, q: &Queue) {
    if cfg!(feature = "fault-famtab-hint-order") {
        if q.is_empty() {
            let _ = hint.swap(false, Ordering::SeqCst);
        }
        return;
    }
    let _ = hint.swap(false, Ordering::SeqCst);
    if !q.is_empty() {
        let _ = hint.swap(true, Ordering::SeqCst);
    }
}

/// `places` places of families that went while queued (their cells are dead and wait on a queue): counted, then the hint raised, so the consumer that lowers the
/// hint and then reads the count ([`idle_look`]) sees them or leaves the hint up.
pub fn note_dead(dead: &AtomicUsize, places: usize, hint: &AtomicBool) {
    dead.fetch_add(places, Ordering::SeqCst);
    let _ = hint.swap(true, Ordering::SeqCst);
}

/// A consumer with nothing to serve on queue `q`: [`lower_and_look`] at it, and the count of dead places it may then deal with (what [`note_dead`] counted and
/// no scrub has taken off). A count seen here is the consumer's to act on; a death after the read raises the hint again.
pub fn idle_look(hint: &AtomicBool, q: &Queue, dead: &AtomicUsize) -> usize {
    if cfg!(feature = "fault-famtab-hint-order") {
        let d = dead.load(Ordering::SeqCst);
        lower_and_look(hint, q);
        return d;
    }
    lower_and_look(hint, q);
    dead.load(Ordering::SeqCst)
}

/// A queue's consumer side: the cells taken off the stack and not yet served, first in, first out. Kept under the consumers' own lock.
pub struct Private {
    head: usize,
    tail: usize,
    len: usize,
}

impl Default for Private {
    fn default() -> Self {
        Private::new()
    }
}

impl Private {
    /// Nothing taken.
    pub const fn new() -> Private {
        Private {
            head: 0,
            tail: 0,
            len: 0,
        }
    }

    /// Is nothing taken and not yet served?
    pub fn is_empty(&self) -> bool {
        self.head == 0
    }

    /// How many cells are taken and not yet served.
    pub fn len(&self) -> usize {
        self.len
    }

    /// Take the whole stack of `src` now, behind what was taken before, without serving any cell. Work in the cells newly pushed only.
    ///
    /// # Safety
    /// Every cell on `src` was pushed as queue `q` of a `T`.
    pub unsafe fn take_all<T: Fam>(&mut self, src: &Queue, q: usize) {
        let mut n = src.head.swap(0, Ordering::SeqCst);
        let mut rev = 0usize;
        let mut last = 0usize;
        let mut count = 0usize;
        // (bounded: a chain longer than the most families is a cycle, which only a family queued twice makes)
        while n != 0 && count <= max_families(MAX_INDEX_BITS) {
            // SAFETY: the caller's promise; the cell holds a pin for its place on the queue.
            let c = unsafe { &*(n as *const T) };
            let Some(next) = c.hdr().next.get(q) else {
                break;
            };
            let nx = next.load(Ordering::Relaxed);
            next.store(rev, Ordering::Relaxed);
            if rev == 0 {
                last = n;
            }
            rev = n;
            n = nx;
            count = count.saturating_add(1);
        }
        if rev == 0 {
            return;
        }
        if self.head == 0 {
            self.head = rev;
        } else {
            self.link_after_tail::<T>(q, rev);
        }
        self.tail = last;
        self.len = self.len.saturating_add(count);
    }

    /// Link `val` after the tail cell.
    fn link_after_tail<T: Fam>(&self, q: usize, val: usize) {
        if self.tail == 0 {
            return;
        }
        // SAFETY: the tail is a cell of this list, which holds a pin for its place (the callers' promise).
        let c = unsafe { &*(self.tail as *const T) };
        if let Some(next) = c.hdr().next.get(q) {
            next.store(val, Ordering::Relaxed);
        }
    }

    /// Look at up to `budget` cells from the front of the list: a dead one is taken out and its place (a pin) handed to `give`, a live one goes to the back
    /// (its flag is not touched, so a family that dies right after still finds itself queued). Never more than the list's length, so a full turn visits each
    /// cell once; the order is the same after a full turn. Returns the cells looked at.
    ///
    /// # Safety
    /// Every cell here was pushed as queue `q` of a `T`.
    pub unsafe fn rotate_dead<T: Fam>(
        &mut self,
        q: usize,
        budget: usize,
        mut give: impl FnMut(usize),
    ) -> usize {
        let todo = budget.min(self.len);
        let mut seen = 0usize;
        while seen < todo && self.head != 0 {
            seen = seen.saturating_add(1);
            let a = self.head;
            // SAFETY: the caller's promise.
            let c = unsafe { &*(a as *const T) };
            let Some(next) = c.hdr().next.get(q) else {
                break;
            };
            self.head = next.load(Ordering::Relaxed);
            next.store(0, Ordering::Relaxed);
            if self.head == 0 {
                self.tail = 0;
            }
            self.len = self.len.saturating_sub(1);
            if c.hdr().is_dead() {
                give(a);
            } else {
                // (to the back)
                if self.head == 0 {
                    self.head = a;
                } else {
                    self.link_after_tail::<T>(q, a);
                }
                self.tail = a;
                self.len = self.len.saturating_add(1);
            }
        }
        seen
    }

    /// The next cell of queue `q`: from what was taken before, else the whole stack taken at once and turned round. The cell's flag is cleared (it may
    /// be queued again at once) and the queue's pin is the caller's to give back.
    ///
    /// # Safety
    /// Every cell on `src` was pushed as queue `q` of a `T`.
    pub unsafe fn pop<T: Fam>(&mut self, src: &Queue, q: usize) -> Option<usize> {
        if self.head == 0 {
            // SAFETY: the caller's promise.
            unsafe { self.take_all::<T>(src, q) };
        }
        let a = self.head;
        if a == 0 {
            return None;
        }
        // SAFETY: as above.
        let c = unsafe { &*(a as *const T) };
        let next = c.hdr().next.get(q)?;
        self.head = next.load(Ordering::Relaxed);
        if self.head == 0 {
            self.tail = 0;
        }
        self.len = self.len.saturating_sub(1);
        next.store(0, Ordering::Relaxed);
        // (a read-modify-write, like the pusher's swap, so that the two are ordered on the flag, which a plain store is not in the model checkers)
        c.hdr().queued.get(q)?.swap(false, Ordering::AcqRel);
        Some(a)
    }
}

#[cfg(all(test, not(any(loom, shuttle))))]
mod tests {
    use super::*;

    struct C(Hdr);
    impl Fam for C {
        fn hdr(&self) -> &Hdr {
            &self.0
        }
    }

    /// The sweep of dead places (MLK3 follow-up): a budget bounds each call, a full turn visits each cell once, the dead are taken out, the live keep their
    /// order and their flags, and the length and the tail stay right (a push after a sweep lands behind the live ones).
    #[test]
    fn a_sweep_in_steps_takes_out_the_dead_and_keeps_the_order() {
        let cells: Vec<Box<C>> = (1..=300u32).map(|t| Box::new(C(Hdr::new(t, 1)))).collect();
        let q = Queue::new();
        for c in &cells {
            assert!(q.push(&**c, 0));
        }
        for c in cells.iter().skip(1).step_by(2) {
            c.hdr().kill();
        }
        let mut p = Private::new();
        // SAFETY: every cell was pushed as queue 0 of a `C`.
        unsafe { p.take_all::<C>(&q, 0) };
        assert_eq!(p.len(), 300);
        let (mut left, mut given, mut calls) = (p.len(), 0usize, 0);
        while left > 0 {
            // SAFETY: as above.
            let n = unsafe { p.rotate_dead::<C>(0, 100, |_| given += 1) };
            assert!(n <= 100 && n > 0);
            left -= n;
            calls += 1;
        }
        assert_eq!((calls, given, p.len()), (3, 150, 150));
        // a push after the sweep goes behind the live ones
        let extra = Box::new(C(Hdr::new(999, 1)));
        assert!(q.push(&*extra, 0));
        let mut order = Vec::new();
        // SAFETY: as above.
        while let Some(a) = unsafe { p.pop::<C>(&q, 0) } {
            // SAFETY: the address of a cell above, alive.
            order.push(unsafe { &*(a as *const C) }.0.tag());
        }
        let want: Vec<u32> = (1..=300u32).step_by(2).chain([999]).collect();
        assert_eq!(order, want);
    }
}
