//! The address spaces a section of a call holds (T335 slice B, SCHED-SMP-SPEC amendment of 2026-12-04 (a), T214 (1)). A call that names a process
//! resolves its handle(s) to the process id(s) first, under the object lock and before any `AS` lock ([`call_spaces`], with the lookup and the rights
//! the call itself uses); then the spaces it needs are locked, the lower process id first ([`Spaces::lock`]); then the call runs (and resolves again: it
//! cannot differ while the object lock is held), reaching each space through the holds it was given ([`Spaces::get_mut`], which hands the space out
//! through `AsHold::get_mut(&mut self)`, so the borrow checker sees one holder per space). Nothing in `ksys` reaches a space through
//! `AsCell::held_mut`.
//!
//! [`SpaceNeed::Every`] (every process's space, ascending) stays only for the calls not yet moved (a SNAPSHOT's write-protect walk, a pager's supply
//! and writeback, the shared-PI owner, the copy-on-write sync: T335 slices C to E), and goes with them (slice F).

use crate::ProcTable;
use abi::rights::{kind, Need, ProcessRights, Rights};
use abi::status::Status;
use abi::syscall as nr;
use abi::Handle;
use alloc::sync::Arc;
use alloc::vec::Vec;
use kcore::aspace::AddressSpace;
use kcore::ipc::{self, Kobjs};
use klock::aslock::{AsCell, AsHold};

/// The address spaces a section holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpaceNeed {
    /// None (the call touches no space).
    None,
    /// One process's.
    One(u64),
    /// Two processes' (a source and a target), the lower id taken first; equal ids are one.
    Pair(u64, u64),
    /// Every process's, ascending (the rows of T335 section 1 not yet moved).
    Every,
}

/// The spaces the section of call `n` (arguments `a`, caller `me`) that resolves its handles holds (T335 section 3 (2)): the process(es) its handle(s)
/// name, resolved here with the call's own lookup and rights. Reads the handle tables and the process table only (the object lock is held; no `AS`).
/// A handle that does not resolve holds the caller's space alone: the call refuses it with the same lookup, before it reaches a space.
///
/// | Call | Spaces |
/// |---|---|
/// | `process_map` (and REPLACE's begin and end), `process_unmap`, `process_protect`, `process_map_info` (its first section) | the target |
/// | `process_clone_region` SHARE | the source and the target |
/// | `process_clone_region` SNAPSHOT, `vmo_create_child` SNAPSHOT | every space (the write-protect walk: ASC3) |
/// | `vmo_create_child` PRIVATE, `process_self`, `process_clone_handles`, `process_sync_icache`, `memory_pressure_create`, `resource_swap` | none |
/// | `object_get_info`, `object_set_name` | the caller's (the answer is copied out) |
///
/// `process_start` and `thread_spawn` copy their record in first, holding the caller's space alone, then hold the target's: [`start_target`] and
/// [`spawn_target`] resolve the target. Any other call: every space.
pub fn call_spaces(objs: &Kobjs, procs: &ProcTable, me: u64, n: usize, a: &[u64; 6]) -> SpaceNeed {
    let target = |h: u64, rights: ProcessRights| -> SpaceNeed {
        match resolve(objs, procs, me, h, rights) {
            Ok(t) => SpaceNeed::One(t),
            Err(_) => SpaceNeed::One(me),
        }
    };
    match n {
        nr::PROCESS_MAP | nr::PROCESS_UNMAP | nr::PROCESS_PROTECT => {
            target(a[0], ProcessRights::MAP_INTO)
        }
        nr::PROCESS_MAP_INFO => match resolve(objs, procs, me, a[0], Rights::INSPECT) {
            Ok(t) => SpaceNeed::One(t),
            Err(_) => SpaceNeed::One(me),
        },
        nr::PROCESS_CLONE_REGION => {
            if a[3] == abi::clone_mode::SNAPSHOT {
                return SpaceNeed::Every;
            }
            let source = resolve(objs, procs, me, a[0], ProcessRights::CLONE_FROM);
            let dest = resolve(objs, procs, me, a[1], ProcessRights::MAP_INTO);
            match (source, dest) {
                (Ok(s), Ok(t)) => SpaceNeed::Pair(s, t),
                _ => SpaceNeed::One(me),
            }
        }
        nr::VMO_CREATE_CHILD => {
            if a[4] == abi::child_flags::SNAPSHOT {
                SpaceNeed::Every
            } else {
                SpaceNeed::None
            }
        }
        nr::PROCESS_SELF
        | nr::MEMORY_PRESSURE_CREATE
        | nr::RESOURCE_SWAP
        | nr::PROCESS_CLONE_HANDLES
        | nr::PROCESS_SYNC_ICACHE => SpaceNeed::None,
        nr::OBJECT_GET_INFO | nr::OBJECT_SET_NAME => SpaceNeed::One(me),
        _ => SpaceNeed::Every,
    }
}

/// The process `process_start`'s handle `h` names (START), or `None` (the call refuses it with the same lookup).
pub fn start_target(objs: &Kobjs, procs: &ProcTable, me: u64, h: u64) -> Option<u64> {
    resolve(objs, procs, me, h, ProcessRights::START).ok()
}

/// The process `thread_spawn`'s handle `h` names (THREADS), or `None` (the call refuses it with the same lookup).
pub fn spawn_target(objs: &Kobjs, procs: &ProcTable, me: u64, h: u64) -> Option<u64> {
    resolve(objs, procs, me, h, ProcessRights::THREADS).ok()
}

/// Process `pid`'s space, locked (nothing when there is no such process).
#[track_caller]
fn hold(procs: &ProcTable, pid: u64) -> Option<Held> {
    procs.get(&pid).map(|p| (pid, AsCell::hold(&p.aspace)))
}

/// The process the caller's handle `h` names with `rights` (`ipc::process_of`, the lookup every call that names a process makes).
fn resolve(
    objs: &Kobjs,
    procs: &ProcTable,
    me: u64,
    h: u64,
    rights: impl Into<Need<kind::Process>>,
) -> Result<u64, Status> {
    let caller = procs.get(&me).ok_or(Status::BadState)?;
    let (_, pid, _, _) = ipc::process_of(objs, &caller.handles, Handle(h), rights)?;
    Ok(pid)
}

/// One held space: the process id (the process table's key) and the hold.
pub type Held = (u64, AsHold);

/// The `AS` locks a section holds, released when this is dropped (the last taken first: the order the checker and the saved interrupt states
/// expect). One or two are held inline (no allocation); every space ([`SpaceNeed::Every`]) is a vector the caller provides (the kernel's is made at
/// boot, KT9).
pub struct Spaces {
    first: Option<Held>,
    second: Option<Held>,
    many: Vec<Held>,
}

impl Drop for Spaces {
    fn drop(&mut self) {
        self.release();
    }
}

impl Default for Spaces {
    fn default() -> Self {
        Spaces::none()
    }
}

impl Spaces {
    /// No space.
    pub fn none() -> Spaces {
        Spaces {
            first: None,
            second: None,
            many: Vec::new(),
        }
    }

    /// Process `pid`'s space (nothing when there is no such process). Allocates nothing.
    #[track_caller]
    pub fn one(procs: &ProcTable, pid: u64) -> Spaces {
        let mut s = Spaces::none();
        s.first = hold(procs, pid);
        s
    }

    /// Two processes' spaces, the lower id first; equal ids take one (SCHED-SMP-SPEC amendment of 2026-12-04 (a)). A process that is absent is
    /// left out. Allocates nothing.
    #[track_caller]
    pub fn pair(procs: &ProcTable, a: u64, b: u64) -> Spaces {
        if a == b {
            return Spaces::one(procs, a);
        }
        let (lo, hi) = if a < b { (a, b) } else { (b, a) };
        let mut s = Spaces::none();
        s.first = hold(procs, lo);
        s.second = hold(procs, hi);
        s
    }

    /// Every process's space, ascending, in `many` (empty, with room for every process: reserved by the caller, or `NoMemory` here and `many` is
    /// given back through `Err`).
    #[track_caller]
    #[allow(clippy::result_large_err)] // (the vector is given back whole: the kernel's is its boot-time scratch, KT9)
    pub fn every_in(procs: &ProcTable, mut many: Vec<Held>) -> Result<Spaces, Vec<Held>> {
        if many.try_reserve_exact(procs.len()).is_err() {
            return Err(many);
        }
        many.extend(procs.iter().map(|(&pid, p)| (pid, AsCell::hold(&p.aspace))));
        let mut s = Spaces::none();
        s.many = many;
        Ok(s)
    }

    /// Every process's space, ascending, in a vector made here (the host tests). `NoMemory` when it cannot be made.
    #[track_caller]
    pub fn every(procs: &ProcTable) -> Result<Spaces, Status> {
        Spaces::every_in(procs, Vec::new()).map_err(|_| Status::NoMemory)
    }

    /// The spaces `need` names (`Every` in a vector made here: the host tests; the kernel passes its scratch to [`Spaces::every_in`]).
    #[track_caller]
    pub fn lock(procs: &ProcTable, need: SpaceNeed) -> Result<Spaces, Status> {
        Ok(match need {
            SpaceNeed::None => Spaces::none(),
            SpaceNeed::One(p) => Spaces::one(procs, p),
            SpaceNeed::Pair(a, b) => Spaces::pair(procs, a, b),
            SpaceNeed::Every => Spaces::every(procs)?,
        })
    }

    /// Release every lock held (the last taken first) and give back the vector `every_in` was given, empty (the kernel puts its scratch back).
    pub fn release(&mut self) -> Vec<Held> {
        while let Some(h) = self.many.pop() {
            drop(h);
        }
        drop(self.second.take());
        drop(self.first.take());
        core::mem::take(&mut self.many)
    }

    /// The process ids whose spaces are held, ascending (the order they were taken in).
    pub fn pids(&self) -> Vec<u64> {
        self.iter().map(|h| h.0).collect()
    }

    /// Is process `pid`'s space held?
    pub fn holds(&self, pid: u64) -> bool {
        self.iter().any(|h| h.0 == pid)
    }

    fn iter(&self) -> impl Iterator<Item = &Held> {
        self.first
            .iter()
            .chain(self.second.iter())
            .chain(self.many.iter())
    }

    fn iter_mut(&mut self) -> impl Iterator<Item = &mut Held> {
        self.first
            .iter_mut()
            .chain(self.second.iter_mut())
            .chain(self.many.iter_mut())
    }

    #[track_caller]
    #[inline(never)] // (KT13: the search stays out of its callers' frames)
    #[allow(clippy::panic)] // INVARIANT: a call reaches only the spaces `call_spaces` named for it, which its section locked; a space reached without its lock is a kernel bug the first run finds (as `AsCell::held_mut`'s assertion was)
    fn hold_mut(&mut self, pid: u64) -> &mut AsHold {
        match self.iter_mut().find(|h| h.0 == pid) {
            Some(h) => &mut h.1,
            None => panic!("the address space of process {pid} reached without its AS lock"),
        }
    }

    /// Process `pid`'s held space. Panics when the section does not hold it (a kernel bug: see [`call_spaces`]).
    #[track_caller]
    pub fn get_mut(&mut self, pid: u64) -> &mut AddressSpace {
        self.hold_mut(pid).get_mut()
    }

    /// Process `pid`'s held space, for reading. Panics as [`Spaces::get_mut`].
    #[track_caller]
    #[inline(never)] // (KT13, as `hold_mut`)
    #[allow(clippy::panic)] // INVARIANT: as `hold_mut`
    pub fn get(&self, pid: u64) -> &AddressSpace {
        match self.iter().find(|h| h.0 == pid) {
            Some(h) => h.1.get(),
            None => panic!("the address space of process {pid} reached without its AS lock"),
        }
    }

    /// Process `pid`'s cell and held space (a change, then the shootdown of the harts that ran it). Panics as [`Spaces::get_mut`].
    #[track_caller]
    pub fn parts(&mut self, pid: u64) -> (&Arc<AsCell>, &mut AddressSpace) {
        self.hold_mut(pid).parts()
    }

    /// Two different processes' held spaces at once (a clone's source and target). Panics as [`Spaces::get_mut`], and when `a == b`.
    #[track_caller]
    #[allow(clippy::panic)] // INVARIANT: as `hold_mut`; the callers pass two different processes
    pub fn two_mut(&mut self, a: u64, b: u64) -> (&mut AddressSpace, &mut AddressSpace) {
        assert!(a != b, "two_mut of one space");
        let mut x = None;
        let mut y = None;
        for h in self.iter_mut() {
            if h.0 == a {
                x = Some(&mut h.1);
            } else if h.0 == b {
                y = Some(&mut h.1);
            }
        }
        match (x, y) {
            (Some(x), Some(y)) => (x.get_mut(), y.get_mut()),
            _ => {
                panic!("the address spaces of processes {a} and {b} reached without their AS locks")
            }
        }
    }

    /// Every held space, for reading, ascending (as [`Spaces::each_mut`]).
    pub fn each(&self) -> impl Iterator<Item = &AddressSpace> {
        self.iter().map(|h| h.1.get())
    }

    /// Every held space with its cell, ascending (the walks of the calls not yet moved hold every space: [`SpaceNeed::Every`]).
    pub fn each_mut(&mut self) -> impl Iterator<Item = (&Arc<AsCell>, &mut AddressSpace)> {
        self.iter_mut().map(|h| h.1.parts())
    }
}
