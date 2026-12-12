//! The address spaces a section of a call holds (T335 slice B, SCHED-SMP-SPEC amendment of 2026-12-04 (a), T214 (1)). A call that names a process
//! resolves its handle(s) to the process id(s) first, under the object lock and before any `AS` lock ([`call_spaces`], with the lookup and the rights
//! the call itself uses); then the spaces it needs are locked, the lower process id first ([`Spaces::lock`]); then the call runs (and resolves again: it
//! cannot differ while the object lock is held), reaching each space through the holds it was given ([`Spaces::get_mut`], which hands the space out
//! through `AsHold::get_mut(&mut self)`, so the borrow checker sees one holder per space). Nothing in `ksys` reaches a space through
//! `AsCell::held_mut`.
//!
//! No call takes every process's space (T335 slice F, OD287): a section holds none, one or two, and the walks over a VMO's mappings (a SNAPSHOT's, a pager's
//! supply and writeback, a copy's sync) take one space at a time (`crate::walks`, slices C and E). The order checker allows two `AS` locks at once.

use crate::ProcTable;
use abi::rights::{kind, Need, ProcessRights, Rights};
use abi::status::Status;
use abi::syscall as nr;
use abi::Handle;
use alloc::boxed::Box;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::cell::OnceCell;
use kcore::aspace::AddressSpace;
use kcore::ipc::{self};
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
}

/// The spaces the section of call `n` (arguments `a`, caller `me`) that resolves its handles holds (T335 section 3 (2)): the process(es) its handle(s)
/// name, resolved here with the call's own lookup and rights. Reads the handle tables and the process table only (the object lock is held; no `AS`).
/// A handle that does not resolve holds the caller's space alone: the call refuses it with the same lookup, before it reaches a space.
///
/// | Call | Spaces |
/// |---|---|
/// | `process_map` (and REPLACE's begin and end), `process_unmap`, `process_protect`, `process_map_info` (its first section) | the target |
/// | `process_clone_region` SHARE or SNAPSHOT | the source and the target (a SNAPSHOT's write-protect of the source's mappings is a walk after the section, a space at a time: `crate::walks`) |
/// | `vmo_create_child` PRIVATE or SNAPSHOT (its walk after the section, as above), `process_self`, `process_clone_handles`, `process_sync_icache`, `memory_pressure_create`, `resource_swap` | none |
/// | `object_get_info`, `object_set_name` | the caller's (the answer is copied out) |
///
/// `process_start` and `thread_spawn` copy their record in first, holding the caller's space alone, then hold the target's: [`start_target`] and
/// [`spawn_target`] resolve the target. Any other call: none (a call that reaches a space must be named here: the first run of one that is not panics in
/// `Spaces::get_mut`, as every space reached without its lock does).
pub fn call_spaces(
    objs: &kcore::object::Registry<kcore::ipc::KObj>,
    procs: &ProcTable,
    me: u64,
    n: usize,
    a: &[u64; 6],
) -> SpaceNeed {
    match procs.get(&me) {
        Some(caller) => call_spaces_with(objs, &caller.handles, me, n, a),
        None => call_spaces_with(objs, &NoTable, me, n, a),
    }
}

/// A caller with no table (it is not in the process table): every lookup is BAD_HANDLE, so the call holds its own space and refuses.
struct NoTable;

impl kcore::hview::Lookup for NoTable {
    fn get(&self, _: Handle) -> Result<kcore::handle::Entry, Status> {
        Err(Status::BadHandle)
    }
    fn id(&self) -> u64 {
        0
    }
}

/// [`call_spaces`] over the caller's handle table `handles` (OMM3: the memory calls resolve with no `OBJ0`, the caller's table found through its process's
/// header, and each lookup an epoch read of the table's cells: OD276).
pub fn call_spaces_with(
    objs: &kcore::object::Registry<kcore::ipc::KObj>,
    handles: &dyn kcore::hview::Lookup,
    me: u64,
    n: usize,
    a: &[u64; 6],
) -> SpaceNeed {
    let resolve = |h: u64, rights: ProcessRights| -> Result<u64, Status> {
        ipc::process_of(objs, handles, Handle(h), rights).map(|(_, pid, _, _)| pid)
    };
    let target = |h: u64, rights: ProcessRights| -> SpaceNeed {
        match resolve(h, rights) {
            Ok(t) => SpaceNeed::One(t),
            Err(_) => SpaceNeed::One(me),
        }
    };
    match n {
        nr::PROCESS_MAP | nr::PROCESS_UNMAP | nr::PROCESS_PROTECT => {
            target(a[0], ProcessRights::MAP_INTO)
        }
        nr::PROCESS_MAP_INFO => match ipc::process_of(objs, handles, Handle(a[0]), Rights::INSPECT)
        {
            Ok((_, t, _, _)) => SpaceNeed::One(t),
            Err(_) => SpaceNeed::One(me),
        },
        nr::PROCESS_CLONE_REGION => {
            // (SNAPSHOT too: its write-protect of the source's other mappers is a walk a space at a time after the call's section, T335 C)
            let source = resolve(a[0], ProcessRights::CLONE_FROM);
            let dest = resolve(a[1], ProcessRights::MAP_INTO);
            match (source, dest) {
                (Ok(s), Ok(t)) => SpaceNeed::Pair(s, t),
                _ => SpaceNeed::One(me),
            }
        }
        // (PRIVATE and SNAPSHOT: a SNAPSHOT's write-protect is a walk a space at a time after the call's section, T335 C)
        nr::VMO_CREATE_CHILD => SpaceNeed::None,
        nr::PROCESS_SELF
        | nr::MEMORY_PRESSURE_CREATE
        | nr::RESOURCE_SWAP
        | nr::PROCESS_CLONE_HANDLES
        | nr::PROCESS_SYNC_ICACHE => SpaceNeed::None,
        nr::OBJECT_GET_INFO | nr::OBJECT_SET_NAME => SpaceNeed::One(me),
        _ => SpaceNeed::None,
    }
}

/// The process `process_start`'s handle `h` names (START), or `None` (the call refuses it with the same lookup).
pub fn start_target(
    objs: &kcore::object::Registry<kcore::ipc::KObj>,
    procs: &ProcTable,
    me: u64,
    h: u64,
) -> Option<u64> {
    resolve(objs, procs, me, h, ProcessRights::START).ok()
}

/// The process `process_clone_handles`'s source handle `h` names (CLONE_FROM), or `None`.
pub fn clone_source(
    objs: &kcore::object::Registry<kcore::ipc::KObj>,
    procs: &ProcTable,
    me: u64,
    h: u64,
) -> Option<u64> {
    resolve(objs, procs, me, h, ProcessRights::CLONE_FROM).ok()
}

/// The process `thread_spawn`'s handle `h` names (THREADS), or `None` (the call refuses it with the same lookup).
pub fn spawn_target(
    objs: &kcore::object::Registry<kcore::ipc::KObj>,
    procs: &ProcTable,
    me: u64,
    h: u64,
) -> Option<u64> {
    resolve(objs, procs, me, h, ProcessRights::THREADS).ok()
}

/// Who says whether process `pid` is in the table, for a walk's visit (OSP5 item 3, INVARIANTS PT2): the full path's table (`ProcTable`, under the
/// object lock), or the kernel's index read with no lock (`user::Index`). A visit asks after it took the owner's `AS` lock: a process the answer
/// finds there is torn down only after that lock goes (its teardown's take holds the space after the remove).
pub trait Owners {
    /// Is process `pid` in the table?
    fn present(&self, pid: u64) -> bool;
}

impl Owners for ProcTable {
    fn present(&self, pid: u64) -> bool {
        self.contains_key(&pid)
    }
}

/// What a memory call reads of a process other than through its handles (OMM3, OD276, PT2): whether it is in the table, its job (immutable: the process's
/// header) and a walker's share of its address-space cell. The full path's table (`ProcTable`, under the object lock: the host tests), or the kernel's
/// index read with no lock (`user::Index`, each answer an epoch read of the process's header).
pub trait Procs: Owners {
    /// The job process `pid` is charged to (`None`: not in the table).
    fn job_of(&self, pid: u64) -> Option<kcore::job::JobId>;
    /// A share of process `pid`'s address-space cell (`None`: not in the table). Hold it for a section, never across a sleep.
    fn space_of(&self, pid: u64) -> Option<Arc<AsCell>>;
}

impl Procs for ProcTable {
    fn job_of(&self, pid: u64) -> Option<kcore::job::JobId> {
        self.get(&pid).map(|p| p.job)
    }
    fn space_of(&self, pid: u64) -> Option<Arc<AsCell>> {
        self.get(&pid).map(|p| Arc::clone(&p.aspace))
    }
}

/// Process `pid`'s space, not yet locked (nothing when there is no such process).
fn cell(procs: &ProcTable, pid: u64) -> Option<Want> {
    procs.get(&pid).map(|p| (pid, Arc::clone(&p.aspace)))
}

/// The process the caller's handle `h` names with `rights` (`ipc::process_of`, the lookup every call that names a process makes).
fn resolve(
    objs: &kcore::object::Registry<kcore::ipc::KObj>,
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

/// One space a section will hold: the process id and its cell.
type Want = (u64, Arc<AsCell>);

/// The spaces [`Spaces::every`] names, and their holds while held.
struct Many {
    want: Vec<Want>,
    held: OnceCell<Vec<Held>>,
}

/// The `AS` locks a section holds, released when this is dropped (the last taken first: the order the checker and the saved interrupt states
/// expect). One or two, held inline: no allocation, and the checker's limit (`klock::Class::As`). The host tests' worlds may hold more
/// ([`Spaces::every`]); the kernel never does.
///
/// **Taken at the first reach** (OSP4 part 2: `AS` comes after the object locks). [`Spaces::one`] and [`Spaces::pair`] name the spaces and take no lock;
/// the first reach of any of them ([`Spaces::get`], [`Spaces::get_mut`], ...) takes them all, the lower id first, so a call resolves its handles
/// (object locks) before it touches a space. [`Spaces::release`] lets them go before a later object take; a later reach takes them again.
pub struct Spaces {
    want: [Option<Want>; 2],
    first: OnceCell<Held>,
    second: OnceCell<Held>,
    /// The spaces [`Spaces::every`] names, and their holds while held (boxed: the kernel never names them, and a section's frame stays small).
    many: Option<Box<Many>>,
    /// The host's order oracle's mark of the holds (`kcore::order`), while any is held.
    mark: OnceCell<kcore::order::Hold>,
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
            want: [None, None],
            first: OnceCell::new(),
            second: OnceCell::new(),
            many: None,
            mark: OnceCell::new(),
        }
    }

    /// Process `pid`'s space (nothing when there is no such process), taken at its first reach. Allocates nothing.
    pub fn one(procs: &ProcTable, pid: u64) -> Spaces {
        let mut s = Spaces::none();
        s.want[0] = cell(procs, pid);
        s
    }

    /// The space of cell `cell` alone (the caller's own, whose cell its section has: `Ctx::aspace`), taken at its first reach. It is named as process
    /// 0's: a section that has it reaches it as its only space (`SpaceAt::space`).
    pub fn of_cell(cell: &Arc<AsCell>) -> Spaces {
        let mut s = Spaces::none();
        s.want[0] = Some((0, Arc::clone(cell)));
        s
    }

    /// The spaces of the cells `want` names (each a process id and a share of its cell, found by the caller: the kernel's lock-free lookup,
    /// `user::proc_space`, INVARIANTS PT2), the lower id first; taken at the first reach. Allocates nothing.
    pub fn of_cells(want: [Option<(u64, Arc<AsCell>)>; 2]) -> Spaces {
        let mut s = Spaces::none();
        s.want = match want {
            [Some(a), Some(b)] if b.0 < a.0 => [Some(b), Some(a)],
            [Some(a), Some(b)] if a.0 == b.0 => [Some(a), None],
            w => w,
        };
        s
    }

    /// Two processes' spaces, the lower id first; equal ids take one (SCHED-SMP-SPEC amendment of 2026-12-04 (a)). A process that is absent is
    /// left out. Taken at the first reach. Allocates nothing.
    pub fn pair(procs: &ProcTable, a: u64, b: u64) -> Spaces {
        if a == b {
            return Spaces::one(procs, a);
        }
        let (lo, hi) = if a < b { (a, b) } else { (b, a) };
        let mut s = Spaces::none();
        s.want = [cell(procs, lo), cell(procs, hi)];
        s
    }

    /// Every process's space, ascending, taken at the first reach (the host tests only: a test world has a few processes and no order checker; the kernel's calls
    /// hold at most two, `klock::Class::As`). `NoMemory` when the list cannot be made.
    #[track_caller]
    pub fn every(procs: &ProcTable) -> Result<Spaces, Status> {
        let mut many = Vec::new();
        many.try_reserve_exact(procs.len())
            .map_err(|_| Status::NoMemory)?;
        many.extend(procs.iter().map(|(&pid, p)| (pid, Arc::clone(&p.aspace))));
        let mut s = Spaces::none();
        s.many = Some(Box::new(Many {
            want: many,
            held: OnceCell::new(),
        }));
        Ok(s)
    }

    /// The spaces of the cells `all` names, ascending, taken at the first reach (a negative control's: more than the checker allows).
    pub fn of_many(mut all: Vec<(u64, Arc<AsCell>)>) -> Spaces {
        all.sort_by_key(|w| w.0);
        let mut s = Spaces::none();
        s.many = Some(Box::new(Many {
            want: all,
            held: OnceCell::new(),
        }));
        s
    }

    /// The spaces `need` names.
    pub fn lock(procs: &ProcTable, need: SpaceNeed) -> Result<Spaces, Status> {
        Ok(match need {
            SpaceNeed::None => Spaces::none(),
            SpaceNeed::One(p) => Spaces::one(procs, p),
            SpaceNeed::Pair(a, b) => Spaces::pair(procs, a, b),
        })
    }

    /// Take the named spaces' locks if they are not held: every one at once, the lower id first.
    #[track_caller]
    fn take(&self) {
        let [a, b] = &self.want;
        if a.is_none() && b.is_none() && self.many.is_none() {
            return;
        }
        if self.mark.get().is_some() {
            return;
        }
        kcore::order::check_take(kcore::order::After::As);
        let _ = self.mark.set(kcore::order::hold(kcore::order::After::As));
        if let Some((pid, c)) = a {
            let _ = self.first.set((*pid, AsCell::hold(c)));
        }
        if let Some((pid, c)) = b {
            let _ = self.second.set((*pid, AsCell::hold(c)));
        }
        if let Some(m) = &self.many {
            let _ = m.held.set(
                m.want
                    .iter()
                    .map(|(pid, c)| (*pid, AsCell::hold(c)))
                    .collect(),
            );
        }
    }

    /// Are the named spaces' locks held now?
    pub fn is_held(&self) -> bool {
        self.mark.get().is_some()
    }

    /// Take the named spaces' locks now if they are not held, ending `mem`'s open section first (`AS` comes before the memory locks): for code that
    /// reaches a space between two reaches of the memory.
    pub fn hold_before<M: kcore::pagetable::PhysMem>(
        &self,
        mem: &mut dyn kcore::vmofam::MemAccess<M>,
    ) {
        if !self.is_held() {
            mem.end();
            self.take();
        }
    }

    /// Release every lock held (the last taken first). A later reach takes the named spaces again.
    pub fn release(&mut self) {
        if let Some(mut many) = self.many.as_mut().and_then(|m| m.held.take()) {
            while let Some(h) = many.pop() {
                drop(h);
            }
        }
        drop(self.second.take());
        drop(self.first.take());
        drop(self.mark.take());
    }

    /// The process ids whose spaces the section names, ascending (the order they are taken in).
    pub fn pids(&self) -> Vec<u64> {
        self.named().collect()
    }

    /// Process `pid`'s end as `AsCell::ending` reads it with no lock (bit 0: killed; bit 1: an exit code), from the cell the section names (OMM3: what the
    /// memory calls look at instead of the process record's `killed` and `exit_code`); `None` when the section does not name it.
    pub fn ending(&self, pid: u64) -> Option<u32> {
        self.want
            .iter()
            .flatten()
            .chain(self.many.iter().flat_map(|m| m.want.iter()))
            .find(|w| w.0 == pid)
            .map(|w| w.1.ending())
    }

    /// Does the section name process `pid`'s space?
    pub fn holds(&self, pid: u64) -> bool {
        self.named().any(|p| p == pid)
    }

    fn named(&self) -> impl Iterator<Item = u64> + '_ {
        self.want
            .iter()
            .flatten()
            .map(|w| w.0)
            .chain(self.many.iter().flat_map(|m| m.want.iter().map(|w| w.0)))
    }

    #[track_caller]
    fn iter(&self) -> impl Iterator<Item = &Held> {
        self.take();
        self.first.get().into_iter().chain(self.second.get()).chain(
            self.many
                .iter()
                .flat_map(|m| m.held.get().into_iter().flatten()),
        )
    }

    #[track_caller]
    fn iter_mut(&mut self) -> impl Iterator<Item = &mut Held> {
        self.take();
        self.first
            .get_mut()
            .into_iter()
            .chain(self.second.get_mut())
            .chain(
                self.many
                    .iter_mut()
                    .flat_map(|m| m.held.get_mut().into_iter().flatten()),
            )
    }

    #[track_caller]
    #[inline(never)] // (KT13: the search stays out of its callers' frames)
    #[allow(clippy::panic)] // INVARIANT: a call reaches only the spaces `call_spaces` named for it, which its section locks; a space reached without its lock is a kernel bug the first run finds (as `AsCell::held_mut`'s assertion was)
    fn hold_mut(&mut self, pid: u64) -> &mut AsHold {
        match self.iter_mut().find(|h| h.0 == pid) {
            Some(h) => &mut h.1,
            None => panic!("the address space of process {pid} reached without its AS lock"),
        }
    }

    /// Process `pid`'s space, its lock taken if it is not held. Panics when the section does not name it (a kernel bug: see [`call_spaces`]).
    #[track_caller]
    pub fn get_mut(&mut self, pid: u64) -> &mut AddressSpace {
        self.hold_mut(pid).get_mut()
    }

    /// Process `pid`'s space, for reading. Panics as [`Spaces::get_mut`].
    #[track_caller]
    #[inline(never)] // (KT13, as `hold_mut`)
    #[allow(clippy::panic)] // INVARIANT: as `hold_mut`
    pub fn get(&self, pid: u64) -> &AddressSpace {
        match self.iter().find(|h| h.0 == pid) {
            Some(h) => h.1.get(),
            None => panic!("the address space of process {pid} reached without its AS lock"),
        }
    }

    /// Process `pid`'s cell and space (a change, then the shootdown of the harts that ran it). Panics as [`Spaces::get_mut`].
    #[track_caller]
    pub fn parts(&mut self, pid: u64) -> (&Arc<AsCell>, &mut AddressSpace) {
        self.hold_mut(pid).parts()
    }

    /// Every named space, for reading, ascending (as [`Spaces::each_mut`]).
    pub fn each(&self) -> impl Iterator<Item = &AddressSpace> {
        self.iter().map(|h| h.1.get())
    }

    /// Every named space with its cell, ascending (a host test's world that holds them all: [`Spaces::every`]).
    pub fn each_mut(&mut self) -> impl Iterator<Item = (&Arc<AsCell>, &mut AddressSpace)> {
        self.iter_mut().map(|h| h.1.parts())
    }
}

/// Process `pid`'s space of a section as a user copy's space ([`Spaces::of`]): taken at the copy, and the section's spaces let go after it.
pub struct SpaceOf<'a> {
    spaces: &'a mut Spaces,
    pid: u64,
}

impl Spaces {
    /// Process `pid`'s space as a user copy's space: the copy takes the section's spaces and lets them go (OSP4 part 2: the call's next object take
    /// finds no `AS` held).
    pub fn of(&mut self, pid: u64) -> SpaceOf<'_> {
        SpaceOf { spaces: self, pid }
    }
}

impl kcore::usercopy::SpaceAt for SpaceOf<'_> {
    #[track_caller]
    fn space(&mut self) -> &mut AddressSpace {
        self.spaces.get_mut(self.pid)
    }

    fn let_go(&mut self) {
        self.spaces.release();
    }
}

/// A section's only space (the caller's own: `Ctx::aspace`) as a user copy's space: taken at the copy, let go after it.
impl kcore::usercopy::SpaceAt for Spaces {
    #[allow(clippy::expect_used)] // INVARIANT: a section with no space has no user memory to reach; the first run of one that does panics
    fn space(&mut self) -> &mut AddressSpace {
        let pid = self.named().next().expect("a section's space");
        self.get_mut(pid)
    }

    fn let_go(&mut self) {
        self.release();
    }
}
