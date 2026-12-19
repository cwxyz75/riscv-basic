//! The kernel's store of object-registry slots (OSP4, OD276; SCHED-SMP-SPEC amendment of 2026-12-04 (b)): [`SpinCells`], the
//! [`kcore::object::SlotCells`] the kernel's `Kobjs` is built on.
//!
//! **Cells.** Slot `i` is a cell of its own: the slot (`kcore::object::Slot`: the object, its count, its stored signal word, its observers) behind a
//! [`Spin`] of class [`Class::Obj`] whose instance is `i`, what the object keeps under its second lock (`Object::Q`) behind a [`Spin`] of class
//! [`Class::Portq`], words read with no lock: the published generation of a live slot, and the sweep's mark, the in-flight collector's words
//! (`kcore::object::Aux`, OSP6), and the link of the shared free list ([`crate::slotpool::Links`], read and written under the list's lock).
//!
//! **Layout.** Cells are made in blocks of [`BLOCK`] and **never move** once made: a `&Cell` found by any hart stays good for as long as the store
//! lives. A block's address is published into a middle array of [`MID`] block addresses with a `Release` store, and a middle array's into the top array
//! (made with the store, sized at boot from the objects backstop: [`top_words_for`]; [`TOP`] by default) the same way; a reader finds them with `Acquire` loads. `BLOCK * MID` slots to a word of it: 2^26 at [`TOP`], and more (up to the 2^32 a slot index holds)
//! where the objects backstop passes that. A block is one chunk of the pool of free slots ([`crate::slotpool::SlotPool`], OSP5): it is made by a take that finds
//! its hart's cache and the shared list empty, under the growth lock ([`Class::SlotGrow`], once per block), so one writer at a time; blocks are freed
//! only when the store is dropped (the kernel's store lives for ever).
//!
//! **Free slots** (OSP5). [`SlotCells::take_free`] takes from the calling hart's cache (refilled a batch at a time from the shared list, under
//! [`Class::SlotList`]), [`SlotCells::give_free`] gives back to it, and [`SlotCells::retire_free`] retires a slot whose object was just destroyed
//! through the kernel's epoch domain ([`crate::kdomain::retire_slot`]): the slot reaches `give_free` on the hart that reclaims it two epochs later
//! (`kdomain`'s slot sink), or at once when no domain or no sink is installed (the host's worlds, one thread of control).
//!
//! **Takes.** With the machine's hooks installed (the kernel) a take spins for the lock as every [`Spin`] does. On the host with no hooks (one thread of
//! control: the tests' worlds) a take is a `try_lock`, and a lock found held is a second take by the same caller, which panics at once instead of
//! spinning for ever.
//!
//! **Order.** The slot locks are class `Obj`: at most two at once, the lower index first ([`SlotCells::with2`]). The kernel builds the store over its checked
//! machine, so every take is in the order checker's record: a slot is never taken under a lock that comes after `Obj` (OSP4 part 2).

use crate::slotpool::{Links, PoolConfig, SlotPool, NIL};
use crate::{aslock::hooks_installed, Class, Guard, Machine, Spin};
use alloc::boxed::Box;
use alloc::vec::Vec;
use core::marker::PhantomData;
use kcore::object::{Aux, Object, QCell, Slot, SlotCells};
use kcore::sync::{AtomicU32, AtomicU64, AtomicUsize, Ordering};

/// Cells per block.
pub const BLOCK: usize = 64;
/// Block addresses per middle array.
pub const MID: usize = 1024;
/// The middle arrays a top array has by default (the host's worlds, [`SpinCells::with_harts`]): 2^26 slots.
pub const TOP: usize = 1024;

/// Slots a hart can hold that the registry's live count does not see (KLIM3 review): its cache of free slots (32) and the destroyed slots waiting in its epoch
/// bag (4096), rounded up. [`SpinCells::with_capacity`] adds this for every hart to the objects it is made for.
pub const HART_SLACK: usize = 8192;

/// The words of a top array that holds `objects` live objects and the slots the harts' caches of free slots hold besides (KLIM3, OD407 (3)): one word for
/// every `BLOCK * MID` objects, rounded up, and one more for the caches, so a store made for the objects backstop never refuses a block before the registry's
/// own cap does. The kernel's is made at boot from RAM (`Backstops::objects`, RAM / 4096): one word of 8 bytes up to 256 MiB.
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: BLOCK * MID is a nonzero constant; the quotient plus one cannot overflow
pub const fn top_words_for(objects: usize) -> usize {
    objects.div_ceil(BLOCK * MID) + 1
}

/// One slot's cell (see the module comment).
struct Cell<T: Object, M: Machine> {
    /// The published state: generation and live bit in one word (`kcore::object::pub_word`).
    word: AtomicU64,
    mark: AtomicU64,
    /// The in-flight collector's words (OSP6, OD324: the count of references in queued messages, the collector's links and its trial count).
    aux: Aux,
    /// The next slot on the shared free list ([`Links`]; [`NIL`] for none).
    link: AtomicU32,
    slot: Spin<Slot<T>, M>,
    q: Spin<QCell<T::Q>, M>,
}

/// The store (see the module comment).
pub struct SpinCells<T: Object, M: Machine> {
    /// Addresses of the middle arrays (0: not made), as many as the store was sized for (KLIM3); boxed, so that the store is small wherever it is built (KT13).
    top: Box<[AtomicUsize]>,
    /// The free slots: per-hart caches, the shared list, the growth (its chunks are the blocks: the next block made is number `pool.chunks()`).
    pool: SlotPool<M>,
    /// The store owns its cells (for `Send`, `Sync` and drop: the blocks are reached through addresses).
    _cells: PhantomData<Box<[Cell<T, M>]>>,
}

impl<T: Object, M: Machine> Default for SpinCells<T, M> {
    fn default() -> Self {
        Self::new()
    }
}

/// The shared free list's links, in the cells (read and written only under the list's lock, or by the grower of a block before it is on the list).
impl<T: Object, M: Machine> Links for SpinCells<T, M> {
    fn next(&self, i: u32) -> u32 {
        self.cell(i).map_or(NIL, |c| c.link.load(Ordering::Relaxed))
    }

    fn set_next(&self, i: u32, next: u32) {
        if let Some(c) = self.cell(i) {
            c.link.store(next, Ordering::Relaxed);
        }
    }
}

/// Take `lock`: a plain take with the machine's hooks installed; on the host without them a `try_lock`, and a panic if the lock is held (a second
/// take by the one thread of control).
///
/// This keys on whether the hooks are installed (`aslock::hooks_installed`, a process-wide flag), not on `M`: every `Machine` the kernel uses installs
/// them at boot, and a host world without them is one thread of control. A host test that drives one store from several real threads must install
/// the hooks first (as the kernel does), or a contended take would be reported as a second take. The tests that need several threads use `StdCells`.
#[track_caller]
fn take<X, M: Machine>(lock: &Spin<X, M>) -> Guard<'_, X, M> {
    if hooks_installed() {
        return lock.lock();
    }
    // (the host's order oracle: no slot under a class after it, `kcore::order`)
    kcore::order::check_slot();
    // (under shuttle the threads are real, interleaved at every atomic: a take that finds the lock held yields until its holder lets go, as a spin does on the machine)
    #[cfg(shuttle)]
    loop {
        if let Some(g) = lock.try_lock() {
            return g;
        }
        kcore::sync::spin_loop(); // (shuttle's: a yield)
    }
    #[cfg(not(shuttle))]
    match lock.try_lock() {
        Some(g) => g,
        #[allow(clippy::panic)]
        // INVARIANT: host only (no hooks: one thread of control); a held slot lock is a second take of it, the bug this reports
        None => panic!("a slot lock taken twice (OSP4: a closure reached its own object again)"),
    }
}

impl<T: Object, M: Machine> SpinCells<T, M> {
    /// The bytes of one slot's cell (its object, its count and observers, its second lock's state, its words): what one object holds of a chunk, which
    /// the object's charge covers (`kcore::ipc::OBJECT_BYTES`, checked by `tests/objcells.rs`).
    pub const fn cell_bytes() -> usize {
        core::mem::size_of::<Cell<T, M>>()
    }

    /// An empty store for one hart (the host's worlds): [`SpinCells::with_harts`].
    pub fn new() -> SpinCells<T, M> {
        Self::with_harts(1)
    }

    /// An empty store whose pool has a cache of free slots for each of `harts` harts and a top array of [`TOP`] words (2^26 slots: the host's worlds);
    /// allocates the top array and the caches, and no cell.
    pub fn with_harts(harts: usize) -> SpinCells<T, M> {
        Self::with_top(harts, TOP)
    }

    /// An empty store for `harts` harts that can hold `objects` live objects (the kernel: the objects backstop, KLIM3): its top array has
    /// [`top_words_for`] words.
    pub fn with_capacity(harts: usize, objects: usize) -> SpinCells<T, M> {
        Self::with_top(
            harts,
            top_words_for(objects.saturating_add(harts.saturating_mul(HART_SLACK))),
        )
    }

    /// An empty store with a top array of `words` words (`BLOCK * MID` slots each, at most as many as a 32-bit slot index can name).
    fn with_top(harts: usize, words: usize) -> SpinCells<T, M> {
        // (one block short of 2^32 slots: the index `u32::MAX` is the pool's NIL)
        let words = words.clamp(1, (1usize << 32) / (BLOCK * MID) - 1);
        let mut top = Vec::with_capacity(words);
        for _ in 0..words {
            top.push(AtomicUsize::new(0));
        }
        SpinCells {
            top: top.into_boxed_slice(),
            pool: SlotPool::new(
                harts,
                PoolConfig {
                    chunk: BLOCK,
                    ..PoolConfig::KERNEL
                },
            ),
            _cells: PhantomData,
        }
    }

    /// The most slots the store can ever hold: its top array's words, each of `MID` blocks of `BLOCK` cells (KLIM3: sized when the store was made).
    pub fn capacity(&self) -> usize {
        self.top.len().saturating_mul(MID).saturating_mul(BLOCK)
    }

    /// The middle array `m`'s word `w`.
    fn mid_word(&self, m: usize, w: usize) -> Option<&AtomicUsize> {
        if m == 0 || w >= MID {
            return None;
        }
        // SAFETY: `m` is the address of a leaked block of MID words made by `make_block` and freed only by the store's drop, after every borrow of the
        // store has ended; the reference is tied to this borrow of `self`. `w` < MID.
        Some(unsafe { &*(m as *const AtomicUsize).add(w) })
    }

    /// Slot `i`'s cell, if its block is made.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: divisions and remainders by nonzero constants
    fn cell(&self, i: u32) -> Option<&Cell<T, M>> {
        let i = i as usize;
        let (b, within) = (i / BLOCK, i % BLOCK);
        let m = self.top.get(b / MID)?.load(Ordering::Acquire);
        let p = self.mid_word(m, b % MID)?.load(Ordering::Acquire);
        if p == 0 {
            return None;
        }
        // SAFETY: `p` is the address of a leaked block of BLOCK cells made by `make_block` (published with `Release`, read here with `Acquire`, so its
        // cells are initialised), freed only by the store's drop (`&mut self`), so it outlives this borrow of `self`. `within` < BLOCK.
        Some(unsafe { &*(p as *const Cell<T, M>).add(within) })
    }

    /// Make block number `n` (cells `n * BLOCK` up), and its middle array if it is the first of one. The pool's growth (under its growth lock: one
    /// writer at a time).
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: n < top.len() * MID (checked first), so the products fit and the indices are in range
    fn make_block(&self, n: usize) -> Result<(), kcore::fmap::NoMem> {
        if n >= self.top.len().saturating_mul(MID) {
            return Err(kcore::fmap::NoMem);
        }
        let (mi, w) = (n / MID, n % MID);
        let top = self.top.get(mi).ok_or(kcore::fmap::NoMem)?;
        let mut m = top.load(Ordering::Acquire);
        if m == 0 {
            let mut v: Vec<AtomicUsize> = Vec::new();
            v.try_reserve_exact(MID).map_err(|_| kcore::fmap::NoMem)?;
            for _ in 0..MID {
                v.push(AtomicUsize::new(0));
            }
            m = Box::into_raw(v.into_boxed_slice()) as *mut AtomicUsize as usize;
            top.store(m, Ordering::Release);
        }
        let mut v: Vec<Cell<T, M>> = Vec::new();
        v.try_reserve_exact(BLOCK).map_err(|_| kcore::fmap::NoMem)?;
        for k in 0..BLOCK {
            let index = (n * BLOCK + k) as u32;
            v.push(Cell {
                word: AtomicU64::new(kcore::object::pub_word(0, false)),
                mark: AtomicU64::new(0),
                aux: Aux::new(),
                link: AtomicU32::new(NIL),
                slot: Spin::new(Class::Obj, index, Slot::vacant()),
                q: Spin::new(Class::Portq, index, QCell::default()),
            });
        }
        let p = Box::into_raw(v.into_boxed_slice()) as *mut Cell<T, M> as usize;
        if let Some(word) = self.mid_word(m, w) {
            word.store(p, Ordering::Release);
        }
        Ok(())
    }
}

impl<T: Object, M: Machine> Drop for SpinCells<T, M> {
    fn drop(&mut self) {
        for t in self.top.iter() {
            let m = t.swap(0, Ordering::AcqRel);
            if m == 0 {
                continue;
            }
            for w in 0..MID {
                let p = self
                    .mid_word(m, w)
                    .map_or(0, |a| a.swap(0, Ordering::AcqRel));
                if p != 0 {
                    // SAFETY: `p` came from `Box::into_raw` of a boxed slice of BLOCK cells in `make_block`, and was taken out of the directory just above;
                    // `&mut self` means no reference to any cell is alive. It is rebuilt and dropped once.
                    drop(unsafe {
                        Box::from_raw(core::ptr::slice_from_raw_parts_mut(
                            p as *mut Cell<T, M>,
                            BLOCK,
                        ))
                    });
                }
            }
            // SAFETY: `m` came from `Box::into_raw` of a boxed slice of MID words in `make_block`, taken out of the top array just above; nothing refers to it.
            drop(unsafe {
                Box::from_raw(core::ptr::slice_from_raw_parts_mut(
                    m as *mut AtomicUsize,
                    MID,
                ))
            });
        }
    }
}

// SAFETY: the store is its cells (owned, reached through addresses it alone frees); a cell is atomics and two `Spin`s, which are `Send` and `Sync` when
// what they hold is `Send` (`Object: Send`, `Object::Q: Send`). A `Machine` is a type with no values.
unsafe impl<T: Object, M: Machine> Send for SpinCells<T, M> {}
// SAFETY: as for `Send`: every shared access to a cell is an atomic or goes through its lock.
unsafe impl<T: Object, M: Machine> Sync for SpinCells<T, M> {}

impl<T: Object, M: Machine + 'static> SlotCells<T> for SpinCells<T, M> {
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: chunks <= top.len() * MID, so the product is at most 2^32
    fn len(&self) -> usize {
        self.pool.chunks() * BLOCK
    }

    fn take_free(&self) -> Option<u32> {
        self.pool.take(self, |n| self.make_block(n))
    }

    fn give_free(&self, i: u32) {
        self.pool.give(self, i);
    }

    fn retire_free(&self, i: u32) {
        self.pool.retire(self, i, crate::kdomain::retire_slot);
    }

    fn chunks(&self) -> usize {
        self.pool.chunks()
    }

    fn published(&self, i: u32) -> Option<u64> {
        if i as usize >= self.len() {
            return None;
        }
        // (one word, generation and live bit together: a reader never pairs one state's liveness with another's generation)
        kcore::object::pub_gen(self.cell(i)?.word.load(Ordering::Acquire))
    }

    fn publish(&self, i: u32, gen: u64, live: bool) {
        if let Some(c) = self.cell(i) {
            c.word
                .store(kcore::object::pub_word(gen, live), Ordering::Release);
        }
    }

    fn mark(&self, i: u32) -> u64 {
        self.cell(i).map_or(0, |c| c.mark.load(Ordering::Acquire))
    }

    fn swap_mark(&self, i: u32, m: u64) -> u64 {
        self.cell(i).map_or(0, |c| c.mark.swap(m, Ordering::AcqRel))
    }

    fn cas_mark(&self, i: u32, cur: u64, new: u64) -> bool {
        self.cell(i).is_some_and(|c| {
            c.mark
                .compare_exchange(cur, new, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
        })
    }

    fn aux(&self, i: u32, f: &mut dyn FnMut(&Aux)) {
        if let Some(c) = self.cell(i) {
            f(&c.aux);
        }
    }

    fn with(&self, i: u32, f: &mut dyn FnMut(&mut Slot<T>)) {
        if i as usize >= self.len() {
            return;
        }
        if let Some(c) = self.cell(i) {
            let mut g = take(&c.slot);
            f(&mut g);
        }
    }

    #[allow(clippy::panic)] // INVARIANT: a pair not in ascending order is a caller's bug (a deadlock against another hart's pair), refused in every build
    fn with2(&self, lo: u32, hi: u32, f: &mut dyn FnMut(&mut Slot<T>, &mut Slot<T>)) {
        if lo >= hi {
            panic!("two slots are taken in ascending order ({lo} then {hi})");
        }
        if hi as usize >= self.len() {
            return;
        }
        if let (Some(a), Some(b)) = (self.cell(lo), self.cell(hi)) {
            let mut ga = take(&a.slot);
            let mut gb = take(&b.slot);
            f(&mut ga, &mut gb);
        }
    }

    fn with_qcell(&self, i: u32, f: &mut dyn FnMut(&mut QCell<T::Q>)) {
        if i as usize >= self.len() {
            return;
        }
        if let Some(c) = self.cell(i) {
            let mut g = take(&c.q);
            f(&mut g);
        }
    }
}
