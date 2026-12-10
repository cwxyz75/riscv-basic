//! A process's handle table behind its `HT` lock, with the lock-free way to look a handle up (OSP3, OD276, OD319).
//!
//! * **Writers** take [`HtCell::lock`] (class `Ht`, the instance is the process id: two at once only in ascending order, [`HtCell::lock_two`]) and
//!   get the table (`kcore::handle::HandleTable`, `&mut`): insert, close, replace, a duplicate's insert, a transfer in or out, the drain at teardown, a
//!   clone's install. Every change the table makes to a slot it also writes to the slot's cell (`kcore::hview`).
//! * **Readers** call [`Lookup::get`] on the cell, which takes no lock: it enters an epoch read section ([`crate::kdomain::pin`]; they nest, so a call
//!   that is already inside one pays a count) and reads the cell the handle names. A reader on one hart and a writer on another are in no order.
//! * [`HtCell::owned_table`] is the owner's way in (`&mut self`: no other reference exists): building a process before anything can see it, the host tests'
//!   worlds. The kernel uses it for two tables: a process's first handle, built by the loader before the process can be seen (the lock cannot be taken there: the memory session is inside the ledger's gate), and **the kernel's own table**, whose writers run in a section of `OBJ0` (some inside an address-space section, where `HT` cannot be taken; `Q-KTABLE`): the section is the exclusion, and the table's readers (`Lookup`, a kernel thread's wait) read only the published cells, never the table itself. The kernel's cell is reached through a `&'static` (`user::ktable()`), so this `&mut self` is the section's claim and not the borrow checker's.

use crate::aslock::HookMachine;
use crate::{Class, Guard, Spin};
use alloc::sync::Arc;
use kcore::handle::{Entry, Growth, HandleTable};
use kcore::hview::{lookup_in, CellDir, Lookup};

/// The held `HT` lock of a table: the table, to change.
pub type HtGuard<'a> = Guard<'a, HandleTable, HookMachine>;

/// A held `HT` lock that is not tied to a borrow of its cell (see [`HtCell::hold`]): released when dropped.
pub struct HtHold {
    _guard: HtGuard<'static>,
}

/// The handle table of one process (or the kernel's own, the last instance), see the module comment.
pub struct HtCell {
    lock: Spin<HandleTable, HookMachine>,
    /// The table's identity (`HandleTable::id`), which never changes.
    id: u64,
    /// The cells the table writes and readers read (the table holds the other share).
    dir: Arc<dyn CellDir>,
}

impl HtCell {
    /// The table of process `pid` (`u32::MAX`: the kernel's own, after every process's), holding at most `limit` handles, whose slots the directory `dir` publishes. Allocates nothing.
    pub fn new(pid: u64, limit: usize, growth: Arc<Growth>, dir: Arc<crate::htdir::Dir>) -> HtCell {
        let dir: Arc<dyn CellDir> = dir;
        let table = HandleTable::with_dir(limit, growth, dir.clone());
        HtCell {
            id: table.id(),
            lock: Spin::new(Class::Ht, pid as u32, table),
            dir,
        }
    }

    /// `new` with a directory and a growth record of its own (boot, and the host tests' worlds: allocates).
    pub fn standalone(pid: u64, limit: usize) -> HtCell {
        HtCell::new(
            pid,
            limit,
            Arc::new(Growth::new()),
            Arc::new(crate::htdir::Dir::new()),
        )
    }

    /// Take the `HT` lock: the table, to change, until the guard is dropped. The order checker sees it (after `OBJ0`, before `OBJ` and `AS`).
    #[track_caller]
    pub fn lock(&self) -> HtGuard<'_> {
        self.lock.lock()
    }

    /// Take the locks of two tables, the lower process id first (the order `HT` allows two in): the guards come back in the order of the arguments. The
    /// two cells are two tables: the same one twice is a caller's bug and panics (a second take of a lock).
    #[track_caller]
    pub fn lock_two<'a>(a: &'a HtCell, b: &'a HtCell) -> (HtGuard<'a>, HtGuard<'a>) {
        if a.lock.instance() <= b.lock.instance() {
            let ga = a.lock();
            let gb = b.lock();
            (ga, gb)
        } else {
            let gb = b.lock();
            let ga = a.lock();
            (ga, gb)
        }
    }

    /// Take the lock for a stretch that is not tied to a borrow of the cell: the kernel takes a call's tables before the locks that come after `HT` (`AS`,
    /// `JOB`, the memory locks) and the pure code reaches them through [`HtCell::held_mut`]. Released when the [`HtHold`] is dropped.
    ///
    /// # Safety
    /// The cell must stay where it is, and alive, until the hold is dropped: a process's record is removed from the process table only after its
    /// threads have ended, and the call that holds its table is one of them or holds the object lock throughout, so no call removes it.
    #[track_caller]
    pub unsafe fn hold(&self) -> HtHold {
        let guard = self.lock.lock();
        // SAFETY: the caller's contract: the cell, and so the lock the guard borrows, outlives the hold.
        let guard: HtGuard<'static> = unsafe { core::mem::transmute(guard) };
        HtHold { _guard: guard }
    }

    /// The table, for code that runs under a lock this hart took earlier ([`HtCell::hold`], [`HtCell::lock`]). Panics if this hart does not hold it: a call
    /// that writes a table it did not lock is a bug the first run finds (`HT` before `AS` and the memory locks: the kernel takes it first).
    #[track_caller]
    #[allow(clippy::mut_from_ref)] // INVARIANT: the lock is held by this hart (asserted), which is what makes the `&mut` unique; the kernel's discipline for `held_mut` of `AsCell`
    pub fn held_mut(&self) -> &mut HandleTable {
        assert!(self.held(), "a handle table reached without its HT lock");
        // SAFETY: this hart holds the lock (checked above), so no other hart reaches the table. Within the hart the pure code makes one reference at a time and
        // drops it before it asks for another (a reference kept across a second `held_mut` of the same cell would alias). Readers never touch the table: they
        // read the cells (`Lookup`).
        unsafe { &mut *self.lock.value_ptr() }
    }

    /// The table, to read, under a lock this hart took earlier (as `held_mut`).
    #[track_caller]
    pub fn held_ref(&self) -> &HandleTable {
        assert!(self.held(), "a handle table reached without its HT lock");
        // SAFETY: as `held_mut`: this hart holds the lock, and the caller keeps no reference across a `held_mut` of the same cell.
        unsafe { &*self.lock.value_ptr() }
    }

    /// Read the table with its lock: the one this hart already holds, or one taken for the stretch (the sweep and the invariant walks read every process's
    /// table from a safe point, which holds none of them). Not for a stretch that holds a table of a higher process id.
    #[track_caller]
    pub fn with_table<R>(&self, f: impl FnOnce(&HandleTable) -> R) -> R {
        if self.held() {
            f(self.held_ref())
        } else {
            f(&self.lock())
        }
    }

    /// Change the table with its lock: the one this hart already holds, or one taken for the stretch (the end of a call's settling of the table's growth, which
    /// the call may or may not have locked). The closure must not take a lock that comes before `HT` in the order (`OBJ0` is the only one).
    #[track_caller]
    pub fn with_table_mut<R>(&self, f: impl FnOnce(&mut HandleTable) -> R) -> R {
        if self.held() {
            f(self.held_mut())
        } else {
            f(&mut self.lock())
        }
    }

    /// The table, through `&mut self`: no lock, because no one else has a reference (see the module comment).
    pub fn owned_table(&mut self) -> &mut HandleTable {
        self.lock.get_mut()
    }

    /// Does this hart hold the table's lock? (Before the kernel installs its hooks there is no machine to ask: the host tests, which run one thread of
    /// control, are not asked.)
    pub fn held(&self) -> bool {
        !crate::aslock::hooks_installed() || self.lock.held_by_this_hart()
    }

    /// Does this hart hold the table's lock, on a machine that has installed its hooks? (`held` without its host-test answer: the host tests, which take no
    /// lock for real, are told no, and so look handles up through the cells as a reader without the lock does.)
    #[inline]
    pub fn locked_here(&self) -> bool {
        crate::aslock::hooks_installed() && self.lock.held_by_this_hart()
    }

    /// The entry of a live handle, for a caller that holds the table's lock: read from the table itself, with no epoch section (no writer can change the
    /// table meanwhile). A caller that does not hold it after all gets the lock-free lookup ([`Lookup::get`]): the same answer, at its cost.
    #[inline]
    pub fn get_locked(&self, h: abi::Handle) -> Result<Entry, abi::status::Status> {
        if self.lock.held_by_this_hart() {
            // SAFETY: this hart holds the lock (checked just above), so no other hart writes the table; the reference lives for this one read, and the
            // caller, which reaches the table's `&mut` only through `held_mut` in calls of its own, holds none across this one (it has `&self` here).
            unsafe { &*self.lock.value_ptr() }.get(h)
        } else {
            Lookup::get(self, h)
        }
    }

    /// Name the table's process (the lock's instance): before anything else can see the table, which is why it takes `&mut self`.
    pub fn set_pid(&mut self, pid: u64) {
        self.lock.set_instance(pid as u32);
    }

    /// The process id (the lock's instance).
    pub fn pid(&self) -> u32 {
        self.lock.instance()
    }
}

impl Lookup for HtCell {
    /// The entry of a live handle, with no lock: an epoch read section around one read of the handle's cell.
    fn get(&self, h: abi::Handle) -> Result<Entry, abi::status::Status> {
        let _section = crate::kdomain::pin();
        lookup_in(&*self.dir, h)
    }

    fn id(&self) -> u64 {
        self.id
    }
}
