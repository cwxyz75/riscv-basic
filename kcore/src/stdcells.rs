//! The host tests' store of registry slots (feature `std-cells`; OSP4): [`StdCells`], a [`SlotCells`] over the standard library's (or, under
//! `--cfg loom` / `--cfg shuttle`, the checker's) mutexes. The kernel's store is `klock::objcells::SpinCells`, built on the kernel's own locks; this one
//! exists so that the pure tests (`Kobjs::new()`) need no kernel lock crate.
//!
//! Each slot is a cell of its own, reached through an `Arc` that never moves once made (the list of cells may grow: a reader clones the cell's `Arc`
//! under the list's read lock and lets the list go before it takes the cell). In a plain host build a second take of a slot this thread already holds,
//! or of any slot while one is held outside [`SlotCells::with2`], panics at once (`try_lock` and a per-thread count): the tests find a closure that
//! reaches a second object instead of deadlocking on it. Under loom and shuttle the checker's mutexes are taken plainly (their threads are not OS
//! threads, so the per-thread count is not kept).
//!
//! Unlike the kernel's store, this one grows by one cell at a time (a chunk of one slot) and keeps its free slots on one list behind a lock, with no
//! per-hart caches and no epoch: a freed slot is free at once (`retire_free` is `give_free`), last freed first, as the registry's single free list was.
//! The tests that fail allocations one at a time build their registries over the kernel's kind of store instead (`ksys::host_kobjs`).

extern crate std;

use alloc::sync::Arc;
use alloc::vec::Vec;

use crate::object::{Aux, Object, QCell, Slot, SlotCells};
use crate::sync::{AtomicU64, Ordering};

#[cfg(loom)]
use loom::sync::{Mutex, RwLock};
#[cfg(shuttle)]
use shuttle::sync::{Mutex, RwLock};
#[cfg(not(any(loom, shuttle)))]
use std::sync::{Mutex, RwLock};

/// One slot: the published generation and liveness, the sweep's mark, the slot under its lock and what [`Object::Q`] keeps under a second one.
struct Cell<T: Object> {
    word: AtomicU64,
    mark: AtomicU64,
    /// The in-flight collector's words (OSP6).
    aux: Aux,
    slot: Mutex<Slot<T>>,
    q: Mutex<QCell<T::Q>>,
}

/// A [`SlotCells`] over standard mutexes, for the host tests.
pub struct StdCells<T: Object> {
    cells: RwLock<Vec<Arc<Cell<T>>>>,
    /// The free slots, last freed on top.
    free: Mutex<Vec<u32>>,
}

impl<T: Object> Default for StdCells<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T: Object> StdCells<T> {
    pub fn new() -> StdCells<T> {
        StdCells {
            cells: RwLock::new(Vec::new()),
            free: Mutex::new(Vec::new()),
        }
    }

    fn cell(&self, i: u32) -> Option<Arc<Cell<T>>> {
        let cells = self.cells.read().unwrap_or_else(|e| e.into_inner());
        cells.get(i as usize).cloned()
    }

    /// `f` on the free list, under its lock (a plain take: it is not a slot, and two threads may want it at once).
    #[allow(clippy::unwrap_used)] // INVARIANT: host tests only; a poisoned lock is a test that already failed
    fn free_list<R>(&self, f: impl FnOnce(&mut Vec<u32>) -> R) -> R {
        #[cfg(not(any(loom, shuttle)))]
        let mut g = self.free.lock().unwrap_or_else(|e| e.into_inner());
        #[cfg(any(loom, shuttle))]
        let mut g = self.free.lock().unwrap();
        f(&mut g)
    }
}

#[cfg(not(any(loom, shuttle)))]
mod held {
    //! How many slot locks this thread holds (plain host builds): a take while one is held is a closure that reached a second object.
    extern crate std;
    use core::cell::Cell;

    std::thread_local! {
        static HELD: Cell<u32> = const { Cell::new(0) };
    }

    /// Note a take of `n` slots, panicking if this thread already holds one.
    #[allow(clippy::panic)] // INVARIANT: host tests only (feature `std-cells`): a nested take is the bug the panic reports
    pub(super) fn enter(n: u32) {
        HELD.with(|h| {
            if h.get() != 0 {
                panic!("a slot lock taken while this thread holds another (OSP4: one object, or one ordered pair, at a time)");
            }
            h.set(n);
        });
    }

    /// The count goes back to none when the guard goes (a panicking closure included).
    pub(super) struct Leave;

    impl Drop for Leave {
        fn drop(&mut self) {
            HELD.with(|h| h.set(0));
        }
    }
}

#[cfg(any(loom, shuttle))]
mod held {
    pub(super) fn enter(_n: u32) {}
    pub(super) struct Leave;
}

/// Take `m` (in a plain host build: `try_lock`, and a panic if it is held, which in a test that holds every registry behind one lock is a second
/// take by this thread).
#[cfg(not(any(loom, shuttle)))]
#[allow(clippy::panic)] // INVARIANT: host tests only: a held slot lock here is a re-entrant take, the bug the panic reports
fn take<X>(m: &Mutex<X>) -> std::sync::MutexGuard<'_, X> {
    // (the order oracle: no slot under a class after it, `crate::order`)
    crate::order::check_slot();
    match m.try_lock() {
        Ok(g) => g,
        Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
        Err(std::sync::TryLockError::WouldBlock) => {
            panic!("a slot lock taken twice (OSP4: a closure reached its own object again)")
        }
    }
}

#[cfg(any(loom, shuttle))]
#[allow(clippy::unwrap_used)] // INVARIANT: host checkers only; a poisoned lock is a test that already failed
fn take<X>(m: &Mutex<X>) -> impl core::ops::DerefMut<Target = X> + '_ {
    m.lock().unwrap()
}

impl<T: Object> SlotCells<T> for StdCells<T>
where
    T: Send,
    T::Q: Send,
{
    fn len(&self) -> usize {
        self.cells.read().unwrap_or_else(|e| e.into_inner()).len()
    }

    fn take_free(&self) -> Option<u32> {
        if let Some(i) = self.free_list(|f| f.pop()) {
            return Some(i);
        }
        // (no free slot: the table grows by one, a chunk of one slot)
        let mut cells = self.cells.write().unwrap_or_else(|e| e.into_inner());
        let i = u32::try_from(cells.len()).ok()?;
        cells.try_reserve(1).ok()?;
        // (the free list has room for every cell, so a give, which a destruction makes, never allocates: KT9)
        let need = cells.len().saturating_add(1);
        self.free_list(|f| {
            let more = need.saturating_sub(f.len());
            f.try_reserve(more).ok()
        })?;
        cells.push(Arc::new(Cell {
            word: AtomicU64::new(crate::object::pub_word(0, false)),
            mark: AtomicU64::new(0),
            aux: Aux::new(),
            slot: Mutex::new(Slot::vacant()),
            q: Mutex::new(QCell::default()),
        }));
        Some(i)
    }

    fn give_free(&self, i: u32) {
        self.free_list(|f| f.push(i));
    }

    fn retire_free(&self, i: u32) {
        // (no epoch here: the host's worlds read slots under the registry's own lock)
        self.give_free(i);
    }

    fn chunks(&self) -> usize {
        self.len()
    }

    fn published(&self, i: u32) -> Option<u64> {
        // (one word, generation and live bit together: see `object::pub_word`)
        crate::object::pub_gen(self.cell(i)?.word.load(Ordering::Acquire))
    }

    fn publish(&self, i: u32, gen: u64, live: bool) {
        if let Some(c) = self.cell(i) {
            c.word
                .store(crate::object::pub_word(gen, live), Ordering::Release);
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
        let Some(c) = self.cell(i) else { return };
        held::enter(1);
        let _leave = held::Leave;
        let mut g = take(&c.slot);
        f(&mut g);
    }

    #[allow(clippy::panic)] // INVARIANT: as the kernel's store: a pair out of order is refused in every build
    fn with2(&self, lo: u32, hi: u32, f: &mut dyn FnMut(&mut Slot<T>, &mut Slot<T>)) {
        if lo >= hi {
            panic!("two slots are taken in ascending order ({lo} then {hi})");
        }
        let (Some(a), Some(b)) = (self.cell(lo), self.cell(hi)) else {
            return;
        };
        held::enter(2);
        let _leave = held::Leave;
        let mut ga = take(&a.slot);
        let mut gb = take(&b.slot);
        f(&mut ga, &mut gb);
    }

    fn with_qcell(&self, i: u32, f: &mut dyn FnMut(&mut QCell<T::Q>)) {
        let Some(c) = self.cell(i) else { return };
        // (the second lock comes after the slot's in the order: it may be taken inside `with`, so it is not counted)
        let mut g = take(&c.q);
        f(&mut g);
    }
}

/// A [`SlotCells`] over the standard library's locks and atomics in **every** build, loom and shuttle included, for a model that keeps its whole
/// registry behind a lock of its own (the IOMMU vector model, `iodomain_vectors_concurrency`): there the registry's cells are never contended, and
/// the checker's locks would only add scheduling points inside the model's own critical sections, which dilute its search (the negative control that
/// needs a device's message to land between two steps of a move was no longer found once every registry access was a cell lock of the checker's). A
/// cell taken twice panics, as in a plain host build. Not for a model whose threads reach the registry concurrently: use [`StdCells`].
pub struct SerialCells<T: Object> {
    cells: std::sync::RwLock<Vec<Arc<SerialCell<T>>>>,
    /// The free slots, last freed on top (as [`StdCells`]'s).
    free: std::sync::Mutex<Vec<u32>>,
}

struct SerialCell<T: Object> {
    word: core::sync::atomic::AtomicU64,
    mark: core::sync::atomic::AtomicU64,
    aux: Aux,
    slot: std::sync::Mutex<Slot<T>>,
    q: std::sync::Mutex<QCell<T::Q>>,
}

impl<T: Object> Default for SerialCells<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T: Object> SerialCells<T> {
    pub fn new() -> SerialCells<T> {
        SerialCells {
            cells: std::sync::RwLock::new(Vec::new()),
            free: std::sync::Mutex::new(Vec::new()),
        }
    }

    fn cell(&self, i: u32) -> Option<Arc<SerialCell<T>>> {
        let cells = self.cells.read().unwrap_or_else(|e| e.into_inner());
        cells.get(i as usize).cloned()
    }
}

/// `take` over a standard mutex in every build: `try_lock`, and a panic on a second take (the cells are never contended where they are used).
#[allow(clippy::panic)] // INVARIANT: host tests only: a held cell here is a re-entrant take, the bug the panic reports
fn take_serial<X>(m: &std::sync::Mutex<X>) -> std::sync::MutexGuard<'_, X> {
    match m.try_lock() {
        Ok(g) => g,
        Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
        Err(std::sync::TryLockError::WouldBlock) => {
            panic!("a serial slot lock taken twice, or by two threads at once (SerialCells is for a registry kept behind one lock)")
        }
    }
}

impl<T: Object> SlotCells<T> for SerialCells<T>
where
    T: Send,
    T::Q: Send,
{
    fn len(&self) -> usize {
        self.cells.read().unwrap_or_else(|e| e.into_inner()).len()
    }

    fn take_free(&self) -> Option<u32> {
        if let Some(i) = self.free.lock().unwrap_or_else(|e| e.into_inner()).pop() {
            return Some(i);
        }
        let mut cells = self.cells.write().unwrap_or_else(|e| e.into_inner());
        let i = u32::try_from(cells.len()).ok()?;
        cells.try_reserve(1).ok()?;
        // (room on the free list for every cell, as [`StdCells`]'s: a give never allocates)
        let need = cells.len().saturating_add(1);
        {
            let mut f = self.free.lock().unwrap_or_else(|e| e.into_inner());
            let more = need.saturating_sub(f.len());
            f.try_reserve(more).ok()?;
        }
        cells.push(Arc::new(SerialCell {
            word: core::sync::atomic::AtomicU64::new(crate::object::pub_word(0, false)),
            mark: core::sync::atomic::AtomicU64::new(0),
            aux: Aux::new(),
            slot: std::sync::Mutex::new(Slot::vacant()),
            q: std::sync::Mutex::new(QCell::default()),
        }));
        Some(i)
    }

    fn give_free(&self, i: u32) {
        self.free.lock().unwrap_or_else(|e| e.into_inner()).push(i);
    }

    fn retire_free(&self, i: u32) {
        self.give_free(i);
    }

    fn chunks(&self) -> usize {
        self.len()
    }

    fn published(&self, i: u32) -> Option<u64> {
        crate::object::pub_gen(
            self.cell(i)?
                .word
                .load(core::sync::atomic::Ordering::Acquire),
        )
    }

    fn publish(&self, i: u32, gen: u64, live: bool) {
        if let Some(c) = self.cell(i) {
            c.word.store(
                crate::object::pub_word(gen, live),
                core::sync::atomic::Ordering::Release,
            );
        }
    }

    fn mark(&self, i: u32) -> u64 {
        self.cell(i)
            .map_or(0, |c| c.mark.load(core::sync::atomic::Ordering::Acquire))
    }

    fn swap_mark(&self, i: u32, m: u64) -> u64 {
        self.cell(i)
            .map_or(0, |c| c.mark.swap(m, core::sync::atomic::Ordering::AcqRel))
    }

    fn cas_mark(&self, i: u32, cur: u64, new: u64) -> bool {
        self.cell(i).is_some_and(|c| {
            c.mark
                .compare_exchange(
                    cur,
                    new,
                    core::sync::atomic::Ordering::SeqCst,
                    core::sync::atomic::Ordering::SeqCst,
                )
                .is_ok()
        })
    }

    fn aux(&self, i: u32, f: &mut dyn FnMut(&Aux)) {
        if let Some(c) = self.cell(i) {
            f(&c.aux);
        }
    }

    fn with(&self, i: u32, f: &mut dyn FnMut(&mut Slot<T>)) {
        let Some(c) = self.cell(i) else { return };
        let mut g = take_serial(&c.slot);
        f(&mut g);
    }

    #[allow(clippy::panic)] // INVARIANT: as the kernel's store: a pair out of order is refused in every build
    fn with2(&self, lo: u32, hi: u32, f: &mut dyn FnMut(&mut Slot<T>, &mut Slot<T>)) {
        if lo >= hi {
            panic!("two slots are taken in ascending order ({lo} then {hi})");
        }
        let (Some(a), Some(b)) = (self.cell(lo), self.cell(hi)) else {
            return;
        };
        let mut ga = take_serial(&a.slot);
        let mut gb = take_serial(&b.slot);
        f(&mut ga, &mut gb);
    }

    fn with_qcell(&self, i: u32, f: &mut dyn FnMut(&mut QCell<T::Q>)) {
        let Some(c) = self.cell(i) else { return };
        let mut g = take_serial(&c.q);
        f(&mut g);
    }
}

/// The host tests' timer queues (OSP4): one standard (or, under loom and shuttle, the checker's) mutex per hart, each the hart's `TIMERQ`.
pub struct StdQueues(
    Vec<Mutex<crate::timer::HartQueue>>,
    alloc::boxed::Box<[std::sync::OnceLock<crate::wallclock::ClockChunk>]>,
);

impl StdQueues {
    /// Queues for `harts` harts (at least one).
    pub fn new(harts: usize) -> StdQueues {
        StdQueues(
            (0..harts.max(1))
                .map(|_| Mutex::new(crate::timer::HartQueue::new()))
                .collect(),
            (0..crate::wallclock::chunks_for(abi::limits::MAX_OBJECTS))
                .map(|_| std::sync::OnceLock::new())
                .collect(),
        )
    }
}

impl crate::timer::QueueLocks for StdQueues {
    fn harts(&self) -> usize {
        self.0.len()
    }

    #[allow(clippy::unwrap_used)] // INVARIANT: host tests only; a poisoned lock is a test that already failed
    fn with(&self, hart: usize, f: &mut dyn FnMut(&mut crate::timer::HartQueue)) {
        if let Some(m) = self.0.get(hart) {
            #[cfg(not(any(loom, shuttle)))]
            let mut g = m.lock().unwrap_or_else(|e| e.into_inner());
            #[cfg(any(loom, shuttle))]
            let mut g = m.lock().unwrap();
            f(&mut g);
        }
    }

    fn clock_chunks(&self) -> usize {
        self.1.len()
    }

    fn clock_chunk(&self, i: usize) -> Option<&crate::wallclock::ClockChunk> {
        self.1.get(i)?.get()
    }

    fn clock_chunk_or_make(&self, i: usize) -> Option<&crate::wallclock::ClockChunk> {
        let cell = self.1.get(i)?;
        if cell.get().is_none() {
            let chunk = crate::wallclock::ClockChunk::try_new().ok()?;
            // (a caller that made it meanwhile keeps theirs: this one is dropped)
            let _ = cell.set(chunk);
        }
        cell.get()
    }
}

/// The host tests' CPU list locks (K19): one standard (or, under loom and shuttle, the checker's) mutex per bucket, each the bucket's `CPUTIMERS`.
pub struct StdCpuLocks(Vec<Mutex<crate::timer::CpuBucket>>);

impl StdCpuLocks {
    /// The buckets, empty: each makes its room as timers promise places (KLIM2).
    pub fn new() -> StdCpuLocks {
        let locks: Vec<Mutex<crate::timer::CpuBucket>> = (0..crate::timer::CPU_BUCKETS)
            .map(|_| Mutex::new(crate::timer::CpuBucket::new()))
            .collect();
        // (a plain host mutex may allocate its system lock at its first take, on macOS: made here, so a take allocates nothing, as the kernel's spin lock does not)
        #[cfg(not(any(loom, shuttle)))]
        for m in &locks {
            drop(m.try_lock());
        }
        StdCpuLocks(locks)
    }
}

impl Default for StdCpuLocks {
    fn default() -> Self {
        Self::new()
    }
}

impl crate::timer::CpuLocks for StdCpuLocks {
    #[allow(clippy::unwrap_used)] // INVARIANT: host tests only; a poisoned lock is a test that already failed
    fn with(&self, bucket: usize, f: &mut dyn FnMut(&mut crate::timer::CpuBucket)) {
        if let Some(m) = self.0.get(bucket) {
            #[cfg(not(any(loom, shuttle)))]
            let mut g = m.lock().unwrap_or_else(|e| e.into_inner());
            #[cfg(any(loom, shuttle))]
            let mut g = m.lock().unwrap();
            f(&mut g);
        }
    }
}

/// One slot of the host's job directory: the record and the job's lock.
struct HostSlot {
    slot: crate::job::JobSlot,
    body: Mutex<crate::job::JobBody>,
}

impl HostSlot {
    #[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under (the host's job slot, built by a test; the kernel's is `klock::jobdir`'s, in a frame of its own)
    fn new() -> HostSlot {
        let body = Mutex::new(crate::job::JobBody::new());
        // (a plain host mutex may allocate its system lock at its first take, on macOS: made here, so a take on a path that cannot fail allocates
        // nothing, as the kernel's spin lock does not; the allocation-failure sweep, `ksys/tests/allocfail.rs`, fails every allocation in turn)
        #[cfg(not(any(loom, shuttle)))]
        drop(body.try_lock());
        HostSlot {
            slot: crate::job::JobSlot::new(),
            body,
        }
    }
}

/// The host tests' directory of job slots (KLIM1, `crate::job::JobDir`): chunks of [`crate::job::JOB_CHUNK`] slots made on demand and never moved
/// (`std::sync::OnceLock`), a mutex of the free list (last given back, first taken), and one standard (or, under loom and shuttle, the checker's) mutex per
/// slot, each the job's `JOB`. In a plain host build a take while this thread holds another job's lock panics (never two held), and each take asks the order
/// oracle (`crate::order`: no `JOB` under `IOMMU` or `FRAME`) and holds `JOB` for the closure. Under loom and shuttle the directory has a fixed capacity
/// (8 by default, the model checkers' worlds are small and every atomic costs) and every slot is made at once.
pub struct HostJobDir {
    cap: u32,
    #[cfg(not(any(loom, shuttle)))]
    chunks: alloc::boxed::Box<[std::sync::OnceLock<alloc::boxed::Box<[HostSlot]>>]>,
    #[cfg(any(loom, shuttle))]
    slots: alloc::boxed::Box<[HostSlot]>,
    /// Chunks made (the first at construction).
    made: crate::sync::AtomicU32,
    free: Mutex<Vec<u32>>,
    /// KLIM12: how many times a slot was looked up (the host tests' count of what a call touches; not under the model checkers, which would explore it).
    #[cfg(not(any(loom, shuttle)))]
    looked: std::sync::atomic::AtomicU64,
}

impl HostJobDir {
    /// The capacity of a host directory made without one: 16,384 slots (every chunk is made on demand), 8 under the model checkers.
    #[cfg(not(any(loom, shuttle)))]
    pub const DEFAULT_CAPACITY: u32 = 16_384;
    #[cfg(any(loom, shuttle))]
    pub const DEFAULT_CAPACITY: u32 = 8;

    /// A directory of at most `capacity` slots (at least 1, at most `JOB_SLOTS_MAX`), its first chunk made and its slots free: the first `take` is slot 0
    /// (the root's).
    pub fn with_capacity(capacity: u32) -> HostJobDir {
        let cap = capacity.clamp(1, crate::job::JOB_SLOTS_MAX);
        #[cfg(not(any(loom, shuttle)))]
        let chunks: alloc::boxed::Box<[_]> = (0..cap.div_ceil(crate::job::JOB_CHUNK))
            .map(|_| std::sync::OnceLock::new())
            .collect();
        #[cfg(any(loom, shuttle))]
        let slots: alloc::boxed::Box<[HostSlot]> = (0..cap).map(|_| HostSlot::new()).collect();
        let dir = HostJobDir {
            cap,
            #[cfg(not(any(loom, shuttle)))]
            looked: std::sync::atomic::AtomicU64::new(0),
            #[cfg(not(any(loom, shuttle)))]
            chunks,
            #[cfg(any(loom, shuttle))]
            slots,
            made: crate::sync::AtomicU32::new(0),
            free: Mutex::new(Vec::new()),
        };
        dir.grow_locked(&mut dir.free_list());
        dir
    }

    #[allow(clippy::unwrap_used)] // INVARIANT: host tests only; a poisoned lock is a test that already failed
    fn free_list(&self) -> impl core::ops::DerefMut<Target = Vec<u32>> + '_ {
        self.free
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Make the next chunk (all of them at once under the model checkers) and put its slots on the free list, the lowest on top. False when none is left.
    fn grow_locked(&self, free: &mut Vec<u32>) -> bool {
        #[cfg(not(any(loom, shuttle)))]
        let (first, end) = {
            let n = self.made.load(Ordering::Acquire);
            let Some(c) = self.chunks.get(n as usize) else {
                return false;
            };
            c.get_or_init(|| {
                (0..crate::job::JOB_CHUNK)
                    .map(|_| HostSlot::new())
                    .collect()
            });
            self.made.store(n.saturating_add(1), Ordering::Release);
            let first = n.saturating_mul(crate::job::JOB_CHUNK);
            (
                first,
                first.saturating_add(crate::job::JOB_CHUNK).min(self.cap),
            )
        };
        #[cfg(any(loom, shuttle))]
        let (first, end) = {
            if self.made.load(Ordering::Acquire) != 0 {
                return false;
            }
            self.made.store(1, Ordering::Release);
            (0, self.cap)
        };
        free.extend((first..end).rev());
        true
    }

    fn host_slot(&self, i: u32) -> Option<&HostSlot> {
        #[cfg(not(any(loom, shuttle)))]
        {
            let c = self.chunks.get((i / crate::job::JOB_CHUNK) as usize)?;
            c.get()?.get((i % crate::job::JOB_CHUNK) as usize)
        }
        #[cfg(any(loom, shuttle))]
        {
            self.slots.get(i as usize)
        }
    }
}

#[cfg(not(any(loom, shuttle)))]
mod job_held {
    //! Whether this thread holds a job's lock (plain host builds).
    extern crate std;
    use core::cell::Cell;

    std::thread_local! {
        static HELD: Cell<bool> = const { Cell::new(false) };
    }

    /// Note a take, panicking if this thread already holds a job's lock.
    #[allow(clippy::panic)] // INVARIANT: host tests only (feature `std-cells`): a second job lock is the bug the panic reports
    pub(super) fn enter() -> Leave {
        HELD.with(|h| {
            if h.replace(true) {
                panic!("a job's lock taken while this thread holds another (LGS3: never two JOB locks)");
            }
        });
        Leave
    }

    /// The mark goes when the guard goes (a panicking closure included).
    pub(super) struct Leave;

    impl Drop for Leave {
        fn drop(&mut self) {
            HELD.with(|h| h.set(false));
        }
    }
}

impl crate::job::JobDir for HostJobDir {
    fn slot(&self, i: u32) -> Option<&crate::job::JobSlot> {
        #[cfg(not(any(loom, shuttle)))]
        self.looked
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.host_slot(i).map(|h| &h.slot)
    }

    fn lookups(&self) -> u64 {
        #[cfg(not(any(loom, shuttle)))]
        return self.looked.load(std::sync::atomic::Ordering::Relaxed);
        #[cfg(any(loom, shuttle))]
        0
    }

    fn take(&self) -> Option<u32> {
        let mut free = self.free_list();
        if let Some(i) = free.pop() {
            return Some(i);
        }
        if self.grow_locked(&mut free) {
            return free.pop();
        }
        None
    }

    fn give(&self, i: u32) {
        self.free_list().push(i);
    }

    fn published(&self) -> u32 {
        #[cfg(not(any(loom, shuttle)))]
        {
            self.made
                .load(Ordering::Acquire)
                .saturating_mul(crate::job::JOB_CHUNK)
                .min(self.cap)
        }
        #[cfg(any(loom, shuttle))]
        {
            self.cap
        }
    }

    fn capacity(&self) -> u32 {
        self.cap
    }

    #[allow(clippy::unwrap_used)] // INVARIANT: host tests only; a poisoned lock is a test that already failed
    fn locks(&self, i: u32, f: &mut dyn FnMut(&mut crate::job::JobBody)) {
        let Some(h) = self.host_slot(i) else { return };
        h.slot.note_take();
        crate::order::check_take(crate::order::After::Job);
        #[cfg(not(any(loom, shuttle)))]
        let _one = job_held::enter();
        #[cfg(not(any(loom, shuttle)))]
        let mut g = h.body.lock().unwrap_or_else(|e| e.into_inner());
        #[cfg(any(loom, shuttle))]
        let mut g = h.body.lock().unwrap();
        let _h = crate::order::hold(crate::order::After::Job);
        f(&mut g);
    }
}
