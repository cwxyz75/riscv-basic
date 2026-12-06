//! The kernel's store of object-registry slots (OSP4, OD276; SCHED-SMP-SPEC amendment of 2026-12-04 (b)): [`SpinCells`], the
//! [`kcore::object::SlotCells`] the kernel's `Kobjs` is built on.
//!
//! **Cells.** Slot `i` is a cell of its own: the slot (`kcore::object::Slot`: the object, its count, its stored signal word, its observers) behind a
//! [`Spin`] of class [`Class::Obj`] whose instance is `i`, what the object keeps under its second lock (`Object::Q`) behind a [`Spin`] of class
//! [`Class::Portq`], and two words read with no lock: the published generation of a live slot, and the sweep's mark.
//!
//! **Layout.** Cells are made in blocks of [`BLOCK`] and **never move** once made: a `&Cell` found by any hart stays good for as long as the store
//! lives. A block's address is published into a middle array of [`MID`] block addresses with a `Release` store, and a middle array's into the top array
//! (made with the store, [`TOP`] of them) the same way; a reader finds them with `Acquire` loads. `BLOCK * MID * TOP` is 2^26 slots, past any
//! registry the kernel can hold. Blocks are made by [`SlotCells::reserve`] (and, if it was not asked enough, by `push`), by the registry's owner, one
//! writer at a time; they are freed only when the store is dropped (the kernel's store lives for ever).
//!
//! **Takes.** With the machine's hooks installed (the kernel) a take spins for the lock as every [`Spin`] does. On the host with no hooks (one thread of
//! control: the tests' worlds) a take is a `try_lock`, and a lock found held is a second take by the same caller, which panics at once instead of
//! spinning for ever.
//!
//! **Order.** The slot locks are class `Obj`: at most two at once, the lower index first ([`SlotCells::with2`]). The machine given decides whether the
//! order checker sees them: OSP4's first phase builds the kernel's store over [`Unordered`], because callers still reach the registry from under locks
//! that come after `Obj` (`JOBS`, `PROCS`, a timer queue) while `OBJ0` serialises them all; the later phases move those callers and give the store the
//! checked machine.

use crate::{aslock::hooks_installed, Class, Guard, Machine, Spin};
use alloc::boxed::Box;
use alloc::vec::Vec;
use core::marker::PhantomData;
use kcore::object::{Object, QCell, Slot, SlotCells};
use kcore::sync::{AtomicU64, AtomicUsize, Ordering};

/// Cells per block.
pub const BLOCK: usize = 64;
/// Block addresses per middle array.
pub const MID: usize = 1024;
/// Middle arrays in the top array.
pub const TOP: usize = 1024;

/// One slot's cell (see the module comment).
struct Cell<T: Object, M: Machine> {
    /// The published state: generation and live bit in one word (`kcore::object::pub_word`).
    word: AtomicU64,
    mark: AtomicU64,
    slot: Spin<Slot<T>, M>,
    q: Spin<QCell<T::Q>, M>,
}

/// A [`Machine`] that is `M` in everything but the order checker: its takes are not noted (see the module comment, **Order**). The take statistics
/// (`counted`) still are.
pub struct Unordered<M: Machine>(PhantomData<fn() -> M>);

impl<M: Machine> Machine for Unordered<M> {
    fn irq_save() -> bool {
        M::irq_save()
    }
    fn irq_restore(was: bool) {
        M::irq_restore(was)
    }
    fn hart() -> usize {
        M::hart()
    }
    fn relax() {
        M::relax()
    }
    fn acquired(_class: Class, _instance: u32) {}
    fn released(_class: Class, _instance: u32) {}
    fn cycles() -> u64 {
        M::cycles()
    }
    fn counted(class: Class, contended: bool, waited: u64) {
        M::counted(class, contended, waited)
    }
    fn preemption_disabled() -> bool {
        M::preemption_disabled()
    }
    fn preemption_disabled_masks_irqs() -> bool {
        M::preemption_disabled_masks_irqs()
    }
    fn pinned() {
        M::pinned()
    }
    fn unpinned() {
        M::unpinned()
    }
}

/// The store (see the module comment).
pub struct SpinCells<T: Object, M: Machine> {
    /// Addresses of the middle arrays (0: not made); boxed, so that the store is small wherever it is built (KT13).
    top: Box<[AtomicUsize]>,
    /// Slots pushed so far.
    len: AtomicUsize,
    /// Blocks made so far (the writer's count: the next block made is number `blocks`).
    blocks: AtomicUsize,
    /// The store owns its cells (for `Send`, `Sync` and drop: the blocks are reached through addresses).
    _cells: PhantomData<Box<[Cell<T, M>]>>,
}

impl<T: Object, M: Machine> Default for SpinCells<T, M> {
    fn default() -> Self {
        Self::new()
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
    match lock.try_lock() {
        Some(g) => g,
        #[allow(clippy::panic)]
        // INVARIANT: host only (no hooks: one thread of control); a held slot lock is a second take of it, the bug this reports
        None => panic!("a slot lock taken twice (OSP4: a closure reached its own object again)"),
    }
}

impl<T: Object, M: Machine> SpinCells<T, M> {
    /// An empty store: allocates its top array (TOP words) and no cell.
    pub fn new() -> SpinCells<T, M> {
        let mut top = Vec::with_capacity(TOP);
        for _ in 0..TOP {
            top.push(AtomicUsize::new(0));
        }
        SpinCells {
            top: top.into_boxed_slice(),
            len: AtomicUsize::new(0),
            blocks: AtomicUsize::new(0),
            _cells: PhantomData,
        }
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

    /// Make block number `n` (cells `n * BLOCK` up), and its middle array if it is the first of one. The writer's (one at a time).
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: n < TOP * MID (checked first), so the products fit and the indices are in range
    fn make_block(&self, n: usize) -> Result<(), kcore::fmap::NoMem> {
        if n >= TOP * MID {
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
                slot: Spin::new(Class::Obj, index, Slot::vacant()),
                q: Spin::new(Class::Portq, index, QCell::default()),
            });
        }
        let p = Box::into_raw(v.into_boxed_slice()) as *mut Cell<T, M> as usize;
        if let Some(word) = self.mid_word(m, w) {
            word.store(p, Ordering::Release);
        }
        self.blocks.store(n + 1, Ordering::Release);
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
    fn len(&self) -> usize {
        self.len.load(Ordering::Acquire)
    }

    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: `total` is a slot count, far below usize::MAX - BLOCK
    fn reserve(&self, total: usize) -> Result<(), kcore::fmap::NoMem> {
        let want = total.div_ceil(BLOCK);
        let mut n = self.blocks.load(Ordering::Acquire);
        while n < want {
            self.make_block(n)?;
            n += 1;
        }
        Ok(())
    }

    #[allow(clippy::expect_used, clippy::arithmetic_side_effects)] // INVARIANT: the registry reserves room before it pushes (`reserve_tables`), so the block is made and no allocation fails here; len < 2^26
    fn push(&self, slot: Slot<T>) -> u32 {
        let i = self.len.load(Ordering::Acquire);
        self.reserve(i + 1).expect("the registry reserved the slot");
        let index = i as u32;
        let cell = self.cell(index).expect("the block was made");
        *take(&cell.slot) = slot;
        self.len.store(i + 1, Ordering::Release);
        index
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
