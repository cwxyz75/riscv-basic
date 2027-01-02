//! VMO families and how code reaches them (T305 B, KERNEL-V1-SPEC 4.3 and its amendment of 2026-11-30, OD213 (7)).
//!
//! A **family** is a VMO and everything made from it by `vmo_create_child` (its children, their hidden nodes). Each family is a store of its
//! own (`Vmos::new_family`), and in the kernel each is behind a lock of its own (class `VMO`, one instance per family, never two held): unrelated
//! families do not contend. What belongs to no family (which tags are in use, the families that owe a drain or a copy sync, the pager-need slot,
//! the DMA total, the frames in transit between two families) is the holder's, under the leaf class `VMOSTORE`.
//!
//! Code that works on VMOs reaches them through [`MemAccess`]: a **section** ([`Sec`]) is one family's store with the job ledger and the frame
//! database, and asking for another family ends the section before (in the kernel: the family's lock is let go after the ledger's gate and `FRAME`, which
//! come after it in the order, so a section is always taken family first). Nothing that borrowed a section outlives it (the borrow checker
//! holds that).
//!
//! * [`Single`]: every VMO in one store (`Vmos::new`), every section that store: the host tests' shape and the reference the family split must
//!   agree with.
//! * [`Families`]: a store per family, as the kernel has them, without locks (the host tests of the routing, and the model checkers').
//! * the kernel's own (`kernel/src/vmofam.rs`), with the locks.
//!
//! A VMO is named to this module by a [`VmoRef`] (its id and its uid, OD415): [`MemAccess::fam`] opens the family the id's tag names and **compares the
//! uid** with the one the VMO in that place has now, and a mismatch ends the section and opens the empty one, so every operation answers as for a VMO that
//! is gone. A holder that outlives its VMO thereby finds it gone, never another VMO in its place. Inside a section the store's own methods take the bare
//! `id` (one check at the open holds for the whole section: nothing else can free and reuse the place while the family's lock is held).
//!
//! [`FamSlots`] hands out the families' tags (generations that wrap: a slot is always reused, VID2, CNT1), for the kernel and [`Families`] alike.
//! [`supply`] is `pager_supply` in two phases over a [`MemAccess`], one family at a time.

use crate::aspace::{VmoError, VmoRef, VmoTotals, Vmos, RANGE_STEP};
use crate::frame::Pfn;
use crate::job::{JobId, Jobs, JobsAt};
use crate::pagetable::PhysMem;
use crate::Mm;
use abi::status::Status;
use falloc::Reserved;

/// One family's section: its store, the job ledger and the frame database, borrowed together.
pub struct Sec<'a, M: PhysMem> {
    pub mm: &'a mut Mm<M>,
    pub vmos: &'a mut Vmos,
    /// The ledger, reached at a charge or credit (`JobsAt::ledger`): the kernel's section enters the ledger's gate only then (T311).
    pub jobs: &'a mut dyn JobsAt,
}

/// How code reaches VMOs, the ledger and the frames (see the module's text). Every method may end the section held before; what a method
/// returns borrows the accessor, so nothing of an ended section can be used.
pub trait MemAccess<M: PhysMem> {
    /// The section of the family of VMO `r`, its store found by `key` when that is not 0 (a region's `family_key`: the kernel then reaches the
    /// family with no store lock, the region's reference keeping it alive) or else by the id's tag. **The uid is checked** (OD415): when the VMO in
    /// the place `r.id` names is not the one `r.uid` is, the section ends and the empty store's is opened. An id of no family likewise gets a section
    /// over an empty store (every operation on the VMO then answers as for one that is gone).
    ///
    /// **The rule inside a section:** the store's own methods (`Vmos::*`) take `r.id`, a bare id. One check at the section's open holds for all of it,
    /// because nothing else can free and reuse the place while the family's lock is held; so does a parent or child link of a VMO in the family
    /// (`Vmo::parent`, `children`), which stay bare ids. A VMO a holder keeps across sections is kept as a `VmoRef`, never as an id.
    fn fam_keyed(&mut self, r: VmoRef, key: u64) -> Sec<'_, M>;
    /// The section of the family `r.id`'s tag names **now**, with **no uid check**: the family-level work whose key is the tag and not a VMO. For an
    /// operation on a VMO use `fam`, which checks the uid. Use this only where **the work is on the family itself, or is keyed by something that never
    /// repeats**, so that reaching another family (the place now being another's) or finding nothing is right. The uses, all of them:
    ///
    /// * **The family by its tag, no VMO meant** (`r.uid` is 0): `ksys::walks::copy_next` (a thread's copy-log entries in the family it logged into, found by the
    ///   thread's id, which never repeats), `ksys::iodomain::dma_publish` (a DMA build's family, begun before any VMO of it exists), and the accessors' own
    ///   `fresh`, `notices`, `reclaimable` and `swappable` (the open family, or the void's).
    /// * **The end of a walk** (`ksys::walks::walk_end`, `Snapshot` and `Copy`): the fence on the source and child (`snapshot_unfence`, which checks each
    ///   uid itself) and the family's count of copy walks under way (`copy_sync_end`) are the family's. The walk holds no reference on its node, which may have
    ///   been released since; a `fam` would open the void and leave the mark and the count up for good.
    /// * **The fence sleepers' collection** (`ksys::fence::collect_family`, the kernel's `fence::collect_pass`): the sleepers linked under a VMO that has
    ///   since gone are still on the family's list, and the walk's end wakes them; `kcore::fence::collect` picks them by `VmoRef`, uid included.
    /// * **A killed thread's look** (`look_abandon`, the kernel's `calls.rs`): removed by the thread's id, which never repeats (CNT1).
    ///
    /// Anything else that opens by tag and then reads or changes one VMO by its id is a bug (a place made again would answer for the wrong VMO).
    ///
    /// **What a stale tag can do** (each pinned by a test): *nothing that a uid check does not turn into "gone"*. (1) **A family tag is given again after
    /// its slot's generations wrap** (VID2: `FamSlots::free` and `Famtab::remove_family` take the slot's generation to 0 after the last and always reuse the
    /// slot), so the tag of a family that has gone may open a *later* family of the same slot (`counters_cnt1::the_tag_of_a_family_that_went_opens_a_later_family_after_the_wrap`).
    /// That is why no path may act on a VMO it finds by tag alone: a stale `VmoRef`'s uid is compared by `fam` (and by `snapshot_unfence`, `collect` and
    /// `Vmos::walker`, which compare it themselves), and a later family does not hold that uid, so the section is the empty one. The by-tag uses above are right
    /// when the tag is reused: a walk's end and the copy-sync count act on a family that cannot have gone while the walk lives (see (2)), a copy-log entry is
    /// found by the thread's own id, and a fence sleeper is picked by its `VmoRef`. (2) **A family
    /// is not retired while anything keyed by its tag is still to be done in it**: a copy walk under way (`copies_pending`) keeps `Vmos::is_empty`
    /// false, and a fence sleeper linked (the cell's list is not empty) keeps the kernel's `Session::end` from retiring the family, so the end that opens
    /// the family by tag finds it
    /// (the kernel's `a_family_with_a_fence_sleeper_linked_stays_until_the_walks_end_wakes_it`). (3) **A copy walk's root cannot leave while a node below
    /// it lives**: a released VMO with a child stays under its own id and uid until the last child goes, and a logged node is a writer's, never a hidden
    /// node that merges away (`ksys/tests/stale_ends.rs`), so every step of the walk opens the real family. The ends the uid checks guard are the ones that
    /// read a VMO (`snapshot_unfence`, `Vmos::walker`), which compare it themselves.
    fn family_of(&mut self, r: VmoRef) -> Sec<'_, M>;
    /// The first of `n` consecutive uids (`n` is 1 or 2) for VMOs about to be made, never given before (CNT1). Called where a creating path
    /// reserves its room, before anything changes, so a refusal (`NoMemory`, the counter's end) changes nothing. Uids need not be dense.
    fn uids(&mut self, n: u64) -> Result<u64, Status>;
    /// A section of a new family, for a VMO about to be made (`create`, `create_in`, `create_pager_in`, ...). The family exists from now on: a
    /// later `fam` of the id made finds it. One that is still empty when its section ends goes again. `NoMemory` when there is no room for it.
    fn fresh(&mut self) -> Result<Sec<'_, M>, Status>;
    /// The job ledger (inside its gate in the kernel), with the family held now if there is one. **Held to the section's end** (the kernel's session stays inside the ledger's gate once it took
    /// it): code that takes an object's lock after it ends the section first (`end`), or reaches the ledger through `ledger` instead.
    fn jobs(&mut self) -> &Jobs;
    /// The ledger reached a use at a time (OSP4 part 2): `JobsAt::with` enters the ledger's gate around its closure alone when the section does not hold it, so
    /// code that takes objects between its charges passes this (`kcore::ipc`'s calls take a `&mut dyn JobsAt`).
    fn ledger(&mut self) -> &mut dyn JobsAt;
    /// End the open section: its family, the ledger and the frame database are let go (OSP4 part 2: before an object's lock is taken, which comes
    /// before them in the order). Nothing borrowed from it is left (the borrow checker holds that).
    fn end(&mut self);
    /// The frame database (`FRAME`), with what is held now.
    fn mm(&mut self) -> &mut Mm<M>;
    /// The frame database for reading page tables and writing entries whose tables and references are already had: nothing is charged, so the ledger is
    /// not entered (LN1: a fault on committed memory needs neither).
    fn view_alone(&mut self) -> &mut Mm<M> {
        self.mm()
    }
    /// The frames of the frozen image of the family a region's `key` names (`Vmos::frozen_image`), read with **no lock** (DL10): only a caller that
    /// holds the address space of a region with a view of the image may ask, whose reference on its VMO keeps the image there. `None`: none is
    /// told this way, and the fault takes the family's section.
    fn frozen_image(&mut self, key: u64) -> Option<&[Pfn]> {
        let _ = key;
        None
    }
    /// Both.
    fn jobs_mm(&mut self) -> (&mut dyn JobsAt, &mut Mm<M>);
    /// Frames in transit between two families (`pager_supply`'s phases): `delta` frames left a family (positive) or reached one (negative). The
    /// ledger's audit counts them (J6): called with the frame database held, in the section that moved them.
    fn transit(&mut self, delta: i64);
    /// The section of the next family that owes a pager a dirty notice (T317: `Vmos::take_notice`), `None` when no family does. A family is handed
    /// out once for each time a notice became due (the kernel: a list under `VMOSTORE`).
    fn notices(&mut self) -> Option<Sec<'_, M>>;
    /// The section of the next family a reclaim sweep may find a clean page of a pager's VMO in (T321: `Vmos::has_reclaim`), `None` when no family is
    /// due. The kernel keeps the families due on a list under `VMOSTORE` and hands each out in turn, so the sweep goes round them; a family still due
    /// when its section ends goes back to the end of the list.
    fn reclaimable(&mut self) -> Option<Sec<'_, M>>;
    /// The section of the next family the swap-out sweep may find a resident anonymous page in (T324: `Vmos::has_swap`), `None` when no family is due; the
    /// same shape as `reclaimable`, with a list of its own.
    fn swappable(&mut self) -> Option<Sec<'_, M>>;
    /// The section of the family of VMO `r`, found by its tag, the uid checked (see `fam_keyed`).
    fn fam(&mut self, r: VmoRef) -> Sec<'_, M> {
        self.fam_keyed(r, 0)
    }
    /// Who makes and retires the donation graph's hold nodes (STR14, [`crate::hold::HoldNodes`]): used **outside** a family's section (`end` first). The kernel's is its table of
    /// nodes. An accessor of a host test that has no donation graph names a [`crate::hold::UnlinkedNodes`] of its own (every implementation says what its nodes are).
    fn hold_nodes(&mut self) -> &mut dyn crate::hold::HoldNodes;
    /// The monotonic time now in nanoseconds, for the time of change a VMO is made with (STR18, U2: one read of the clock, no lock and no shared word); 0 for an accessor with no clock (a host test's).
    fn now_ns(&self) -> u64 {
        0
    }
}

/// A borrowed accessor is one too (a context's `mem` reached through `&mut` of the context).
impl<M: PhysMem, T: MemAccess<M> + ?Sized> MemAccess<M> for &mut T {
    fn frozen_image(&mut self, key: u64) -> Option<&[Pfn]> {
        (**self).frozen_image(key)
    }
    fn now_ns(&self) -> u64 {
        (**self).now_ns()
    }
    fn hold_nodes(&mut self) -> &mut dyn crate::hold::HoldNodes {
        (**self).hold_nodes()
    }
    fn fam_keyed(&mut self, r: VmoRef, key: u64) -> Sec<'_, M> {
        (**self).fam_keyed(r, key)
    }
    fn family_of(&mut self, r: VmoRef) -> Sec<'_, M> {
        (**self).family_of(r)
    }
    fn uids(&mut self, n: u64) -> Result<u64, Status> {
        (**self).uids(n)
    }
    fn fresh(&mut self) -> Result<Sec<'_, M>, Status> {
        (**self).fresh()
    }
    fn jobs(&mut self) -> &Jobs {
        (**self).jobs()
    }
    fn ledger(&mut self) -> &mut dyn JobsAt {
        (**self).ledger()
    }
    fn end(&mut self) {
        (**self).end()
    }
    fn mm(&mut self) -> &mut Mm<M> {
        (**self).mm()
    }
    fn view_alone(&mut self) -> &mut Mm<M> {
        (**self).view_alone()
    }
    fn jobs_mm(&mut self) -> (&mut dyn JobsAt, &mut Mm<M>) {
        (**self).jobs_mm()
    }
    fn transit(&mut self, delta: i64) {
        (**self).transit(delta)
    }
    fn notices(&mut self) -> Option<Sec<'_, M>> {
        (**self).notices()
    }
    fn reclaimable(&mut self) -> Option<Sec<'_, M>> {
        (**self).reclaimable()
    }
    fn swappable(&mut self) -> Option<Sec<'_, M>> {
        (**self).swappable()
    }
}

/// The section's tail is taken (the host's order oracle): the ledger's gate, then `FRAME`, as the kernel's session takes them (`Session::take_tail`
/// enters the gate before `FRAME`, where `JOBS` was taken: the audit shuts the gate, then takes `FRAME`), each to the section's end.
fn tail_hold() {
    crate::order::check_gate();
    crate::order::section_hold(crate::order::After::Job);
    crate::order::section_hold(crate::order::After::Frame);
}

/// A host section's ledger (OSP4 part 2; LGS3): it stands for the kernel's session's, which enters the ledger's gate (no lock, but `JOB`'s place in
/// the order) at the first `ledger` and stays inside to the section's end, and enters it around a closure alone (`with`) when it is not kept. It
/// marks those for the host's order oracle (`crate::order`), as `JOBS` was marked before LGS3.
pub struct SecJobs<'a> {
    inner: &'a mut dyn JobsAt,
}

impl<'a> SecJobs<'a> {
    pub fn new(inner: &'a mut dyn JobsAt) -> SecJobs<'a> {
        SecJobs { inner }
    }
}

impl JobsAt for SecJobs<'_> {
    fn ledger(&mut self) -> &Jobs {
        // (the kernel's session enters the ledger's gate at its first reach and stays to the section's end: `JOB`'s place in the order)
        crate::order::check_gate();
        crate::order::section_hold(crate::order::After::Job);
        self.inner.ledger()
    }

    fn counters(&mut self) -> &Jobs {
        self.inner.counters()
    }

    fn heads(&self) -> &crate::jobhead::JobHeads {
        self.inner.heads()
    }

    fn machine(&self) -> &crate::machine::Machine {
        self.inner.machine()
    }

    fn processes(&self, id: crate::job::JobId) -> u64 {
        self.inner.processes(id)
    }

    fn with(&mut self, f: &mut dyn FnMut(&Jobs)) {
        // (the order check and the gate's mark here, not the inner handle's `with`: the section's gate is the kernel's one entry)
        crate::order::check_gate();
        let _h = crate::order::hold(crate::order::After::Job);
        f(self.inner.ledger())
    }

    fn promised_build(&mut self, f: &mut dyn FnMut()) {
        self.inner.promised_build(f)
    }

    fn growth_begin(&mut self) -> u64 {
        self.inner.growth_begin()
    }

    fn growth_end(&mut self, mark: u64) {
        self.inner.growth_end(mark)
    }
}

/// Every VMO in one store: every section is that store (`Vmos::new`).
pub struct Single<'a, M: PhysMem> {
    mm: &'a mut Mm<M>,
    vmos: &'a mut Vmos,
    jobs: SecJobs<'a>,
    transit: i64,
    /// The empty store a section of a VMO whose uid does not match is over.
    void: Option<alloc::boxed::Box<Vmos>>,
    /// The hold nodes this host accessor makes: none that a graph finds (STR14).
    nodes: crate::hold::UnlinkedNodes,
    _end: SectionEnd,
}

/// A memory section's end on the host's order oracle when the access that opened it goes (`crate::order::section_end`). A field, not a `Drop` of
/// the access itself, so the access's borrows end at its last use as before.
struct SectionEnd;

impl Drop for SectionEnd {
    fn drop(&mut self) {
        crate::order::section_end();
    }
}

impl<'a, M: PhysMem> Single<'a, M> {
    pub fn new(mm: &'a mut Mm<M>, vmos: &'a mut Vmos, jobs: &'a mut dyn JobsAt) -> Single<'a, M> {
        Single {
            mm,
            vmos,
            jobs: SecJobs::new(jobs),
            transit: 0,
            void: None,
            nodes: crate::hold::UnlinkedNodes::default(),
            _end: SectionEnd,
        }
    }

    /// Frames in transit now (0 between two calls).
    pub fn in_transit(&self) -> i64 {
        self.transit
    }
}

/// A `Single` that models what the kernel's session does with a section of the family that is open already (`Session::fam_keyed`: the same family's section goes on,
/// and only `end` lets it go), and counts what a sliced walk (VID4) must do between slices: `ends` sections ended, and `held_over` family sections asked for while one was
/// still open (a slice that did not end its section). A host test of a loop that "opens the section again" asserts `held_over == 0`.
pub struct Gapped<'a, M: PhysMem> {
    inner: Single<'a, M>,
    open: bool,
    /// Sections ended (`end`) with one open.
    pub ends: u32,
    /// Family sections asked for while one was open.
    pub held_over: u32,
    /// The most units of climbing and scanning (`aspace::HOLD_UNITS`) any one section did: the cost of the largest hold of the family's lock (debug builds; 0 in a release build).
    pub most_in_a_section: u64,
    began_at: u64,
}

impl<'a, M: PhysMem> Gapped<'a, M> {
    pub fn new(mm: &'a mut Mm<M>, vmos: &'a mut Vmos, jobs: &'a mut dyn JobsAt) -> Gapped<'a, M> {
        Gapped {
            inner: Single::new(mm, vmos, jobs),
            open: false,
            ends: 0,
            held_over: 0,
            most_in_a_section: 0,
            began_at: 0,
        }
    }

    fn opened(&mut self) {
        if self.open {
            self.held_over = self.held_over.saturating_add(1);
        } else {
            self.began_at = Self::units();
        }
        self.open = true;
    }

    #[cfg(debug_assertions)]
    fn units() -> u64 {
        crate::aspace::HOLD_UNITS.load(core::sync::atomic::Ordering::Relaxed)
    }

    #[cfg(not(debug_assertions))]
    fn units() -> u64 {
        0
    }
}

impl<M: PhysMem> MemAccess<M> for Gapped<'_, M> {
    fn frozen_image(&mut self, key: u64) -> Option<&[Pfn]> {
        self.inner.frozen_image(key)
    }
    fn hold_nodes(&mut self) -> &mut dyn crate::hold::HoldNodes {
        self.inner.hold_nodes()
    }
    fn fam_keyed(&mut self, r: VmoRef, key: u64) -> Sec<'_, M> {
        self.opened();
        self.inner.fam_keyed(r, key)
    }
    fn family_of(&mut self, r: VmoRef) -> Sec<'_, M> {
        self.opened();
        self.inner.family_of(r)
    }
    fn uids(&mut self, n: u64) -> Result<u64, Status> {
        self.inner.uids(n)
    }
    fn fresh(&mut self) -> Result<Sec<'_, M>, Status> {
        self.opened();
        self.inner.fresh()
    }
    fn jobs(&mut self) -> &Jobs {
        self.inner.jobs()
    }
    fn ledger(&mut self) -> &mut dyn JobsAt {
        self.inner.ledger()
    }
    fn end(&mut self) {
        if self.open {
            self.ends = self.ends.saturating_add(1);
            self.most_in_a_section = self
                .most_in_a_section
                .max(Self::units().saturating_sub(self.began_at));
        }
        self.open = false;
        self.inner.end();
    }
    fn mm(&mut self) -> &mut Mm<M> {
        self.inner.mm()
    }
    fn jobs_mm(&mut self) -> (&mut dyn JobsAt, &mut Mm<M>) {
        self.inner.jobs_mm()
    }
    fn transit(&mut self, delta: i64) {
        self.inner.transit(delta)
    }
    fn notices(&mut self) -> Option<Sec<'_, M>> {
        self.inner.notices()
    }
    fn reclaimable(&mut self) -> Option<Sec<'_, M>> {
        self.inner.reclaimable()
    }
    fn swappable(&mut self) -> Option<Sec<'_, M>> {
        self.inner.swappable()
    }
}

impl<M: PhysMem> MemAccess<M> for Single<'_, M> {
    fn frozen_image(&mut self, _key: u64) -> Option<&[Pfn]> {
        self.vmos.frozen_image()
    }
    fn hold_nodes(&mut self) -> &mut dyn crate::hold::HoldNodes {
        &mut self.nodes
    }
    fn fam_keyed(&mut self, r: VmoRef, _key: u64) -> Sec<'_, M> {
        // (the host's order oracle: a section's family is held to its end, as the kernel's is)
        crate::order::section_end();
        crate::order::section_hold(crate::order::After::Vmo);
        // (the uid is compared: a place that holds another VMO now, or none, is the empty store's section; id 0 names no VMO in any store, so a section
        // opened for none, to reach the ledger and the frames, is this store's as before, and answers every VMO question as gone)
        let vmos = if r.id == 0 || self.vmos.uid(r.id) == Some(r.uid) {
            &mut *self.vmos
        } else {
            &mut **self
                .void
                .get_or_insert_with(|| alloc::boxed::Box::new(Vmos::default()))
        };
        Sec {
            mm: &mut *self.mm,
            vmos,
            jobs: &mut self.jobs,
        }
    }
    fn family_of(&mut self, _r: VmoRef) -> Sec<'_, M> {
        crate::order::section_end();
        crate::order::section_hold(crate::order::After::Vmo);
        Sec {
            mm: &mut *self.mm,
            vmos: &mut *self.vmos,
            jobs: &mut self.jobs,
        }
    }
    fn uids(&mut self, n: u64) -> Result<u64, Status> {
        Ok(self.vmos.host_uids(n))
    }
    fn fresh(&mut self) -> Result<Sec<'_, M>, Status> {
        Ok(self.family_of(VmoRef::NONE))
    }
    fn jobs(&mut self) -> &Jobs {
        self.jobs.ledger()
    }
    fn ledger(&mut self) -> &mut dyn JobsAt {
        &mut self.jobs
    }
    fn end(&mut self) {
        crate::order::section_end();
    }
    fn mm(&mut self) -> &mut Mm<M> {
        tail_hold();
        &mut *self.mm
    }
    fn jobs_mm(&mut self) -> (&mut dyn JobsAt, &mut Mm<M>) {
        tail_hold();
        (&mut self.jobs, &mut *self.mm)
    }
    fn transit(&mut self, delta: i64) {
        self.transit = self.transit.saturating_add(delta);
    }
    fn notices(&mut self) -> Option<Sec<'_, M>> {
        if self.vmos.has_notices() {
            Some(self.family_of(VmoRef::NONE))
        } else {
            None
        }
    }
    fn reclaimable(&mut self) -> Option<Sec<'_, M>> {
        if self.vmos.has_reclaim() {
            Some(self.family_of(VmoRef::NONE))
        } else {
            None
        }
    }
    fn swappable(&mut self) -> Option<Sec<'_, M>> {
        if self.vmos.has_swap() {
            Some(self.family_of(VmoRef::NONE))
        } else {
            None
        }
    }
}

/// The kernel heap one family holds beyond its VMOs' own records, at most (T305 B): the kernel's cell (the family's store, its lock, the counts it
/// publishes, its pins and queue flags), as the heap's size class charges it, and its slot in the families' table (`klock::famtab`: a cell address, a
/// generation and a link, with room for every family at up to twice its count). `kernel/src/vmofam.rs` asserts its cell and those
/// fit. A VMO made is a family made, so `job::VMO_RECORD_BYTES` pays for it (`kcore/tests/record_bytes.rs`).
pub const FAMILY_CELL_BYTES: usize = 640;

/// The fewest bits of a tag that name the slot (`index + 1`); the rest are the slot's generation. The split is chosen at boot from RAM (KLIM3,
/// OD407 (3)): [`index_bits_for`] gives the table's, 20 (a generation of 12 bits) below 4 GiB of RAM and up to [`MAX_INDEX_BITS`] above.
pub const MIN_INDEX_BITS: u32 = 20;
/// The most bits of a tag that name the slot: 2^26 families at a generation of 6 bits, the bound of the object cells (`klock::objcells`).
pub const MAX_INDEX_BITS: u32 = 26;

/// The bits of a tag that name the slot (`index + 1`) in a table made for `objects` live objects (the objects backstop, RAM / 4096): the smallest
/// number whose slots (less the one that means "no slot") number at least the objects, between [`MIN_INDEX_BITS`] and [`MAX_INDEX_BITS`], so the
/// live ceiling of families follows the objects backstop. Up to 4 GiB less a page of RAM is today's 20 / 12 (4 GiB itself, 2^20 objects, is 21 / 11); 256 GiB is 26 / 6.
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: `leading_zeros` is at most `usize::BITS`, so the difference does not underflow
pub fn index_bits_for(objects: usize) -> u32 {
    let n = objects.saturating_add(1);
    // (ceil(log2(n)): the bits that count `n` values)
    let bits = usize::BITS - n.saturating_sub(1).leading_zeros();
    bits.clamp(MIN_INDEX_BITS, MAX_INDEX_BITS)
}

/// The most families at once in a table of `index_bits` bits of slot.
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: `index_bits` is MIN_INDEX_BITS to MAX_INDEX_BITS, so the shift is below 64 and the power is at least 1
pub const fn max_families(index_bits: u32) -> usize {
    (1usize << index_bits) - 1
}

/// The last generation of a family slot in a table of `index_bits` bits of slot: the generation after it is 0 (a tag's generation wraps, VID2).
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: `index_bits` is MIN_INDEX_BITS to MAX_INDEX_BITS, so 32 - index_bits is 6 to 12 and the power is at least 1
pub const fn tag_gen_max(index_bits: u32) -> u32 {
    ((1u64 << (32 - index_bits)) - 1) as u32
}

/// The tag of slot `i` at generation `gen` in a table of `index_bits` bits of slot.
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: i < max_families(index_bits) and gen <= tag_gen_max(index_bits): the sum fits 32 bits
pub const fn make_tag(index_bits: u32, i: u32, gen: u32) -> u32 {
    (gen << index_bits) | (i + 1)
}

/// The slot a tag names in a table of `index_bits` bits of slot (`None` for a tag with no index).
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: `index_bits` is MIN_INDEX_BITS to MAX_INDEX_BITS, so the shift is below 32 and the power is at least 1
pub const fn tag_slot(index_bits: u32, tag: u32) -> Option<u32> {
    (tag & ((1u32 << index_bits) - 1)).checked_sub(1)
}

/// The generation a tag has in a table of `index_bits` bits of slot.
pub const fn tag_gen(index_bits: u32, tag: u32) -> u32 {
    tag >> index_bits
}

/// How many uids a hart takes from the shared counter at a time (a tuning figure: one shared `fetch_add` per block, OD415 (1)).
pub const UID_BLOCK: u64 = 1024;
/// The counter's limit (CNT1): a refill refuses `NoMemory` once the counter is past this (about 2^20 below `u64::MAX`), never wraps. Unreachable
/// in practice (2^64 uids at 100,000 a second is 5.8 million years), but a refusal and not a wrap.
pub const UID_LIMIT: u64 = u64::MAX - (1 << 20);

/// One hart's block of uids (OD415 (1)): `next .. end` are its own, taken with no shared write; when fewer than the `n` asked for are left it takes a
/// new block of [`UID_BLOCK`] from the shared counter and drops the tail of the old one (uids need not be dense). The holder keeps it where only its
/// hart reaches it with interrupts off (the kernel's per-hart record), so it takes no lock and no atomic of its own; the shared counter is the only
/// shared write, once a block. `Relaxed`: only uniqueness matters, the counter publishes no data.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UidCursor {
    pub next: u64,
    pub end: u64,
}

impl UidCursor {
    pub const fn new() -> UidCursor {
        UidCursor { next: 0, end: 0 }
    }

    /// The first of `n` consecutive uids (`n` is 1 or 2, never straddling a block). `NoMemory` when the shared counter is past [`UID_LIMIT`]:
    /// nothing has changed then, the cursor included.
    pub fn take(&mut self, shared: &core::sync::atomic::AtomicU64, n: u64) -> Result<u64, Status> {
        use core::sync::atomic::Ordering::Relaxed;
        debug_assert!(n == 1 || n == 2, "a creation takes one uid or two");
        if self.end.saturating_sub(self.next) < n {
            // (a load first: past the limit the counter is left alone, so no number of refused calls moves it towards a wrap)
            if shared.load(Relaxed) > UID_LIMIT {
                return Err(Status::NoMemory);
            }
            let base = shared.fetch_add(UID_BLOCK, Relaxed);
            if base > UID_LIMIT {
                // (harts that raced past the load overshoot by a block each, which the 2^20 gap covers for up to 1,024 of them)
                return Err(Status::NoMemory);
            }
            self.next = base;
            self.end = base.saturating_add(UID_BLOCK);
        }
        let first = self.next;
        self.next = self.next.saturating_add(n);
        Ok(first)
    }
}

/// The host's uid counter, for [`Families`]: one cursor over the process's one counter (`aspace::HOST_UIDS`, which `Vmos::host_uids` draws from too; the
/// kernel's is a cursor in each hart's record over one static).
pub struct UidCounter {
    cursor: UidCursor,
}

impl UidCounter {
    /// The first uid is 1 (0 is [`VmoRef::NONE`]'s).
    pub const fn new() -> UidCounter {
        UidCounter {
            cursor: UidCursor::new(),
        }
    }

    /// The first of `n` uids.
    pub fn take(&mut self, n: u64) -> Result<u64, Status> {
        self.cursor.take(&crate::aspace::HOST_UIDS, n)
    }
}

impl Default for UidCounter {
    fn default() -> Self {
        Self::new()
    }
}

/// The families' tags: a slot per family alive and a generation per slot, which moves on when the family goes and **wraps** after its last (VID2): a slot
/// is always reused, so a tag is a place and not an identifier (a later family of the slot may have the tag of an earlier one; every holder of a VMO holds
/// its uid and every resolution checks it, CNT1, VID1). The free slots are a list threaded through a
/// vector kept as long as the slots, so freeing never allocates; `reserve` makes the room a new slot needs before anything changes (KT9).
pub struct FamSlots {
    /// Bits of a tag that name the slot (`index_bits_for`).
    index_bits: u32,
    /// Per slot: its generation, and whether a family holds it.
    gens: crate::chunkvec::ChunkVec<(u32, bool)>,
    /// Per slot on the free list: the next free slot (index + 1, 0 for none).
    next: crate::chunkvec::ChunkVec<u32>,
    free_head: u32,
    live: usize,
    /// The generation a slot made from now on starts at (0, except in a test that reaches the end of the generations: `set_first_generation`).
    first_gen: u32,
}

impl FamSlots {
    /// No family yet, tags of `index_bits` bits of slot (`MIN_INDEX_BITS` to `MAX_INDEX_BITS`: [`index_bits_for`]).
    pub fn new(index_bits: u32) -> FamSlots {
        FamSlots {
            index_bits: index_bits.clamp(MIN_INDEX_BITS, MAX_INDEX_BITS),
            gens: crate::chunkvec::ChunkVec::new(),
            next: crate::chunkvec::ChunkVec::new(),
            free_head: 0,
            live: 0,
            first_gen: 0,
        }
    }

    /// The bits of a tag that name the slot.
    pub fn index_bits(&self) -> u32 {
        self.index_bits
    }

    /// The most families at once.
    pub fn max_families(&self) -> usize {
        max_families(self.index_bits)
    }

    /// The last generation of a slot: the one after it is 0.
    pub fn gen_max(&self) -> u32 {
        tag_gen_max(self.index_bits)
    }

    /// Room for one more family: after `Ok`, `alloc` does not allocate.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: gens.len() < max_families() when a slot is added
    pub fn reserve(&mut self) -> Result<(), Status> {
        if self.free_head != 0 {
            return Ok(());
        }
        if self.gens.len() >= self.max_families() {
            return Err(Status::NoMemory);
        }
        self.gens.try_reserve(1).map_err(|_| Status::NoMemory)?;
        self.next.try_reserve(1).map_err(|_| Status::NoMemory)
    }

    /// A tag for a new family (its slot's index is `index_of(tag)`). After `reserve`.
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: i < gens.len() == next.len(); i < max_families(), so i + 1 fits the index bits
    pub fn alloc(&mut self) -> u32 {
        let i = match (self.free_head as usize).checked_sub(1) {
            Some(i) => {
                self.free_head = self.next[i];
                self.next[i] = 0;
                i
            }
            None => {
                self.gens.try_push((self.first_gen, false)).reserved();
                self.next.try_push(0).reserved();
                self.gens.len() - 1
            }
        };
        self.gens[i].1 = true;
        self.live += 1;
        self.tag(i, self.gens[i].0)
    }

    /// The family of `tag` has gone: its slot's generation moves on (to 0 after the last) and the slot is free again, whatever its generation.
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: index_of checked the slot; the generation is below gen_max() when incremented
    pub fn free(&mut self, tag: u32) {
        let Some(i) = self.index_of(tag) else {
            return;
        };
        let g = &mut self.gens[i];
        g.1 = false;
        self.live -= 1;
        g.0 = if g.0 >= tag_gen_max(self.index_bits) {
            0
        } else {
            g.0 + 1
        };
        self.next[i] = self.free_head;
        self.free_head = i as u32 + 1;
    }

    /// The slot of a live family's tag (`None`: no family has it now).
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: the index bits are at least 1 when checked_sub passes
    pub fn index_of(&self, tag: u32) -> Option<usize> {
        let i = tag_slot(self.index_bits, tag)? as usize;
        let &(gen, live) = self.gens.get(i)?;
        (live && gen == tag_gen(self.index_bits, tag)).then_some(i)
    }

    /// The tag of slot `i` at generation `gen`.
    fn tag(&self, i: usize, gen: u32) -> u32 {
        make_tag(self.index_bits, i as u32, gen)
    }

    /// Slots ever made (the bound of `index_of`).
    pub fn slots(&self) -> usize {
        self.gens.len()
    }

    /// Families alive.
    pub fn live(&self) -> usize {
        self.live
    }

    /// For test builds (`ff=vmotag:<n>`, CNT1): slots made from now on start at generation `gen` (at most the last one), so the wrap
    /// of an exhausted slot is reached in a few reuses.
    pub fn set_first_generation(&mut self, gen: u32) {
        self.first_gen = gen.min(self.gen_max());
    }

    /// For tests (CNT1): the slots made from now on start at generation `gen` (the wrap of an exhausted slot is reached in a few reuses).
    pub fn age_all(&mut self, gen: u32) {
        let max = self.gen_max();
        for g in self.gens.iter_mut() {
            g.0 = g.0.max(gen.min(max));
        }
    }
}

/// A store per family, as the kernel holds them, with no locks: the host tests run the system's code over it to find a VMO reached through
/// another family's section, and the model checkers wrap its parts in their own locks.
pub struct Families {
    tags: FamSlots,
    /// The families by tag slot, in blocks of the stated order (OD227 point 7), as the tags are.
    fams: crate::chunkvec::ChunkVec<Option<Vmos>>,
    /// The store a section of an id of no family is over: always empty.
    void: Vmos,
    /// The shared zero frame every family shows (`ensure_zero`).
    zero: Option<Pfn>,
    transit: i64,
    /// The DMA backstop over every family (ODV3: one budget every family's store holds).
    dma_budget: alloc::sync::Arc<crate::aspace::DmaBudget>,
    /// The family the reclaim sweep goes to next (`reclaimable`, T321).
    rc_next: usize,
    sw_next: usize,
    /// The uids of the VMOs made (one counter over every family: CNT1).
    uids: UidCounter,
}

impl Default for Families {
    fn default() -> Self {
        Self::new()
    }
}

impl Families {
    pub fn new() -> Families {
        Families::with_index_bits(MIN_INDEX_BITS)
    }

    /// A store whose tags have `index_bits` bits of slot (`index_bits_for`).
    #[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under (the store is built once, `Vmos` is by value in it)
    pub fn with_index_bits(index_bits: u32) -> Families {
        Families {
            tags: FamSlots::new(index_bits),
            fams: crate::chunkvec::ChunkVec::new(),
            void: Vmos::new(),
            zero: None,
            transit: 0,
            dma_budget: alloc::sync::Arc::new(crate::aspace::DmaBudget::default()),
            rc_next: 0,
            sw_next: 0,
            uids: UidCounter::new(),
        }
    }

    /// Make the shared zero frame now (as the kernel does at boot), for the families made from now on.
    pub fn ensure_zero<M: PhysMem>(&mut self, mm: &mut Mm<M>) {
        if self.zero.is_none() {
            if let Some(pfn) = mm.db.alloc() {
                mm.mem.zero_frame(pfn);
                self.zero = Some(pfn);
            }
        }
    }

    /// **A model hook, never called by the kernel** (`ff=vmotag` is the kernel's): the family slots made from now on start at tag generation `gen` (at most
    /// the last), so the retirement of an exhausted slot is reached in a few families.
    #[doc(hidden)]
    pub fn first_tag_generation(&mut self, gen: u32) {
        self.tags.set_first_generation(gen);
    }

    /// An accessor over these families with the ledger and the frames.
    pub fn access<'a, M: PhysMem>(
        &'a mut self,
        mm: &'a mut Mm<M>,
        jobs: &'a mut Jobs,
    ) -> FamAccess<'a, M> {
        FamAccess {
            fams: self,
            mm,
            jobs: SecJobs::new(jobs),
            open: None,
            nodes: crate::hold::UnlinkedNodes::default(),
        }
    }

    /// The store of the family of `id`, if it is alive.
    pub fn family(&self, id: u64) -> Option<&Vmos> {
        let i = self.tags.index_of(Vmos::tag_of(id))?;
        self.fams.get(i)?.as_ref()
    }

    /// Every family alive, by tag.
    pub fn each(&self) -> impl Iterator<Item = &Vmos> {
        self.fams.iter().flatten()
    }

    /// The sum of what every family publishes (`Vmos::totals`), and the frames in transit.
    pub fn totals(&mut self) -> (VmoTotals, i64) {
        let mut t = VmoTotals::default();
        for f in self.fams.iter_mut().flatten() {
            #[allow(clippy::arithmetic_side_effects)] // INVARIANT: `VmoTotals`'s sum saturates
            {
                t += f.totals();
            }
        }
        (t, self.transit)
    }

    /// Families alive.
    pub fn count(&self) -> usize {
        self.tags.live()
    }

    /// VMOs alive in every family.
    pub fn vmo_count(&self) -> usize {
        self.each().map(|f| f.count()).sum()
    }

    /// Give back every dying VMO's pages (`Vmos::drain_all` of every family), then let the families that are empty go.
    pub fn drain_all<M: PhysMem>(&mut self, mm: &mut Mm<M>, jobs: &mut Jobs) {
        for f in self.fams.iter_mut().flatten() {
            f.drain_all(mm, jobs);
        }
        self.sweep();
    }

    /// Take the pager need a family posted (the first found).
    pub fn take_need(&mut self) -> Option<crate::aspace::PagerNeed> {
        self.fams.iter_mut().flatten().find_map(|f| f.take_need())
    }

    /// Let every empty family go (its tag names no family until its slot's generation wraps round, VID2).
    #[allow(clippy::indexing_slicing)] // INVARIANT: i < fams.len()
    fn sweep(&mut self) {
        for i in 0..self.fams.len() {
            if self.fams[i].as_ref().is_some_and(|f| f.is_empty()) {
                if let Some(f) = self.fams[i].take() {
                    self.tags.free(f.family_tag());
                }
            }
        }
    }
}

/// [`Families`] with the ledger and the frames: a [`MemAccess`]. A family left empty by its section goes when the next section starts (or when
/// the accessor is dropped).
pub struct FamAccess<'a, M: PhysMem> {
    fams: &'a mut Families,
    mm: &'a mut Mm<M>,
    jobs: SecJobs<'a>,
    /// The slot of the family whose section is open.
    open: Option<usize>,
    nodes: crate::hold::UnlinkedNodes,
}

impl<M: PhysMem> FamAccess<'_, M> {
    /// End the open section: a family left empty goes.
    #[allow(clippy::indexing_slicing)] // INVARIANT: an open slot is below fams.len()
    fn close(&mut self) {
        crate::order::section_end();
        if let Some(i) = self.open.take() {
            if self.fams.fams[i].as_ref().is_some_and(|f| f.is_empty()) {
                if let Some(f) = self.fams.fams[i].take() {
                    self.fams.tags.free(f.family_tag());
                }
            }
        }
        debug_assert!(
            self.fams.void.is_empty(),
            "nothing is made in the store of no family"
        );
    }
}

impl<M: PhysMem> Drop for FamAccess<'_, M> {
    fn drop(&mut self) {
        self.close();
    }
}

/// A new family's store in `slot` (its key is its tag: the host has no cells). A frame of its own, so the store is not carried through the
/// caller's (KT13).
#[inline(never)]
fn new_family_in(
    slot: &mut Option<Vmos>,
    tag: u32,
    zero: Option<Pfn>,
    dma: &alloc::sync::Arc<crate::aspace::DmaBudget>,
) {
    // (made in the slot itself: a local would be a second copy of the store on this frame)
    let v = slot.insert(Vmos::new_family(tag, u64::from(tag), zero));
    v.share_dma_budget(alloc::sync::Arc::clone(dma));
}

impl<M: PhysMem> MemAccess<M> for FamAccess<'_, M> {
    fn frozen_image(&mut self, key: u64) -> Option<&[Pfn]> {
        self.fams
            .fams
            .iter()
            .flatten()
            .find(|f| f.family_key() == key)
            .and_then(|f| f.frozen_image())
    }
    fn hold_nodes(&mut self) -> &mut dyn crate::hold::HoldNodes {
        &mut self.nodes
    }
    fn fam_keyed(&mut self, r: VmoRef, _key: u64) -> Sec<'_, M> {
        self.close();
        let i = self.fams.tags.index_of(Vmos::tag_of(r.id));
        // (the uid is compared: a place that holds another VMO now, or none, is the empty store's section)
        let i = i.filter(|&i| {
            self.fams
                .fams
                .get(i)
                .and_then(|f| f.as_ref())
                .is_some_and(|f| f.uid(r.id) == Some(r.uid))
        });
        self.open = i;
        let vmos = match i
            .and_then(|i| self.fams.fams.get_mut(i))
            .and_then(|f| f.as_mut())
        {
            Some(f) => f,
            None => {
                self.open = None;
                &mut self.fams.void
            }
        };
        crate::order::section_hold(crate::order::After::Vmo);
        Sec {
            mm: &mut *self.mm,
            vmos,
            jobs: &mut self.jobs,
        }
    }

    fn family_of(&mut self, r: VmoRef) -> Sec<'_, M> {
        self.close();
        let i = self.fams.tags.index_of(Vmos::tag_of(r.id));
        self.open = i;
        let vmos = match i
            .and_then(|i| self.fams.fams.get_mut(i))
            .and_then(|f| f.as_mut())
        {
            Some(f) => f,
            None => {
                self.open = None;
                &mut self.fams.void
            }
        };
        crate::order::section_hold(crate::order::After::Vmo);
        Sec {
            mm: &mut *self.mm,
            vmos,
            jobs: &mut self.jobs,
        }
    }

    fn uids(&mut self, n: u64) -> Result<u64, Status> {
        self.fams.uids.take(n)
    }

    #[allow(clippy::indexing_slicing)] // INVARIANT: a tag's index is below fams.len() once the slot exists (pushed below)
    fn fresh(&mut self) -> Result<Sec<'_, M>, Status> {
        self.close();
        self.fams.tags.reserve()?;
        self.fams
            .fams
            .try_reserve(1)
            .map_err(|_| Status::NoMemory)?;
        let tag = self.fams.tags.alloc();
        let i = self.fams.tags.index_of(tag).unwrap_or(0);
        while self.fams.fams.len() <= i {
            if self.fams.fams.try_push(None).is_err() {
                return Err(Status::NoMemory);
            }
        }
        new_family_in(
            &mut self.fams.fams[i],
            tag,
            self.fams.zero,
            &self.fams.dma_budget,
        );
        self.open = Some(i);
        let vmos = self.fams.fams[i].as_mut().unwrap_or(&mut self.fams.void);
        crate::order::section_hold(crate::order::After::Vmo);
        Ok(Sec {
            mm: &mut *self.mm,
            vmos,
            jobs: &mut self.jobs,
        })
    }

    fn jobs(&mut self) -> &Jobs {
        self.jobs.ledger()
    }

    fn ledger(&mut self) -> &mut dyn JobsAt {
        &mut self.jobs
    }

    fn end(&mut self) {
        self.close();
    }

    fn mm(&mut self) -> &mut Mm<M> {
        tail_hold();
        &mut *self.mm
    }

    fn jobs_mm(&mut self) -> (&mut dyn JobsAt, &mut Mm<M>) {
        tail_hold();
        (&mut self.jobs, &mut *self.mm)
    }

    fn transit(&mut self, delta: i64) {
        self.fams.transit = self.fams.transit.saturating_add(delta);
    }

    fn notices(&mut self) -> Option<Sec<'_, M>> {
        self.close();
        let i = self
            .fams
            .fams
            .iter()
            .position(|f| f.as_ref().is_some_and(|f| f.has_notices()))?;
        self.open = Some(i);
        let f = self.fams.fams.get_mut(i)?.as_mut()?;
        crate::order::section_hold(crate::order::After::Vmo);
        Some(Sec {
            mm: &mut *self.mm,
            vmos: f,
            jobs: &mut self.jobs,
        })
    }

    fn reclaimable(&mut self) -> Option<Sec<'_, M>> {
        self.close();
        // (the family after the one the last step was in, so the sweep goes round the families: the host's list of the due ones)
        let n = self.fams.fams.len();
        let from = self.fams.rc_next;
        let i = (0..n)
            .map(|k| from.wrapping_add(k).checked_rem(n).unwrap_or(0))
            .find(|&i| {
                self.fams
                    .fams
                    .get(i)
                    .and_then(|f| f.as_ref())
                    .is_some_and(|f| f.has_reclaim())
            })?;
        self.fams.rc_next = i.saturating_add(1);
        self.open = Some(i);
        let f = self.fams.fams.get_mut(i)?.as_mut()?;
        crate::order::section_hold(crate::order::After::Vmo);
        Some(Sec {
            mm: &mut *self.mm,
            vmos: f,
            jobs: &mut self.jobs,
        })
    }

    fn swappable(&mut self) -> Option<Sec<'_, M>> {
        self.close();
        // (the family after the one the last step was in, so the sweep goes round the families: the host's list of the due ones)
        let n = self.fams.fams.len();
        let from = self.fams.sw_next;
        let i = (0..n)
            .map(|k| from.wrapping_add(k).checked_rem(n).unwrap_or(0))
            .find(|&i| {
                self.fams
                    .fams
                    .get(i)
                    .and_then(|f| f.as_ref())
                    .is_some_and(|f| f.has_swap())
            })?;
        self.fams.sw_next = i.saturating_add(1);
        self.open = Some(i);
        let f = self.fams.fams.get_mut(i)?.as_mut()?;
        crate::order::section_hold(crate::order::After::Vmo);
        Some(Sec {
            mm: &mut *self.mm,
            vmos: f,
            jobs: &mut self.jobs,
        })
    }
}

/// The whole of a `pager_supply`'s move with nothing mapping the source's range (the host tests, and a store of every VMO: `Vmos::supply`): the
/// source is checked and marked (`Vmos::supply_hold`), then the frames move (`supply_held`) and the mark goes: the kernel's path with no walk between,
/// as there is nothing to walk.
pub fn supply<M: PhysMem>(
    mem: &mut dyn MemAccess<M>,
    (dst, dpage): (VmoRef, u64),
    count: u64,
    (src, spage): (VmoRef, u64),
) -> Result<u64, (u64, VmoError)> {
    {
        let s = mem.fam(src);
        s.vmos
            .supply_hold(src.id, spage, count)
            .map_err(|e| (0, e))?;
    }
    supply_held(mem, (dst, dpage), count, (src, spage))
}

/// The last part of a supply whose source `Vmos::supply_hold` marked (T335 C: the source's mappings were taken out between the two, a space at a time):
/// the source's pages are checked to be held by nothing but the source now, then they move as [`supply`] moves them, and the source's mark goes
/// whatever happens. The pages supplied, or how many moved before the error. **The one-go form** (the host tests, which never meet a holder on the
/// destination between two batches): a destination held off part-way answers `Busy` with the pages moved; the kernel's path waits for the holder and
/// goes on ([`supply_step`], NR3).
pub fn supply_held<M: PhysMem>(
    mem: &mut dyn MemAccess<M>,
    (dst, dpage): (VmoRef, u64),
    count: u64,
    (src, spage): (VmoRef, u64),
) -> Result<u64, (u64, VmoError)> {
    let mut cur = SupplyCursor::default();
    let r = loop {
        match supply_step(mem, (dst, dpage), count, (src, spage), &mut cur) {
            SupplyStep::More => {}
            SupplyStep::Held => break Err((cur.done, VmoError::Busy)),
            SupplyStep::Swap => break Err((cur.done, VmoError::NeedPager)),
            SupplyStep::Done(r) => break r.map(|()| cur.done),
        }
    };
    supply_finish_source(mem, src);
    r
}

/// The source's mark goes (`Vmos::supply_end`), whatever a supply came to: the last thing a supply does to the source's family.
pub fn supply_finish_source<M: PhysMem>(mem: &mut dyn MemAccess<M>, src: VmoRef) {
    let s = mem.fam(src);
    s.vmos.supply_end(src.id);
}

/// Pages in one batch of [`supply`]: half a `RANGE_STEP`, so the batch's frames fit the stack budget of the frame that holds them (KT13).
pub const SUPPLY_STEP: usize = RANGE_STEP / 2;

/// Where a supply is (NR3): the pages moved so far, and whether the source has been checked ready. Kept by the call on its own frame; a supply held off
/// part-way by a holder of its destination resumes from `done`, never from 0.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SupplyCursor {
    /// Pages moved from the first (the next batch starts there).
    pub done: u64,
    /// `supply_held_ready` has passed.
    pub ready: bool,
}

/// What one [`supply_step`] came to.
#[derive(Debug, PartialEq, Eq)]
pub enum SupplyStep {
    /// A batch moved and more are to come.
    More,
    /// The destination is held by another call after `cursor.done` pages moved (nothing of this batch applied: its frames went back to the source). The caller
    /// ends the section, waits for the destination's holder (`Vmos::post_for_call`, the fence), and steps again.
    Held,
    /// The next page to move is a source page out on swap that the destination lacks (T389): the pages before it moved, the need for its swap read is posted (`Vmos::post_supply_swap_need`, with
    /// the run left to move) and the supply is waiting for it. The caller ends the section, waits for the page as any call waits for a page it needs, and steps again.
    Swap,
    /// The supply is over: `Ok`, or the error that stopped it (`cursor.done` pages moved).
    Done(Result<(), (u64, VmoError)>),
}

/// One step of a supply whose source is marked: the readiness check (the first time), then **one batch**, its three phases each in its own frame (KT13).
/// A destination held off at the first batch is `Done(Err((0, Busy)))` (nothing moved: the call is made again once the holder ends); held off after pages
/// moved it is [`SupplyStep::Held`], and the supply goes on from `cur.done` once the holder has ended (NR3).
#[inline(never)]
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: done <= count; the page numbers were checked against the sizes by supply_check
pub fn supply_step<M: PhysMem>(
    mem: &mut dyn MemAccess<M>,
    (dst, dpage): (VmoRef, u64),
    count: u64,
    (src, spage): (VmoRef, u64),
    cur: &mut SupplyCursor,
) -> SupplyStep {
    if !cur.ready {
        let ready = {
            let s = mem.fam(src);
            s.vmos.supply_held_ready(s.mm, src.id, spage, count)
        };
        if let Err(e) = ready {
            return SupplyStep::Done(Err((0, e)));
        }
        cur.ready = true;
    }
    if cur.done >= count {
        return SupplyStep::Done(Ok(()));
    }
    let n = (count - cur.done).min(SUPPLY_STEP as u64) as usize;
    let (got, err) = match supply_next(mem, (dst, dpage + cur.done), (src, spage + cur.done), n) {
        Ok(r) => r,
        Err(e) => return SupplyStep::Done(Err((cur.done, e))),
    };
    cur.done += got;
    supply_stopped(mem, ((dst, dpage), (src, spage), count), cur.done, err)
}

/// What a batch that moved pages up to `done` comes to, with the error it stopped at (a frame of its own: KT13).
#[inline(never)]
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: done <= count
fn supply_stopped<M: PhysMem>(
    mem: &mut dyn MemAccess<M>,
    ((dst, dpage), (src, spage), count): ((VmoRef, u64), (VmoRef, u64), u64),
    done: u64,
    err: Option<VmoError>,
) -> SupplyStep {
    match err {
        // (a page that came back meanwhile is nothing to wait for: the next step moves it)
        Some(VmoError::NeedPager)
            if post_swap_wait(mem, (dst, dpage + done), (src, spage + done), count - done) =>
        {
            SupplyStep::Swap
        }
        Some(VmoError::NeedPager) => SupplyStep::More,
        Some(VmoError::Busy) if done > 0 => SupplyStep::Held,
        Some(e) => SupplyStep::Done(Err((done, e))),
        None if done >= count => SupplyStep::Done(Ok(())),
        None => SupplyStep::More,
    }
}

/// The need of a supply that met a source page out on swap the destination lacks (`Vmos::post_supply_swap_need`): page `spage` of `src`, `left` pages still to move
/// from it. Whether one was posted. A frame of its own (KT13).
#[inline(never)]
fn post_swap_wait<M: PhysMem>(
    mem: &mut dyn MemAccess<M>,
    (dst, dpage): (VmoRef, u64),
    (src, spage): (VmoRef, u64),
    left: u64,
) -> bool {
    // (the run the swap area may read ahead: the pages the destination lacks, in a row from this one, at most `SWAP_READ_AHEAD` and no more than the supply has left; the two
    // families are looked at one after the other)
    let run = mem
        .fam(dst)
        .vmos
        .dest_missing_run(dst.id, dpage, left.min(SWAP_READ_AHEAD));
    mem.fam(src)
        .vmos
        .post_supply_swap_need(src.id, spage, run.max(1))
}

/// The most pages of the run a supply's wait for a source page out on swap asks the swap area to read (the page waited for and those after it that the destination lacks, T389): the
/// work of the area's read-ahead under its locks is bounded by it.
pub const SWAP_READ_AHEAD: u64 = 64;

/// The batch of [`supply_step`]: the frames of its `n` pages in this frame, its phases each in its own (KT13).
#[inline(never)]
fn supply_next<M: PhysMem>(
    mem: &mut dyn MemAccess<M>,
    (dst, dpage): (VmoRef, u64),
    (src, spage): (VmoRef, u64),
    n: usize,
) -> Result<(u64, Option<VmoError>), VmoError> {
    let mut frames = [0 as Pfn; SUPPLY_STEP];
    let batch = frames.get_mut(..n).unwrap_or(&mut []);
    supply_batch(mem, (dst, dpage), (src, spage), batch)
}

/// One batch of [`supply`] (the frames of `batch.len()` pages), its three phases: `Ok((got, err))` with the pages supplied and the error that
/// stopped the batch, if one did; `Err` when the source refused before anything moved (the caller has supplied nothing more). A frame of its
/// own (KT13).
#[inline(never)]
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: taken has at most batch.len() bits set
fn supply_batch<M: PhysMem>(
    mem: &mut dyn MemAccess<M>,
    (dst, dpage): (VmoRef, u64),
    (src, spage): (VmoRef, u64),
    batch: &mut [Pfn],
) -> Result<(u64, Option<VmoError>), VmoError> {
    // 1: out of the source, into transit (a source page out on swap has no frame: it is not in transit, T389)
    let sjob: JobId = {
        let s = mem.fam(src);
        s.vmos.supply_out(s.mm, src.id, spage, batch)?
    };
    let n = batch
        .iter()
        .filter(|&&f| f != crate::aspace::NO_FRAME)
        .count() as i64;
    mem.transit(n);
    // 2: into the destination
    let (taken, got, err) = {
        let s = mem.fam(dst);
        s.vmos.supply_in(s.mm, s.jobs, dst.id, dpage, batch)
    };
    mem.transit(-i64::from(taken.count_ones()));
    // 3: the source settles; what the destination did not take goes back
    {
        let s = mem.fam(src);
        s.vmos
            .supply_back(s.mm, s.jobs, (src.id, sjob), spage, batch, taken);
    }
    mem.transit(-(n - i64::from(taken.count_ones())));
    Ok((got, err))
}
