//! The walks over a VMO's mappings that a call carries out **one address space at a time** (T335 slice C, SCHED-SMP-SPEC amendment of 2026-12-04
//! (a)): a SNAPSHOT's write-protect of its source (`vmo_create_child` and `process_clone_region` with SNAPSHOT), `pager_supply`'s clear of its source's
//! pages and `pager_writeback_begin`'s write-protect of the pages it put in transit. Each was a loop over every process's space with every `AS` lock
//! held; each is now a multi-section call over the VMO's list of mappings (ML1, `kcore::mapwalk::MapperWalk`), as the decommit's part B is:
//!
//! 1. **the first section** makes the change under the family's lock and, in the same hold, marks the VMO (the SNAPSHOT fence `Vmos::snapshot_fence`,
//!    a supply's `supply_hold`, a writeback's `protect_begin`) and begins the walk (its bound read there);
//! 2. **the walk**: `walk_next` under the family's lock alone, then `walk_visit` holding the owner's `AS` alone (then the family's), which changes that
//!    space's mappings of that node and shoots its harts down (TLB2) before the locks go; a switch point between visits; never two spaces at once;
//! 3. **the last section** takes the mark down (`walk_end`; a supply's is the supply itself, `pager::pager_supply_finish`).
//!
//! While the mark is up a call that would change the VMO's pages, its family or its writeback state answers RETRY (`VmoError::Busy`: KW1, the conflict
//! is bounded by the walk), and for a SNAPSHOT a **write** fault on a page the source or the child does not own takes no frame and retries the
//! instruction (`FaultError::Fenced`): no copy is made while a space the walk has not reached may still store into the frame the child now shares
//! through its old writable translation (COW1). A store through such a translation lands before the call returns and is part of the snapshot, as a
//! store just before the call would be. A supply's source is held off whole (every access is `Fenced`), so no page is mapped again before its frame
//! moves. A writeback needs no fence (PG2: a store after the begin dirties the page again).
//!
//! The kernel runs the sections with a switch point between them (`kernel/src/user/calls.rs`); the host tests' one-go forms, whose section holds every
//! space (`Spaces::every`), run the walk in that section (`snapshot_walk` when the machine does not take it, `pager::pager_supply`,
//! `pager::pager_writeback_begin`).

use crate::proc::{Machine, PCtx};
use crate::{ProcTable, Spaces};
use kcore::mapwalk::{MapperWalk, Visit, WalkStep};
use kcore::pagetable::PhysMem;
use kcore::vmofam::MemAccess;

/// What a walk's last section takes down.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WalkEnd {
    /// A SNAPSHOT's: the fence on its source and its child (`Vmos::snapshot_unfence`).
    Snapshot {
        source: kcore::aspace::VmoRef,
        child: kcore::aspace::VmoRef,
    },
    /// A `pager_writeback_begin`'s: the VMO's mark (`Vmos::protect_end`).
    Writeback,
    /// A `pager_supply`'s: the supply itself (`pager::pager_supply_finish`) ends it.
    Supply,
    /// A copy-on-write sync's (T335 slice E, OD285): the walk of one entry a thread logged, over the node and every node below it. No fence is up (a
    /// fault meanwhile sees the new page); the last section ends the family's count of walks under way, which holds takeovers off (`copy_sync_end`).
    Copy,
}

/// What `copy_next` found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CopyNext {
    /// An entry was taken and its walk begun in the `VmoWalk`.
    Begun,
    /// The look's budget ended: let go, pass a point, ask again.
    More,
    /// The thread has nothing left to sync in this family.
    None,
}

/// A walk over the mappings of a VMO's pages that a call carries out a space at a time (the module's comment). `Copy` and allocation-free: the kernel
/// keeps it in its frame from one section to the next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VmoWalk {
    /// What the last section takes down.
    pub end: WalkEnd,
    walk: MapperWalk,
}

impl VmoWalk {
    /// A walk that visits nothing (the place a caller keeps one in before a first section begins it). A constant: nothing builds one in a frame at run
    /// time (KT13).
    pub const EMPTY: VmoWalk = VmoWalk {
        end: WalkEnd::Supply,
        walk: MapperWalk::EMPTY,
    };

    /// Begin, in place, the walk over the mappings of pages `first .. first + pages` of VMO `vmo`'s own node (`MapperWalk::own`), which ends with
    /// `end`. Called under the family's lock, in the hold that made the change or a later one (the bound read here only grows: an owner id is never
    /// reused). A frame of its own (KT13).
    #[inline(never)]
    pub fn begin_own(
        &mut self,
        vmos: &kcore::aspace::Vmos,
        (vmo, first, pages): (u64, u64, u64),
        end: WalkEnd,
    ) {
        self.end = end;
        self.walk = MapperWalk::own(vmos, vmo, first, pages);
    }

    /// Begin, in place, the walk of the next copy-log entry thread `tid` logged in this family (`Vmos::copy_sync_begin`: the entry is taken and the
    /// bound read in this hold of the family's lock). `false`: the thread has nothing left to sync here. A frame of its own (KT13).
    #[inline(never)]
    pub fn begin_copy(
        &mut self,
        vmos: &mut kcore::aspace::Vmos,
        tid: u64,
        cursor: &mut usize,
    ) -> CopyNext {
        match vmos.copy_sync_begin_within(tid, cursor, kcore::aspace::COPY_SCAN_BUDGET) {
            kcore::aspace::CopyBegin::Walk(w) => {
                self.end = WalkEnd::Copy;
                self.walk = w;
                CopyNext::Begun
            }
            kcore::aspace::CopyBegin::More => CopyNext::More,
            kcore::aspace::CopyBegin::None => CopyNext::None,
        }
    }

    /// The walked VMO (its family's lock is the one each step takes).
    pub fn vmo(&self) -> kcore::aspace::VmoRef {
        self.walk.vmo()
    }

    /// Does a visit take the write permission away (a SNAPSHOT, a writeback), or the translations (a supply, a copy's sync)?
    fn protects(&self) -> bool {
        !matches!(self.end, WalkEnd::Supply | WalkEnd::Copy)
    }
}

/// The next step of the walk, under the walked VMO's family lock and no `AS` lock: a space to visit, `NotYet` (the step's budget is spent: the caller
/// lets go of every lock, passes a switch point and asks again, KW1) or `Done`.
pub fn walk_next<M: PhysMem>(mem: &mut dyn MemAccess<M>, w: &mut VmoWalk) -> WalkStep {
    let f = mem.fam(w.vmo());
    w.walk.next(f.vmos)
}

/// The next space to visit, a `NotYet` asked again at once (`None`: the walk is over): the host tests' one-go forms, where nothing runs between two steps.
pub fn walk_next_visit<M: PhysMem>(mem: &mut dyn MemAccess<M>, w: &mut VmoWalk) -> Option<Visit> {
    let f = mem.fam(w.vmo());
    w.walk.next_visit(f.vmos)
}

/// One visit: holding `v.owner`'s `AS` lock (and no other), then the family's, the space's mappings of the walk's pages of node `v.node` lose their
/// write permission (or, for a supply, go), and every hart that ran the space drops what it cached before the locks go (TLB2: the space's `ran_on`
/// read after the change, by its ASIDs and the pages that changed). A process that is gone holds nothing to change. Returns how many translations
/// changed.
pub fn walk_visit<O: crate::Owners + ?Sized, M: PhysMem, X: Machine>(
    (procs, spaces): (&O, &mut Spaces),
    mem: &mut dyn MemAccess<M>,
    machine: &mut X,
    w: &VmoWalk,
    v: Visit,
) -> u64 {
    // (MM8's negative control `fault-skip-cow-protect`: a SNAPSHOT that leaves its source's mappings writable)
    if matches!(w.end, WalkEnd::Snapshot { .. }) && machine.skip_cow_protect() {
        return 0;
    }
    let (first, count) = v.span();
    let protects = w.protects();
    // (this space's harts and ASIDs, read after its entries were changed, and the pages that changed: OD158 (1), T312)
    crate::proc::visit_in(
        (procs, spaces),
        mem,
        machine,
        (&v, crate::Shoot::Sweep),
        |space, mm| {
            if protects {
                space.write_protect_vmo_range(mm, v.node, first, count)
            } else {
                space.unmap_vmo_pages(mm, v.node, first, count)
            }
        },
    )
}

/// The walk's last section (holding no `AS` lock): the mark goes. A supply's is `pager::pager_supply_finish`, which moves the frames first.
/// `true` (a copy's only): not done, call again in a section of its own (`Vmos::copy_sync_end`, KW1).
pub fn walk_end<M: PhysMem>(mem: &mut dyn MemAccess<M>, w: &VmoWalk) -> bool {
    // (a snapshot's and a copy's end is family-level work, and the walk holds no reference on its node: it may have been released meanwhile. The family is
    // found by its tag, which no other live family has while the walk is owed (and a later one's uids differ): `MemAccess::family_of`; a stale `fam` would open the void and leave the mark up for good)
    let f = match w.end {
        WalkEnd::Snapshot { .. } | WalkEnd::Copy => mem.family_of(w.vmo()),
        _ => mem.fam(w.vmo()),
    };
    match w.end {
        WalkEnd::Snapshot { source, child } => f.vmos.snapshot_unfence(source, child),
        WalkEnd::Writeback => f.vmos.protect_end(w.vmo().id),
        // (a copy's: its family no longer waits for this walk before a takeover, OD285 (10))
        WalkEnd::Copy => return f.vmos.copy_sync_end(f.mm),
        WalkEnd::Supply => {}
    }
    false
}

/// The whole walk in one section that holds every space it may visit (the host tests' one-go form; the kernel runs `walk_next` and `walk_visit` as
/// sections of their own). Does not run `walk_end`.
pub fn walk_all<O: crate::Owners + ?Sized, M: PhysMem, X: Machine>(
    (procs, spaces): (&O, &mut Spaces),
    mem: &mut dyn MemAccess<M>,
    machine: &mut X,
    w: &mut VmoWalk,
) {
    while let Some(v) = walk_next_visit(mem, w) {
        walk_visit((procs, &mut *spaces), mem, machine, w, v);
    }
}

/// The walk of a SNAPSHOT of VMO `source` that made `child`, whose fence (`Vmos::snapshot_fence`) the section put up in the hold that attached the
/// child: taken by the machine (`Machine::defer_snapshot`: the kernel, which begins it in a section of its own, `snapshot_walk_begin`, and runs it a
/// space at a time before the call answers), or else run whole, and ended, in this section, which then holds every space it visits (the host tests'
/// one-go form). A frame of its own (KT13).
#[inline(never)]
pub fn snapshot_walk<M: PhysMem, X: Machine>(
    c: &mut crate::CallCtx<'_, M, X>,
    source: kcore::aspace::VmoRef,
    child: kcore::aspace::VmoRef,
) {
    if c.machine.defer_snapshot((source, child)) {
        return;
    }
    let mut w = VmoWalk::EMPTY;
    snapshot_walk_begin(c, (source, child), &mut w);
    walk_all(
        (c.procs, &mut *c.spaces),
        &mut *c.mem,
        &mut *c.machine,
        &mut w,
    );
    walk_end(&mut *c.mem, &w);
}

/// Begin, in `w`, the walk of a SNAPSHOT of VMO `source` that made `child` (a section that holds no `AS`, after the one that put the fence up): over
/// the source's own node only (COW1: the nodes below it never had a writable translation of a page they do not own), its whole size. The bound read
/// now is no smaller than the one at the attach (owner ids are never reused), and a space that mapped the source since then holds no writable
/// translation of a page it does not own (its write faults met the fence). A frame of its own (KT13).
#[inline(never)]
pub fn snapshot_walk_begin<M: PhysMem>(
    c: &mut impl WithMem<M>,
    (source, child): (kcore::aspace::VmoRef, kcore::aspace::VmoRef),
    w: &mut VmoWalk,
) {
    let f = c.mem_mut().fam(source);
    let pages = f.vmos.pages(source.id).unwrap_or(0);
    w.begin_own(
        f.vmos,
        (source.id, 0, pages),
        WalkEnd::Snapshot { source, child },
    );
}

/// What the walks that hold no address space need of a call's context: its memory (the VMOs by family, the ledger and the frames). `PCtx` has it with the
/// rest of a process call's; [`MemCtx`] has nothing else (ORG4: the copy sync's sections take no object, no process table and no space).
pub trait WithMem<M: PhysMem> {
    fn mem_mut(&mut self) -> &mut dyn MemAccess<M>;
}

impl<M: PhysMem, X: Machine> WithMem<M> for PCtx<'_, M, X> {
    fn mem_mut(&mut self) -> &mut dyn MemAccess<M> {
        &mut *self.mem
    }
}

/// A walk's context with **nothing but the memory**: no objects, no process table, no address space (the copy sync's begin, next and end sections).
pub struct MemCtx<'a, M: PhysMem> {
    pub mem: &'a mut dyn MemAccess<M>,
}

impl<M: PhysMem, X: Machine> WithMem<M> for crate::CallCtx<'_, M, X> {
    fn mem_mut(&mut self) -> &mut dyn MemAccess<M> {
        &mut *self.mem
    }
}

impl<M: PhysMem> WithMem<M> for MemCtx<'_, M> {
    fn mem_mut(&mut self) -> &mut dyn MemAccess<M> {
        &mut *self.mem
    }
}

/// `walk_next` in a call's context (a section that holds no `AS`).
pub fn walk_next_in<M: PhysMem>(c: &mut impl WithMem<M>, w: &mut VmoWalk) -> WalkStep {
    walk_next(c.mem_mut(), w)
}

/// `walk_visit` in a call's context (a section that holds `v.owner`'s space alone).
pub fn walk_visit_in<M: PhysMem, X: Machine>(c: &mut PCtx<'_, M, X>, w: &VmoWalk, v: Visit) -> u64 {
    walk_visit(
        (c.procs, &mut *c.spaces),
        &mut *c.mem,
        &mut *c.machine,
        w,
        v,
    )
}

/// `walk_end` in a call's context (a section that holds no `AS`).
pub fn walk_end_in<M: PhysMem>(c: &mut impl WithMem<M>, w: &VmoWalk) -> bool {
    walk_end(c.mem_mut(), w)
}

/// The copy-on-write sync's section that begins a walk (T335 slice E, OD285): under the family's lock alone (the family of VMO id `fam`), take the next
/// entry thread `tid` logged there and begin its walk in `w`, looking at no more than `kcore::aspace::COPY_SCAN_BUDGET` entries of the family's log (KW1:
/// `cursor`, started at `usize::MAX` for the family and kept, is where the look has got to). `None`: the thread has no entry left in that family; `More`:
/// the look's budget ended, and the caller lets go, passes its point and asks again. The kernel then visits each owner as
/// `walk_visit` does (its `AS` alone, then the family's), with a switch point between, ends the walk in a section of the family's lock alone
/// (`walk_end`, which every begun walk reaches), and takes the next entry, until this answers `None`; the thread runs on only after that, for every
/// family it logged into (`kcore::cowsync::Owed`).
pub fn copy_next<M: PhysMem>(
    mem: &mut dyn MemAccess<M>,
    fam: u64,
    (tid, cursor): (u64, &mut usize),
    w: &mut VmoWalk,
) -> CopyNext {
    // (the family by its tag: no VMO is meant, and the entries are found by the thread `tid`, which is never reused, so a tag that names another family now finds
    // no entry of it: `MemAccess::family_of`)
    let f = mem.family_of(kcore::aspace::VmoRef { id: fam, uid: 0 });
    w.begin_copy(f.vmos, tid, cursor)
}

/// `copy_next` in a call's context (a section that holds no `AS`).
pub fn copy_next_in<M: PhysMem>(
    c: &mut impl WithMem<M>,
    (fam, tid): (u64, u64),
    cursor: &mut usize,
    w: &mut VmoWalk,
) -> CopyNext {
    copy_next(c.mem_mut(), fam, (tid, cursor), w)
}

/// Thread `tid`'s whole copy sync of the family of `fam` in one section that holds every space it may visit (the host tests' one-go form of what the
/// kernel runs a space at a time at the thread's tail). Returns how many translations went.
pub fn copy_sync_all<M: PhysMem, X: Machine>(
    (procs, spaces): (&ProcTable, &mut Spaces),
    mem: &mut dyn MemAccess<M>,
    machine: &mut X,
    (fam, tid): (u64, u64),
) -> u64 {
    let mut w = VmoWalk::EMPTY;
    let mut cleared = 0u64;
    let mut cursor = usize::MAX;
    loop {
        match copy_next(mem, fam, (tid, &mut cursor), &mut w) {
            CopyNext::Begun => {}
            CopyNext::More => continue,
            CopyNext::None => break,
        }
        while let Some(v) = walk_next_visit(mem, &mut w) {
            cleared =
                cleared.saturating_add(walk_visit((procs, &mut *spaces), mem, machine, &w, v));
        }
        while walk_end(mem, &w) {}
    }
    cleared
}
