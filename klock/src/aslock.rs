//! The address-space lock (`AS`, SCHED-SMP-SPEC 3.3, L17): one lock per process around its `AddressSpace`, in a type that does not
//! depend on the machine (`Process` lives in the host-testable syscall layer, which cannot name the kernel's machine type). The machine is
//! reached through [`Hooks`], installed once at boot by the kernel; before that (and in the host tests) the hooks are no-ops for one hart.
//!
//! Three ways in: [`AsCell::lock`] takes the lock for a stretch of code (the fault path, which holds nothing else); [`AsCell::hold`] takes it
//! and gives back an [`AsHold`], which a syscall keeps while it runs and which hands the value out through [`AsHold::get_mut`] (`&mut self`, so
//! the borrow checker sees one holder per space: T214 (1), T335 slice B; `ksys::Spaces` carries a call's holds); and [`AsCell::held_mut`]
//! reaches the value of a lock **the caller took earlier** through the shared cell, for the kernel's quiet fault and futex paths that hold one
//! cell directly: it checks that this hart holds the lock (always, once the kernel has installed its hooks). The cell is shared by `Arc`, so
//! there the borrow checker does **not** keep the references unique: that code makes one reference at a time and drops it before asking for
//! another.

use crate::{Class, Guard, Machine, Spin};
extern crate alloc;
use alloc::sync::Arc;
use core::sync::atomic::{AtomicPtr, AtomicU64, Ordering};
use kcore::aspace::AddressSpace;

/// What the lock needs from the machine, as plain functions.
pub struct Hooks {
    pub irq_save: fn() -> bool,
    pub irq_restore: fn(bool),
    pub hart: fn() -> usize,
    pub relax: fn(),
    pub acquired: fn(Class, u32),
    pub released: fn(Class, u32),
    /// The machine's clock (KSC1).
    pub cycles: fn() -> u64,
    /// A take was made: contended or not, and the clock units it waited (KSC1).
    pub counted: fn(Class, bool, u64),
    /// May the hart be moved or switched away right now? (`Machine::preemption_disabled`: an epoch read section is entered only when not, OSP3.)
    pub preemption_disabled: fn() -> bool,
    /// The hart entered or left an epoch read section (`Machine::pinned`, `Machine::unpinned`): the kernel tells its held-lock checker.
    pub pinned: fn(),
    pub unpinned: fn(),
    /// `Machine::preemption_disabled_masks_irqs`: a plain answer, fixed for the machine.
    pub preemption_disabled_masks_irqs: bool,
}

fn no_irq() -> bool {
    false
}
fn no_restore(_: bool) {}
fn hart0() -> usize {
    // (a shuttle test: the hart is the shuttle thread, as the test says (`shuttle_threads`); the lock's owner is the thread that took it)
    #[cfg(shuttle)]
    {
        let p = SHUTTLE_HART.load(Ordering::Acquire);
        if !p.is_null() {
            // SAFETY: the pointer was made from an `fn() -> usize` in `shuttle_threads`.
            return unsafe { core::mem::transmute::<*mut (), fn() -> usize>(p) }();
        }
    }
    0
}

/// A shuttle test's identity of the running thread (`shuttle_threads`), in place of the host's one hart.
#[cfg(shuttle)]
static SHUTTLE_HART: AtomicPtr<()> = AtomicPtr::new(core::ptr::null_mut());

/// Shuttle tests only: take the running thread's index from `id`, so that the order and ticket checks tell the threads of one test apart (every thread is hart 0 on the
/// host otherwise), and a spin of a lock yields. Hooks stay uninstalled: the host's worlds' set-up takes no lock for real, as before.
#[cfg(shuttle)]
pub fn shuttle_threads(id: fn() -> usize) {
    SHUTTLE_HART.store(id as *mut (), Ordering::Release);
}
fn nothing() {}
/// (shuttle: a spin yields to the other threads)
fn relax_default() {
    #[cfg(shuttle)]
    kcore::sync::spin_loop();
}
fn no_note(_: Class, _: u32) {}
fn no_cycles() -> u64 {
    0
}
fn no_count(_: Class, _: bool, _: u64) {}
fn yes() -> bool {
    true
}

/// The hooks before the kernel installs its own: one hart, nothing to disable, no checker (the host tests).
static DEFAULT: Hooks = Hooks {
    irq_save: no_irq,
    irq_restore: no_restore,
    hart: hart0,
    relax: relax_default,
    acquired: no_note,
    released: no_note,
    cycles: no_cycles,
    counted: no_count,
    preemption_disabled: yes,
    pinned: nothing,
    unpinned: nothing,
    preemption_disabled_masks_irqs: false,
};

static HOOKS: AtomicPtr<Hooks> = AtomicPtr::new(core::ptr::null_mut());

/// Install the machine's hooks (once, at boot, before any address-space lock is taken).
pub fn install(h: &'static Hooks) {
    HOOKS.store(h as *const Hooks as *mut Hooks, Ordering::Release);
}

/// Has the machine installed its hooks (false in the host tests, which run one thread of control and take no lock for real)?
pub(crate) fn hooks_installed() -> bool {
    !HOOKS.load(Ordering::Acquire).is_null()
}

fn hooks() -> &'static Hooks {
    let p = HOOKS.load(Ordering::Acquire);
    // SAFETY: the pointer is null or was made from a `&'static Hooks` in `install`.
    unsafe { p.as_ref() }.unwrap_or(&DEFAULT)
}

/// A `Machine` whose operations are the installed hooks.
pub struct HookMachine;

impl Machine for HookMachine {
    fn irq_save() -> bool {
        (hooks().irq_save)()
    }
    fn irq_restore(was: bool) {
        (hooks().irq_restore)(was)
    }
    fn hart() -> usize {
        (hooks().hart)()
    }
    fn relax() {
        (hooks().relax)()
    }
    fn acquired(class: Class, instance: u32) {
        (hooks().acquired)(class, instance)
    }
    fn released(class: Class, instance: u32) {
        (hooks().released)(class, instance)
    }
    fn cycles() -> u64 {
        (hooks().cycles)()
    }
    fn counted(class: Class, contended: bool, waited: u64) {
        (hooks().counted)(class, contended, waited)
    }
    fn preemption_disabled() -> bool {
        (hooks().preemption_disabled)()
    }
    fn pinned() {
        (hooks().pinned)()
    }
    fn unpinned() {
        (hooks().unpinned)()
    }
    fn preemption_disabled_masks_irqs() -> bool {
        hooks().preemption_disabled_masks_irqs
    }
}

/// One process's address space behind its `AS` lock (the instance is the process id).
pub struct AsCell {
    lock: Spin<AddressSpace, HookMachine>,
    /// The page-table root (it never changes while the space lives): the context switch reads it with no lock.
    root: u64,
    /// The table frames the space holds for its regions (`AddressSpace::table_pages`), shared with the space: read with no lock by the frame audit, which
    /// holds the memory locks, and so sees it agree with the tables there are (the count changes only in sections that hold them). Outside the locked
    /// value, so that no `&mut AddressSpace` aliases the read.
    tables: kcore::aspace::TableCount,
    /// The harts that have run the space (`ran_on`, SCHED-SMP-SPEC 3.10): written by the installing hart with no lock, **before** its `satp` write, and
    /// read by the unmapper after it changed the table (`kcore::ranon` has the protocol). It belongs to the cell, so a pooled cell starts every process
    /// with an empty set (`arm` makes a new cell) and the quiet fault and the install paths reach it with no lock.
    ran_on: kcore::ranon::RanOn,
    /// The ASIDs the space may be cached under (`kcore::asid::AsidSet`, T312, T205 item 3): its current one and the old ones a hart may still run under after
    /// the tag was refreshed. Written by the install paths before their `satp` write (where the tag changes), read by the unmapper after
    /// it changed the table, like `ran_on`; it belongs to the cell, so a pooled cell starts every process with an empty set.
    asids: kcore::asid::AsidSet,
    /// The process's attention word (KSC2, K6: `kcore::attention`): moved after a kill, a stop or a suspend of one of its threads is
    /// marked, read with no lock by the harts that run its threads. It belongs to the cell, which lives while one of the process's threads does, so the
    /// quiet paths reach it through the hart's `cur_as`.
    attention: kcore::attention::Word,
    /// The growth record of the process's handle table (KSC4, `kcore::handle::Growth`): the table holds a share (`HandleTable::with_growth`), and the end of every call
    /// reads it with no lock through the hart's `cur_as`, to know whether this process's table grew (its job is charged then). It belongs to the cell, like the
    /// attention word, so a pooled cell starts every process with the record of its last, which the new table settles at its first growth.
    handle_growth: Arc<kcore::handle::Growth>,
    /// The cells of the process's handle table (OSP3, `htdir`): the table writes them and `HtCell` reads them with no lock. It belongs to the cell like the
    /// growth record, so that making a process allocates nothing; `reset_handle_dir` empties it when the cell goes back to the pool.
    handle_dir: Arc<crate::htdir::Dir>,
    /// The process's lifecycle words (OLF1): the state, the kill mark and exit code (first code wins, set **before** the attention bump, so a reader
    /// that sees the new attention value sees the word), whether it is stopped and how many threads live. `arm` and `vacate` make them new.
    life: kcore::procstate::Life,
    /// The process's ASID tag (`kcore::asid::AsTag::to_word`): set by `process_create`, refreshed by an install with a compare-and-swap.
    tag: AtomicU64,
    /// The cell's slot in the pool (`aspool::AsPool`); `arm` and `vacate` keep it.
    pool_slot: u32,
}

impl AsCell {
    /// The process's lifecycle words (see the field).
    pub fn life(&self) -> &kcore::procstate::Life {
        &self.life
    }

    /// Mark the process killed with `code` (ORG4): the first code wins. Before the attention bump. True when this call was the first.
    pub fn set_killed(&self, code: i32) -> bool {
        self.life.set_killed(code)
    }

    /// Record the exit code of the process (ORG4): the first code wins. True when this call was the first.
    pub fn set_exit_code(&self, code: i32) -> bool {
        self.life.set_exit_code(code)
    }

    /// The code the process was killed with, read with no lock (`None`: not killed).
    pub fn killed(&self) -> Option<i32> {
        self.life.killed()
    }

    /// The code the process exited with, read with no lock (`None`: not yet).
    pub fn exit_code(&self) -> Option<i32> {
        self.life.exit_code()
    }

    /// The process's end as two bits, read with no lock: bit 0 set when it was killed, bit 1 when it has an exit code (OMM1 to OMM4's test).
    pub fn ending(&self) -> u32 {
        u32::from(self.life.ending())
    }

    /// The process's ASID tag.
    pub fn tag(&self) -> kcore::asid::AsTag {
        kcore::asid::AsTag::from_word(self.tag.load(Ordering::Acquire))
    }

    /// Set the tag of a new process (nothing runs it yet).
    pub fn set_tag(&self, tag: kcore::asid::AsTag) {
        self.tag.store(tag.to_word(), Ordering::Release);
    }

    /// Replace the stale tag `old` by `new`: the tag that holds after the call (the winner's, if another hart replaced `old` first).
    pub fn replace_tag(
        &self,
        old: kcore::asid::AsTag,
        new: kcore::asid::AsTag,
    ) -> kcore::asid::AsTag {
        match self.tag.compare_exchange(
            old.to_word(),
            new.to_word(),
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => new,
            Err(now) => kcore::asid::AsTag::from_word(now),
        }
    }

    /// The cell's slot in its pool.
    pub fn pool_slot(&self) -> u32 {
        self.pool_slot
    }

    /// The cell's index in its pool, as a `usize`: dense, and unique among the cells that are taken (KLIM8: a process holds its cell from its creation
    /// to after its teardown has credited its job, so this indexes the tables of the processes on their way out).
    pub fn index(&self) -> usize {
        self.pool_slot as usize
    }

    /// Set by the pool that owns the cell, before anything else holds it.
    pub(crate) fn set_pool_slot(&mut self, slot: u32) {
        self.pool_slot = slot;
    }

    pub fn new(pid: u64, aspace: AddressSpace) -> AsCell {
        AsCell::with_growth(pid, aspace, Arc::new(kcore::handle::Growth::new()))
    }

    /// `new`, keeping the growth record `growth` (a cell armed or vacated keeps its record, which its process's table shares: nothing is allocated).
    pub fn with_growth(
        pid: u64,
        aspace: AddressSpace,
        growth: Arc<kcore::handle::Growth>,
    ) -> AsCell {
        // (the set is for the machine's hart count, which the boot recorded before it made the pool: `kcore::harts::boot_harts`)
        AsCell::with_parts(
            pid,
            aspace,
            growth,
            Arc::new(crate::htdir::Dir::new()),
            kcore::ranon::RanOn::new(kcore::harts::boot_harts()),
        )
    }

    /// `with_growth`, keeping the `ran_on` set `ran_on` (its size kept; `arm` empties it, `vacate` leaves its bits for the teardown that is flushing the space): a cell armed or vacated allocates nothing.
    fn with_parts(
        pid: u64,
        aspace: AddressSpace,
        growth: Arc<kcore::handle::Growth>,
        handle_dir: Arc<crate::htdir::Dir>,
        ran_on: kcore::ranon::RanOn,
    ) -> AsCell {
        AsCell {
            root: aspace.table().root(),
            tables: aspace.table_counter(),
            ran_on,
            asids: kcore::asid::AsidSet::new(),
            attention: kcore::attention::Word::new(),
            handle_growth: growth,
            handle_dir,
            life: kcore::procstate::Life::new(),
            tag: AtomicU64::new(0),
            pool_slot: u32::MAX, // (not a pool cell: `AsPool::give` drops it; the pool sets its own cells' slots)
            lock: Spin::new(Class::As, pid as u32, aspace),
        }
    }

    /// A cell with no space in it, for the pool (KT9, T177: `Arc::new` cannot fail politely, so the cells are made at boot and armed when a process is made).
    pub fn vacant() -> AsCell {
        AsCell::new(0, AddressSpace::vacant())
    }

    /// The table counter of this cell, for the space that will be put in it (`AddressSpace::new_owned_in`): making a process allocates nothing.
    pub fn counter(&self) -> kcore::aspace::TableCount {
        self.tables.clone()
    }

    /// The table frames the space in this cell holds for its regions, read with no lock (see `tables`).
    pub fn published_tables(&self) -> u64 {
        self.tables.get()
    }

    /// Put `aspace` in a pooled cell nobody else holds (the pool's own reference is the only one), as process `pid`'s. Gives the space back if the cell is
    /// shared, which a pool never lets happen.
    // (the space is handed back whole on a path a pool never takes; boxing it would put an allocation on every arm: T306 grew it past 128 bytes)
    #[allow(clippy::result_large_err)]
    #[inline(never)] // (KT13: a frame of its own, for the space moved into the cell)
    pub fn arm(this: &mut Arc<AsCell>, pid: u64, aspace: AddressSpace) -> Result<(), AddressSpace> {
        match Arc::get_mut(this) {
            Some(cell) => {
                // (the old cell's `ran_on` goes into the new one, emptied: nothing is allocated)
                let mut ran_on = core::mem::take(&mut cell.ran_on);
                ran_on.reset();
                let slot = cell.pool_slot;
                *cell = AsCell::with_parts(
                    pid,
                    aspace,
                    cell.handle_growth.clone(),
                    cell.handle_dir.clone(),
                    ran_on,
                );
                cell.pool_slot = slot;
                Ok(())
            }
            None => Err(aspace),
        }
    }

    /// Take the space out of a cell nobody else holds (a process being torn down: its threads are gone) and leave the cell vacant, to go back to the pool.
    /// Panics if the cell is shared, as `take` does.
    #[allow(clippy::panic)] // INVARIANT: as `take`
    pub fn vacate(this: &mut Arc<AsCell>) -> AddressSpace {
        match Arc::get_mut(this) {
            Some(cell) => {
                // (the vacated cell keeps its counter: nothing is allocated)
                let ran_on = core::mem::take(&mut cell.ran_on);
                let mut vacant = AsCell::with_parts(
                    0,
                    AddressSpace::vacant_in(cell.tables.clone()),
                    cell.handle_growth.clone(),
                    cell.handle_dir.clone(),
                    ran_on,
                );
                vacant.pool_slot = cell.pool_slot;
                core::mem::replace(cell, vacant).lock.into_inner()
            }
            None => panic!("an address space torn down while another holder has it"),
        }
    }

    /// The harts that have run the space (see the field): the install paths `note` themselves into it, the shootdowns read it.
    pub fn ran_on(&self) -> &kcore::ranon::RanOn {
        &self.ran_on
    }

    /// The ASIDs the space may be cached under (see the field): the install paths `note` the tag into it, the flushes read it.
    pub fn asids(&self) -> &kcore::asid::AsidSet {
        &self.asids
    }

    /// The growth record of the process's handle table (see the field).
    pub fn handle_growth(&self) -> &Arc<kcore::handle::Growth> {
        &self.handle_growth
    }

    /// The cells of the process's handle table (see the field).
    pub fn handle_dir(&self) -> &Arc<crate::htdir::Dir> {
        &self.handle_dir
    }

    /// The process is over and its table is gone: take the directory's blocks out (retired through the epoch), so that the cell starts its next process
    /// with an empty one. Nothing else holds the directory then.
    pub fn reset_handle_dir(&self) {
        debug_assert_eq!(
            alloc::sync::Arc::strong_count(&self.handle_dir),
            1,
            "a process's table is gone before its directory is reset"
        );
        // SAFETY: the process is over and its table dropped (asserted above): no writer, and readers hold cells only inside epoch sections, which the retire respects.
        unsafe { self.handle_dir.reset() };
    }

    /// The process's attention word (see the field).
    pub fn attention(&self) -> &kcore::attention::Word {
        &self.attention
    }

    /// The page-table root of the space: fixed for its life, readable with no lock.
    pub fn root(&self) -> u64 {
        self.root
    }

    /// The value of a cell nobody else holds (a process being torn down: its threads are gone). Panics if the `Arc` is shared.
    #[allow(clippy::panic)] // INVARIANT: a process is torn down only after its threads are gone, and no syscall holds its lock then: a shared cell is a kernel bug, and the panic names it
    pub fn take(this: Arc<AsCell>) -> AddressSpace {
        match Arc::try_unwrap(this) {
            Ok(cell) => cell.lock.into_inner(),
            Err(_) => panic!("an address space torn down while another holder has it"),
        }
    }

    /// Take the lock (interrupts off while it is held; the order checker sees it).
    #[track_caller]
    pub fn lock(&self) -> Guard<'_, AddressSpace, HookMachine> {
        self.lock.lock()
    }

    /// Is this hart holding the lock?
    pub fn held(&self) -> bool {
        // (before the kernel installs its hooks there is no machine to ask: the host tests, which run one thread of control, are not asked)
        HOOKS.load(Ordering::Acquire).is_null() || self.lock.held_by_this_hart()
    }

    /// The value, for code that runs under a lock this hart took earlier. Panics if this hart does not hold it: a syscall that reaches an
    /// address space it did not lock is a bug the first run finds.
    #[track_caller]
    #[allow(clippy::mut_from_ref)] // INVARIANT: the lock is held by this hart (asserted), which is what makes the `&mut` unique; the kernel's discipline for `state()`
    pub fn held_mut(&self) -> &mut AddressSpace {
        assert!(self.held(), "an address space reached without its AS lock");
        // SAFETY: this hart holds the lock (checked above), so no other hart reaches the value. Within the hart the discipline is the
        // kernel's own for `state()`: the pure code that runs under the lock makes one reference at a time and drops it before it asks
        // for another (a reference kept across a second `held_mut` of the same cell would alias).
        unsafe { &mut *self.lock.value_ptr() }
    }

    /// The value for reading, under a lock this hart took earlier (as `held_mut`).
    #[track_caller]
    pub fn held_ref(&self) -> &AddressSpace {
        assert!(self.held(), "an address space reached without its AS lock");
        // SAFETY: this hart holds the lock, so no other hart writes the value; the caller does not keep it across a `held_mut` of the
        // same cell (the discipline of `held_mut`).
        unsafe { &*self.lock.value_ptr() }
    }

    /// Take the lock of a cell shared by `Arc`, returning a holder that keeps the cell alive and releases the lock when it is dropped.
    /// The hold is not tied to a borrow, so a syscall can keep the locks of the address spaces it touches while the pure code takes the
    /// processes out of the table as it likes.
    #[track_caller]
    pub fn hold(this: &Arc<AsCell>) -> AsHold {
        let cell = this.clone();
        let guard = cell.lock.lock();
        // SAFETY: the guard borrows `cell.lock`, which lives in the `Arc`'s heap allocation; the `Arc` is kept in the same `AsHold`, after
        // the guard, so the allocation outlives the guard (fields drop in declaration order) and never moves.
        let guard: Guard<'static, AddressSpace, HookMachine> =
            unsafe { core::mem::transmute(guard) };
        AsHold {
            _guard: guard,
            _cell: cell,
        }
    }
}

/// A held `AS` lock (see [`AsCell::hold`]): the lock is released, and then the cell let go, when this is dropped.
pub struct AsHold {
    _guard: Guard<'static, AddressSpace, HookMachine>,
    _cell: Arc<AsCell>,
}

impl AsHold {
    /// The cell (its `ran_on`, its ASIDs: what a shootdown reads).
    pub fn cell(&self) -> &Arc<AsCell> {
        &self._cell
    }

    /// The held space, for reading.
    pub fn get(&self) -> &AddressSpace {
        &self._guard
    }

    /// The held space (T214 (1)): through `&mut self`, so the borrow checker keeps it unique.
    pub fn get_mut(&mut self) -> &mut AddressSpace {
        &mut self._guard
    }

    /// The cell and the held space together (a change and then the shootdown of the harts that ran the space).
    pub fn parts(&mut self) -> (&Arc<AsCell>, &mut AddressSpace) {
        (&self._cell, &mut self._guard)
    }
}
