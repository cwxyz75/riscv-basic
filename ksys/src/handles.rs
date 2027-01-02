//! The handle table of the calling process, as a call sees it (OSP3, OD276, OD319).
//!
//! Looking a handle up takes no lock (`kcore::hview::Lookup`: the cells of the table, inside an epoch read section). Changing the table needs the process's
//! `HT` lock, which the **kernel takes before the call** and before the locks that come after it in the order (`AS`, `JOB`, the memory locks), for every call
//! that can change the caller's table, and for a call that moves handles into a second process's table, both, the lower process id first
//! ([`call_tables`]): the call reaches the table it holds through [`Handles::table`], which panics if this hart does not hold the lock (the first run of a
//! call that is not classified right finds it, as for the address spaces).
//!
//! A host test that owns its table alone wraps it with [`Handles::exclusive`]: nothing else can reach it, so there is no lock to take. The kernel never
//! does (`scripts/check_docs.py`).

use abi::status::Status;
use abi::syscall as nr;
use abi::Handle;
use kcore::handle::{Entry, HandleTable};
use kcore::hview::Lookup;
use klock::htcell::HtCell;

enum Backing<'a> {
    /// A process's table behind its lock, which this hart does not hold: lookups read the cells, in an epoch section.
    Cell(&'a HtCell),
    /// A process's table behind its lock, which this hart holds for the whole call (the kernel took it before the call, `call_tables`): lookups read the
    /// table itself, with no epoch section.
    Locked(&'a HtCell),
    /// A table nothing else reaches (the host tests').
    Exclusive(&'a mut HandleTable),
}

/// The calling process's handle table, for one call (see the module comment).
pub struct Handles<'a>(Backing<'a>);

impl<'a> Handles<'a> {
    /// A process's table (its lock held by this hart when the call changes it, none when it only looks handles up). Whether the lock is held is asked
    /// once, here: a lock the kernel took for the call is held until the call ends, which this outlives not.
    #[inline]
    pub fn new(cell: &'a HtCell) -> Handles<'a> {
        if cell.locked_here() {
            Handles(Backing::Locked(cell))
        } else {
            Handles(Backing::Cell(cell))
        }
    }

    /// A table the caller owns alone (a host test's world): changes need no lock.
    pub fn exclusive(table: &'a mut HandleTable) -> Handles<'a> {
        Handles(Backing::Exclusive(table))
    }

    /// Change the table in a stretch of its own: its `HT` lock is taken for `f` alone (or is the one this hart holds already, for a call the kernel locked before it ran), so a
    /// call that looks handles up and takes no table until it makes a handle (the device calls, ODV3) holds `HT` over no more than `f`. `f` must take no lock that comes before
    /// `HT` in the order (`COLLECTOR`), and none of the interrupt table's or the IOMMU's (they come after it, and a call keeps them out of the table's stretch).
    #[inline]
    #[track_caller]
    pub fn with_table_mut<R>(&mut self, f: impl FnOnce(&mut HandleTable) -> R) -> R {
        // (the host's lock oracle: counted, and never inside a hold of the interrupt table; nothing in a kernel build)
        kcore::order::ht_take();
        match &mut self.0 {
            Backing::Cell(cell) | Backing::Locked(cell) => cell.with_table_mut(f),
            Backing::Exclusive(t) => f(t),
        }
    }

    /// The table, to change (and to read what only its writer knows: the room, the slot count). `HT` must be held (see the module comment).
    #[inline]
    #[track_caller]
    pub fn table(&mut self) -> &mut HandleTable {
        match &mut self.0 {
            Backing::Cell(cell) | Backing::Locked(cell) => cell.held_mut(),
            Backing::Exclusive(t) => t,
        }
    }
}

impl Lookup for Handles<'_> {
    #[inline]
    fn get(&self, h: Handle) -> Result<Entry, Status> {
        match &self.0 {
            Backing::Cell(cell) => cell.get(h),
            Backing::Locked(cell) => cell.get_locked(h),
            Backing::Exclusive(t) => Lookup::get(&**t, h),
        }
    }

    #[inline]
    fn id(&self) -> u64 {
        match &self.0 {
            Backing::Cell(cell) | Backing::Locked(cell) => cell.id(),
            Backing::Exclusive(t) => t.id(),
        }
    }
}

/// The handle tables a call holds the locks of (`HT`) before it runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TableNeed {
    /// None: the call only looks handles up (no lock is taken).
    None,
    /// One process's table (the caller's, for nearly every call).
    One(u64),
    /// Two processes' tables, the lower id first; equal ids are one (`process_start`: the caller's and the target's; `process_clone_handles`: the source's
    /// and the target's).
    Pair(u64, u64),
}

/// The calls that only look handles up and change no table: nothing is locked for them, and one that reached for a table would panic at its first run.
/// (`handle_close`, `handle_duplicate`, `handle_replace`, every call that makes an object or reads a message with handles, and the rest all change the table, or may.)
#[inline]
pub fn reads_handles_only(n: usize) -> bool {
    matches!(
        n,
        nr::OBJECT_SIGNALS
            | nr::CHANNEL_SET_CAPACITY
            | nr::SOCKET_SET_CAPACITY
            | nr::SOCKET_SET_WATERMARK
            | nr::OBJECT_SIGNAL
            | nr::OBJECT_SIGNAL_PEER
            | nr::SOCKET_SHUTDOWN
            | nr::TIMER_CANCEL
            | nr::CLOCK_SET
            | nr::TIMER_TAKE
    )
}

/// The tables the call `n` (arguments `a`, caller `me`) reaches, resolved before any lock of the call is taken (the handle
/// tables and the process table are only read, which takes no lock): a call that names a process to put handles into (`process_start`) holds that
/// process's table and the caller's, `process_clone_handles` the source's and the target's (the caller's is only looked up in), every other call the
/// caller's. A handle that does not resolve holds the caller's alone: the call refuses it with the same lookup.
pub fn call_tables(
    objs: &kcore::object::Registry<kcore::ipc::KObj>,
    procs: &crate::ProcTable,
    me: u64,
    n: usize,
    a: &[u64; 6],
) -> TableNeed {
    if reads_handles_only(n) {
        return TableNeed::None;
    }
    match n {
        nr::PROCESS_START => match crate::start_target(objs, procs, me, a[0]) {
            Some(t) => TableNeed::Pair(me, t),
            None => TableNeed::One(me),
        },
        nr::PROCESS_CLONE_HANDLES => {
            match (
                crate::clone_source(objs, procs, me, a[0]),
                crate::start_target(objs, procs, me, a[1]),
            ) {
                (Some(s), Some(t)) => TableNeed::Pair(s, t),
                _ => TableNeed::One(me),
            }
        }
        _ => TableNeed::One(me),
    }
}
