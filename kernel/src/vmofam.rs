//! The kernel's VMO families (T305 B; KERNEL-V1-SPEC 4.3 and 6 and SCHED-SMP-SPEC 3.3 as amended 2026-11-30; OD213 (7)).
//!
//! Every family (a VMO and what `vmo_create_child` made from it) is a store of its own (`Vmos::new_family`) in a heap cell of its own, behind a
//! lock of its own (class `VMO`, the family's tag the instance; never two held). What belongs to no family is under the leaf lock `VMOSTORE`
//! ([`STORE`]): which tags are in use and the cell of each, the families owed a drain, the pager-need slot of the calls, the zero
//! frame and the kernel's own family. Counters that every section brings up to date with interrupts off (the DMA total, the frames in transit) are
//! atomics, so the frame ledger's audit (J6), which stops every other hart where it takes an interrupt (`quiesce`), reads the families' published totals and finds them exact.
//!
//! Code reaches the families through a [`Session`], `kcore::vmofam::MemAccess` for the kernel: a section is one family's lock, and asking for
//! another family ends it. After the family's lock a section enters the job ledger's gate (`kmem::ledger_gate`, LGS3: where it took `JOBS`) only to
//! charge or credit (its first reach of the ledger, kept to the section's end), and a frame operation (a frame leaving the leaf for its first holder or its last holder giving it back,
//! `kmem::SectionLeaf`) is a stretch with interrupts off, no lock (MLK1, OD315): it publishes the frames it moved as the family's before interrupts come back (T311, OD231). A page
//! fault on committed memory takes neither the gate nor a lock for its frame. A section that asks for the frame database or the ledger outright (`MemAccess::mm`, `jobs_mm`) and the kernel's own
//! (`kernel_as`, with `KASPACE` between them) are inside the gate and hold the hart's frame operations (`kmem::op_hold`) from then to the end, as every section once held `FRAME`; none of
//! them takes a lock for it, so a user copy takes the address space's lock and nothing global. A family is found by a region's
//! key (the cell's address: a fault takes no store lock, the region's reference to the VMO keeping the family alive) or by the tag of a VMO's id
//! (a call: the cell is looked up and **pinned** under `VMOSTORE`, so it is not freed while the session reaches it). A section that leaves its
//! family empty takes the tag back under `VMOSTORE`; the cell is freed when the last pin goes, with its lock let go first.
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::panic,
    clippy::unreachable
)] // KT3 (KERNEL-V1-SPEC 7.4)

use crate::kmem::{DirectMap, Held};
use abi::status::Status;
use alloc::boxed::Box;
use core::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering};
use kcore::aspace::{AddressSpace, PagerNeed, VmoTotals, Vmos};
use kcore::chunkvec::ChunkVec;
use kcore::frame::Pfn;
use kcore::job::{Jobs, JobsAt};
use kcore::vmofam::{FamSlots, MemAccess, Sec};
use kcore::Mm;

type Lock<T> = klock::Spin<T, crate::bkl::Machine>;
type Guard<T> = klock::Guard<'static, T, crate::bkl::Machine>;

/// One family: its store under its own lock, what its last section published for the audit, and the bits of it the store keeps.
pub struct FamCell {
    store: Lock<Option<Vmos>>,
    tag: u32,
    /// Times a hart found this family's lock taken (T305 B's acceptance: unrelated families do not contend).
    spins: AtomicU64,
    // published by every section with interrupts off, under the family's lock (`Session::end`; a frame operation's own, `frames_moved`)
    frames: AtomicU64,
    charged: AtomicU64,
    dma: AtomicU64,
    live: AtomicU64,
    /// The heap's bytes of index promised to this family's VMOs and not built (OD228), published inside the ledger's gate.
    promised: AtomicU64,
    // under `VMOSTORE`
    pins: AtomicU32,
    queued_drain: AtomicBool,
    queued_notice: AtomicBool,
    queued_reclaim: AtomicBool,
    queued_swap: AtomicBool,
    dead: AtomicBool,
}

// A family's heap beyond its VMOs' records is no more than what a VMO's record pays for it (`kcore::vmofam::FAMILY_CELL_BYTES`,
// `kcore/tests/record_bytes.rs`): the cell, as the heap's size class charges it, and its entries in the store's tables, each of which keeps room
// for every family at up to twice its count (the six lists of cells, and the tag table's generation and free-list entries).
const _: () = assert!(
    kcore::job::charged_bytes(core::mem::size_of::<[FamCell; 1]>() as u64) as usize
        + 2 * (6 * core::mem::size_of::<CellPtr>()
            + core::mem::size_of::<(u32, bool)>()
            + core::mem::size_of::<u32>())
        <= kcore::vmofam::FAMILY_CELL_BYTES
);

impl FamCell {
    fn new(tag: u32) -> FamCell {
        FamCell {
            store: klock::Spin::new(klock::Class::Vmo, tag, None),
            tag,
            spins: AtomicU64::new(0),
            frames: AtomicU64::new(0),
            charged: AtomicU64::new(0),
            dma: AtomicU64::new(0),
            live: AtomicU64::new(0),
            promised: AtomicU64::new(0),
            pins: AtomicU32::new(0),
            queued_drain: AtomicBool::new(false),
            queued_notice: AtomicBool::new(false),
            queued_reclaim: AtomicBool::new(false),
            queued_swap: AtomicBool::new(false),
            dead: AtomicBool::new(false),
        }
    }

    /// Take the family's lock, counting a wait.
    fn lock(&'static self) -> Guard<Option<Vmos>> {
        if let Some(g) = self.store.try_lock() {
            return g;
        }
        self.spins.fetch_add(1, Ordering::Relaxed);
        FAMILY_SPINS.fetch_add(1, Ordering::Relaxed);
        self.store.lock()
    }
}

/// A cell's address, kept by the store (`Send`: the cell is reached only under its lock or through atomics).
#[derive(Clone, Copy, PartialEq, Eq)]
struct CellPtr(*const FamCell);

// SAFETY: a `CellPtr` is an address; what it points to is a `FamCell`, whose mutable state is behind its lock or in atomics.
unsafe impl Send for CellPtr {}

impl CellPtr {
    const NONE: CellPtr = CellPtr(core::ptr::null());

    /// The cell. SAFETY (callers): the cell is alive: pinned, or reached through a live region's key, or the caller holds `VMOSTORE` and found
    /// it in the table.
    unsafe fn cell(self) -> &'static FamCell {
        // SAFETY: the caller's promise; a cell is freed only when it is dead and unpinned (`unpin`).
        unsafe { &*self.0 }
    }
}

/// What belongs to no family (`VMOSTORE`).
struct Store {
    tags: FamSlots,
    /// The cell of each tag's slot (`FamSlots::index_of`); `NONE` for a free slot.
    cells: ChunkVec<CellPtr>,
    /// The families with VMOs dying in batches: each at most once (the cell's `queued_drain`), and with room for every live family, so a push never
    /// allocates (KT9).
    drains: ChunkVec<CellPtr>,
    /// The families with a dirty notice owed to a pager (T317), each at most once (`queued_notice`).
    notices: ChunkVec<CellPtr>,
    /// The families a reclaim sweep may find a clean page of a pager's VMO in (T321, `Vmos::has_reclaim`), each at most once (`queued_reclaim`); the
    /// sweep pops one and its section's end puts it back at the end, so the sweep goes round them.
    reclaim: ChunkVec<CellPtr>,
    /// The families the swap-out sweep may find a resident anonymous page in (T324, `Vmos::has_swap`), each at most once (`queued_swap`), as `reclaim`.
    swap: ChunkVec<CellPtr>,
    /// The pages pagers must supply that calls' accesses found absent, one per thread (`pager_after_call` of the thread reads its own: T324 smoke 47061581984,
    /// where one slot for the machine let another hart's call take a need that was not its).
    need: kcore::pager::NeedSlots,
    zero: Option<Pfn>,
    /// The family of the kernel's own VMOs (the self-tests' lazy regions in its address space): pinned for ever.
    kernel: CellPtr,
}

static STORE: Lock<Option<Store>> = klock::Spin::new(klock::Class::VmoStore, 0, None);
/// The store a section of an id of no family is over (instance 0 of `VMO`, never a family's tag): always empty, every operation on it finds
/// nothing. Its tag (`1 << 20`, generation 1 of slot "0") is one `FamSlots` never hands out.
static VOID: Lock<Option<Vmos>> = klock::Spin::new(klock::Class::Vmo, 0, None);
const VOID_TAG: u32 = 1 << 20;

/// The DMA pages every family holds (the sum of their published `dma`), and the backstop over them (PL8).
static DMA_TOTAL: AtomicU64 = AtomicU64::new(0);
static DMA_CAP: AtomicU64 = AtomicU64::new(abi::limits::MAX_DMA_TOTAL_PAGES);
/// The heap's bytes of index promised to every family's VMOs and not built (OD228: the sum of their published `promised`), changed inside the ledger's gate
/// held: the heap's promised headroom is set from it at every section's end (`heap::at_section_end`).
static PROMISED: AtomicU64 = AtomicU64::new(0);
/// Frames between two families (`pager_supply`'s phases): taken out of one and not yet in the other. Changed with interrupts off (a section's end, under the family's lock).
static TRANSIT: AtomicI64 = AtomicI64::new(0);
/// The heap's bytes of index promised to the VMOs of every family and not built (OD228; `debug_stat` 259).
pub fn promised_bytes() -> u64 {
    PROMISED.load(Ordering::Acquire)
}

/// Waits for a family's lock, over every family (`debug_stat` 247).
static FAMILY_SPINS: AtomicU64 = AtomicU64::new(0);
/// T311: the entries of the ledger's gate by a page fault's sections (`debug_stat` 264), and the charges made in them (265: a fault charges nothing,
/// OD224 Q2(a); it reaches the ledger only to credit what a copy-on-write takeover or a merge gives back).
static FAULT_JOBS_TAKES: AtomicU64 = AtomicU64::new(0);
static FAULT_CHARGES: AtomicU64 = AtomicU64::new(0);

/// `debug_stat` 264 and 265 (T311): the entries of the ledger's gate by page faults' sections since boot, and the charges they made.
pub fn fault_ledger_stats() -> (u64, u64) {
    (
        FAULT_JOBS_TAKES.load(Ordering::Relaxed),
        FAULT_CHARGES.load(Ordering::Relaxed),
    )
}

/// A frame operation of this hart's open section moved `delta` frames out of the leaf (negative: back into it), interrupts off (`kmem::
/// SectionLeaf::op_end`, T311): they are its family's, published now, so the ledger's audit, which stops the hart only with interrupts on, sees the frames and their
/// owner change together. The section's end publishes the family's totals again if anything else moved them (`Session::end`).
pub fn frames_moved(delta: i64) {
    let at = crate::percpu::this().mem_open.load(Ordering::Relaxed);
    debug_assert!(
        at != 0,
        "a section's frame operation with no family's section open on this hart"
    );
    if at == 0 {
        // (a kernel bug, caught above in a debug kernel: the frames are counted as in transit, so the audit's sum stays exact at this moment; nothing
        // takes them back from `TRANSIT` later, so the skew is permanent: the audit then reports it, which is the point)
        TRANSIT.fetch_add(delta, Ordering::AcqRel);
        return;
    }
    // SAFETY: `mem_open` is the open section's cell (`Session::open_cell` sets it and `end` clears it while the family's lock is held): alive, as
    // that section's cell is (see `end`).
    let cell = unsafe { CellPtr(at as *const FamCell).cell() };
    // (a frame given back here was counted in the family's published frames, unless the section is inside the ledger's gate or holds the hart's frame
    // operations to its end (`Session::take_tail`: no operation of it publishes): a dying DMA VMO's frames, which are counted as DMA, and a frame in transit
    // go back only so; the audit, which stops the other harts, reads between sections, where the section's end has stored the totals again)
    if delta >= 0 {
        cell.frames
            .fetch_add(delta.unsigned_abs(), Ordering::AcqRel);
    } else {
        cell.frames
            .fetch_sub(delta.unsigned_abs(), Ordering::AcqRel);
    }
}

/// Family cells on the heap: made and not yet freed (`debug_stat` 250; at rest it equals the families alive, 249, as a dead family's cell goes with
/// its last pin).
static CELLS: AtomicU64 = AtomicU64::new(0);

#[allow(clippy::expect_used)] // INVARIANT: `init` fills the store at boot, before any session
fn store<'a>(g: &'a mut klock::Guard<'_, Option<Store>, crate::bkl::Machine>) -> &'a mut Store {
    g.as_mut().expect("vmofam::init was not called")
}

/// Make the store, the void and the kernel's family (boot, one hart; `kmem::init`, which made the zero frame).
#[allow(clippy::expect_used)] // INVARIANT: boot code: a kernel that cannot hold its first family cannot run
#[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under (the store, made once)
pub fn init(zero: Option<Pfn>, dma_cap: u64) {
    DMA_CAP.store(dma_cap, Ordering::Relaxed);
    // AB3, T261 (test builds): the generations start near their ends, `ff=vmogen:..` for every family's VMO slots and `ff=vmotag:..` for
    // the families' tags, so the end-of-range boot reaches their retirement in a few creations (CNT1)
    if let Some(n) = crate::dtb::ff_value("vmogen") {
        FIRST_VMO_GEN.store(u32::try_from(n).unwrap_or(u32::MAX), Ordering::Relaxed);
    }
    let mut tags = FamSlots::new();
    if let Some(n) = crate::dtb::ff_value("vmotag") {
        tags.set_first_generation(u32::try_from(n).unwrap_or(u32::MAX));
    }
    *VOID.lock() = Some(Vmos::new_family(VOID_TAG, 0, None));
    *STORE.lock() = Some(Store {
        tags,
        cells: ChunkVec::new(),
        drains: ChunkVec::new(),
        notices: ChunkVec::new(),
        reclaim: ChunkVec::new(),
        swap: ChunkVec::new(),
        need: kcore::pager::NeedSlots::new(),
        zero,
        kernel: CellPtr::NONE,
    });
    let cell = new_family().expect("the kernel's own VMO family");
    let mut st = STORE.lock();
    store(&mut st).kernel = cell; // (its pin from `new_family` is never given back)
}

/// A new family: a tag, a cell (on the heap: its address is its key), its place in the table, and room in the lists; pinned once, for the
/// caller. `NoMemory` without room (nothing is kept).
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: live < MAX_FAMILIES, so live + 1 does not overflow
fn new_family() -> Result<CellPtr, Status> {
    let (tag, zero) = {
        let mut g = STORE.lock();
        let st = store(&mut g);
        st.tags.reserve()?;
        let live = st.tags.live() + 1;
        // (in blocks of at most the stated order, OD227 point 7: the lists grow with the families, up to 2^20)
        let room = |v: &mut ChunkVec<CellPtr>| v.try_reserve(live.saturating_sub(v.len()));
        room(&mut st.drains).map_err(|_| Status::NoMemory)?;
        room(&mut st.notices).map_err(|_| Status::NoMemory)?;
        room(&mut st.reclaim).map_err(|_| Status::NoMemory)?;
        room(&mut st.swap).map_err(|_| Status::NoMemory)?;
        st.cells.try_reserve(1).map_err(|_| Status::NoMemory)?;
        let tag = st.tags.alloc();
        // (the tag's place in the table, made in this section with the room just reserved: at most one slot is new, and a second creator's
        // section cannot take that room first)
        if let Some(i) = st.tags.index_of(tag) {
            while st.cells.len() <= i {
                st.cells.push(CellPtr::NONE);
            }
        }
        (tag, st.zero)
    };
    // (the cell, the one allocation that is not room in the store's lists, is made with no lock held)
    let made = make_cell(tag, zero);
    let mut g = STORE.lock();
    let st = store(&mut g);
    let Some(cell) = made else {
        st.tags.free(tag);
        return Err(Status::NoMemory);
    };
    if let Some(c) = st.tags.index_of(tag).and_then(|i| st.cells.get_mut(i)) {
        *c = cell;
    }
    CELLS.fetch_add(1, Ordering::Relaxed);
    Ok(cell)
}

/// A family's cell on the heap, at the address that is its key, with its store and one pin; `None` without memory. A frame of its own: the
/// cell is built in the box, not carried through the caller's (KT13).
#[inline(never)]
fn make_cell(tag: u32, zero: Option<Pfn>) -> Option<CellPtr> {
    let mut b = kcore::fbox::FBox::try_new_with(|| FamCell::new(tag)).ok()?;
    let key = &*b as *const FamCell as u64;
    fill_store(&mut b, key, zero);
    b.pins.store(1, Ordering::Relaxed);
    Some(CellPtr(Box::into_raw(b.into_box()) as *const FamCell))
}

/// The family's store, made in its cell (a frame of its own: KT13).
#[inline(never)]
fn fill_store(cell: &mut FamCell, key: u64, zero: Option<Pfn>) {
    *cell.store.get_mut() = Some(Vmos::new_family(cell.tag, key, zero));
    if let Some(v) = cell.store.get_mut().as_mut() {
        v.set_first_generation(FIRST_VMO_GEN.load(Ordering::Relaxed));
    }
}

/// The generation every family's VMO slots start at (0, except in a test build booted with `ff=vmogen:..`, set once by `init`).
static FIRST_VMO_GEN: AtomicU32 = AtomicU32::new(0);

/// The cell of the family of `id` (by its tag), pinned; `None` if no family has that tag now.
fn lookup(id: u64) -> Option<CellPtr> {
    let mut g = STORE.lock();
    let st = store(&mut g);
    let i = st.tags.index_of(Vmos::tag_of(id))?;
    let cell = *st.cells.get(i)?;
    if cell == CellPtr::NONE {
        return None;
    }
    // SAFETY: found in the table under `VMOSTORE`: alive.
    unsafe { cell.cell() }.pins.fetch_add(1, Ordering::Relaxed);
    Some(cell)
}

/// Give a pin back; the cell goes when it is dead and this was the last (its lock was let go before: the caller's section ended).
fn unpin(cell: CellPtr) {
    let free = {
        let _g = STORE.lock();
        // SAFETY: the caller's pin keeps it alive until here.
        let c = unsafe { cell.cell() };
        let left = c.pins.load(Ordering::Relaxed).saturating_sub(1);
        c.pins.store(left, Ordering::Relaxed);
        left == 0 && c.dead.load(Ordering::Relaxed)
    };
    if free {
        // SAFETY: the cell was made by `new_family` as a leaked one-element box; it is dead (out of the table: no lookup finds it), no pin is
        // left, and no region names it (a family with a region is not empty, so not dead): nothing else reaches it, and its lock is free.
        drop(unsafe { Box::from_raw(cell.0 as *mut [FamCell; 1]) });
        CELLS.fetch_sub(1, Ordering::Relaxed);
    }
}

/// A `kernel_as` session's states: the kernel's own family, the frames, the ledger and the kernel's address space.
pub struct MemAsParts<'g> {
    pub mm: &'g mut Mm<DirectMap>,
    pub vmos: &'g mut Vmos,
    /// The session's ledger (inside its gate, taken with the hart's frame operations held).
    pub jobs: &'g mut dyn JobsAt,
    pub aspace: &'g mut AddressSpace,
}

/// The open section's family.
struct Open {
    /// `NONE`: the void.
    cell: CellPtr,
    guard: Guard<Option<Vmos>>,
    /// The session holds a pin on the cell (given back when the section ends).
    pinned: bool,
}

/// A section's ledger (T311; LGS3): the ledger's gate (`kmem::ledger_gate`, where `JOBS` was taken) is entered at its first reach (`JobsAt::ledger`,
/// a charge or a credit) and kept to the section's end, so the frame ledger's audit never reads the ledger between a charge and the family's
/// publish of it. A promised build marks the hart (`PerHart::promise_build`), so the heap pays it from the promise.
struct Ledger {
    gate: Option<crate::kmem::Gate>,
    /// The ledger's charges on this hart when this section entered the gate (a fault's section counts what it charged, `debug_stat` 265: the
    /// section stays on its hart, interrupts off, while it is inside).
    charges_at: u64,
    /// A page fault's session (`Session::fault`).
    fault: bool,
}

impl Ledger {
    /// Enter the gate if this section is not inside it (the heap's headroom settled at the entry, OD227).
    fn take(&mut self) {
        if self.gate.is_some() {
            return;
        }
        let gate = crate::kmem::ledger_gate(self.fault);
        let j = crate::kmem::ledger();
        self.charges_at = j.charges_on(j.here());
        if self.fault {
            FAULT_JOBS_TAKES.fetch_add(1, Ordering::Relaxed);
        }
        self.gate = Some(gate);
    }

    /// Leave the gate (a fault's charges counted first).
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: the hart's charge count only grows, from `charges_at`
    fn drop_held(&mut self) {
        if let Some(g) = self.gate.take() {
            if self.fault {
                let j = crate::kmem::ledger();
                FAULT_CHARGES.fetch_add(
                    j.charges_on(j.here()).wrapping_sub(self.charges_at),
                    Ordering::Relaxed,
                );
            }
            drop(g);
        }
    }
}

impl JobsAt for Ledger {
    fn ledger(&mut self) -> &Jobs {
        self.take();
        crate::kmem::ledger()
    }

    fn heads(&self) -> &kcore::jobhead::JobHeads {
        crate::kmem::job_heads()
    }

    fn machine(&self) -> &kcore::machine::Machine {
        crate::kmem::machine()
    }

    fn processes(&self, id: kcore::job::JobId) -> u64 {
        crate::kmem::ledger().processes(id)
    }

    /// The gate around `f` alone when the section is not inside it.
    fn with(&mut self, f: &mut dyn FnMut(&Jobs)) {
        let kept = self.gate.is_some();
        self.take();
        f(crate::kmem::ledger());
        if !kept {
            self.drop_held();
        }
    }

    fn promised_build(&mut self, f: &mut dyn FnMut()) {
        let me = crate::percpu::this();
        me.promise_build.fetch_add(1, Ordering::Relaxed);
        f();
        me.promise_build.fetch_sub(1, Ordering::Relaxed);
    }
}

/// How code reaches the families, the ledger and the frames (`MemAccess`): one section at a time, family first. Not `Send`; not kept across a
/// switch or an access that can fault (a fault takes the same locks). Dropping it ends the section.
pub struct Session {
    open: Option<Open>,
    jobs: Ledger,
    kas: Option<Held<'static, AddressSpace>>,
    /// The tail was taken (`take_tail`: the ledger's gate, the kernel's space, the whole-run hold, for `MemAccess::mm`, `jobs_mm` and a `kernel_as` session).
    whole_run: bool,
    /// The session holds its hart's frame operations to the section's end (`kmem::op_hold`, MLK1: no lock; interrupts stay off): no frame operation of it publishes
    /// to the family, the section's end does (otherwise each operation publishes its own).
    hold: bool,
    /// This session holds its hart's view of the frame database (`kmem::section_mm_claim`: from a section's open or a whole-run take to its end), through
    /// which each frame operation is one with interrupts off.
    claimed: Option<crate::kmem::SectionClaim>,
    /// A call's session: a pager need its sections found goes to the store's slot when the section ends (`pager_after_call` reads it there);
    /// otherwise it stays here for the owner (`take_need`).
    call: bool,
    need: Option<PagerNeed>,
    transit: i64,
    /// With the kernel's own address space (`KASPACE`), between the ledger's gate and the frame operations.
    with_kas: bool,
}

impl Session {
    /// A session for a call: a pager need goes to the store's slot.
    pub fn call() -> Session {
        Session::with(true, false)
    }

    /// A session whose owner reads the pager need itself (`take_need`): a fault, a copy for a call whose need is the slot's business only if
    /// the owner says so.
    pub fn local() -> Session {
        Session::with(false, false)
    }

    /// A page fault's session (a local one): its entries of the ledger's gate and the waits of its sections are counted apart (`debug_stat` 264 to 269).
    pub fn fault() -> Session {
        let mut s = Session::with(false, false);
        s.jobs.fault = true;
        s
    }

    fn with(call: bool, with_kas: bool) -> Session {
        Session {
            open: None,
            jobs: Ledger {
                gate: None,
                charges_at: 0,
                fault: false,
            },
            kas: None,
            whole_run: false,
            hold: false,
            claimed: None,
            call,
            need: None,
            transit: 0,
            with_kas,
        }
    }

    /// The kernel's own family, the ledger, the kernel's address space and the frames (the kernel's page-fault handler and the self-tests):
    /// `parts_as`.
    pub fn kernel_as() -> Session {
        let mut s = Session::with(false, true);
        let kernel = {
            let mut g = STORE.lock();
            store(&mut g).kernel
        };
        s.open_cell(kernel, false);
        s
    }

    /// The pager need a section of this session found (a local session).
    pub fn take_need(&mut self) -> Option<PagerNeed> {
        self.end();
        self.need.take()
    }

    /// The kernel's family's section with its address space (a session from `kernel_as`), borrowed from the session.
    #[allow(clippy::expect_used)] // INVARIANT: a `kernel_as` session holds its family and every lock while it lives (its methods are not used)
    pub fn parts_as(&mut self) -> MemAsParts<'_> {
        let open = self.open.as_mut().expect("a kernel_as session");
        MemAsParts {
            vmos: open.guard.as_mut().expect("a family's store"),
            mm: crate::kmem::section_mm(self.claimed.as_mut().expect("a claimed view")),
            jobs: &mut self.jobs,
            aspace: self.kas.as_mut().and_then(|g| g.as_mut()).expect("KASPACE"),
        }
    }

    /// Hold what comes after the family (or alone) to the section's end: the ledger's gate, the kernel's space if asked, and the hart's frame operations (what
    /// asks for the frame database or the ledger outright, and the kernel's own sessions). MLK1: no `FRAME`; the section's frame operations are counted by its
    /// end, as they were with `FRAME` held to it.
    fn take_tail(&mut self) {
        if !self.whole_run {
            // (the ledger's gate first: the audit stops the other harts, so none is inside it, and the order the locks keep is the same)
            self.jobs.take();
            if self.with_kas {
                self.kas = Some(crate::kmem::KASPACE.lock());
            }
            self.hold = crate::kmem::op_hold();
            self.whole_run = true;
            self.claim();
        }
    }

    /// Claim this hart's view of the frame database for this session (a family's lock or the whole-run hold is on: interrupts are off).
    fn claim(&mut self) {
        if self.claimed.is_none() {
            self.claimed = Some(crate::kmem::section_mm_claim());
        }
    }

    /// The view this session claimed, borrowed from it.
    #[allow(clippy::expect_used)] // INVARIANT: called after `claim` (an open section or a whole-run take), before `drop_tail`
    fn view(&mut self) -> &mut Mm<DirectMap> {
        crate::kmem::section_mm(self.claimed.as_mut().expect("a claimed view"))
    }

    /// Let what comes after the family go (the view given back first): the hart's frame operations, the kernel's space, the ledger's gate.
    fn drop_tail(&mut self) {
        if let Some(claim) = self.claimed.take() {
            crate::kmem::section_mm_release(claim);
        }
        if core::mem::take(&mut self.hold) {
            crate::kmem::op_release();
        }
        self.whole_run = false;
        self.kas = None;
        self.jobs.drop_held();
    }

    /// Open the section of `cell` (`NONE`: the void), the session holding a pin on it if `pinned`.
    fn open_cell(&mut self, cell: CellPtr, pinned: bool) {
        self.end();
        // (T335 slice E, OD285: the running thread logs what this section copies, and has room to remember the family before its lock is taken; with
        // none, the section refuses a change it would log, as for no room in the log)
        // (the thread and its record read together with interrupts off, on whichever hart it is on then: both are the thread's, wherever it moves)
        // SAFETY: pinned by the caller, or named by a live region's key, or the kernel's family (pinned for ever).
        let id = (cell != CellPtr::NONE).then(|| u64::from(unsafe { cell.cell() }.tag) << 32);
        let (logger, room) =
            crate::percpu::owed(|running, o| (running, id.is_none_or(|id| o.room_for(id).is_ok())));
        let mut guard = if cell == CellPtr::NONE {
            VOID.lock()
        } else {
            // SAFETY: pinned by the caller, or named by a live region's key, or the kernel's family (pinned for ever).
            unsafe { cell.cell() }.lock()
        };
        // (the hart's open family: what this section's frame operations publish to, T311; set with the family's lock held, interrupts off)
        self.claim();
        let me = crate::percpu::this();
        me.mem_open.store(cell.0 as usize, Ordering::Relaxed);
        me.mem_fault.store(self.jobs.fault, Ordering::Relaxed);
        if self.with_kas {
            self.take_tail();
        }
        if let Some(v) = guard.as_mut() {
            v.set_logger(logger);
            if !room {
                v.refuse_logging();
            }
            // (what is left of the DMA backstop for this family: the cap less every other family's pages; only calls, which the object lock
            // serializes, make DMA pages, so the others cannot grow meanwhile)
            let others = if cell == CellPtr::NONE {
                DMA_TOTAL.load(Ordering::Acquire)
            } else {
                // SAFETY: as above.
                let mine = unsafe { cell.cell() }.dma.load(Ordering::Acquire);
                DMA_TOTAL.load(Ordering::Acquire).saturating_sub(mine)
            };
            // (the share is what this family's VMOs may hold together: `dma_begin` takes off what they hold)
            let cap = DMA_CAP.load(Ordering::Relaxed);
            v.set_dma_share(cap, cap.saturating_sub(others));
        }
        self.open = Some(Open {
            cell,
            guard,
            pinned,
        });
    }

    /// End the open section: the family's totals published (interrupts off, the family's lock held), the locks after it let go, then what the store must know
    /// (under `VMOSTORE`, a leaf: a drain owed, a need for the slot, the family gone; a copy sync owed goes with the thread), then the family's lock; then a pin given
    /// back (the cell freed with it if it was the last of a dead family).
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: DMA counts are page counts far below 2^63; the published total moves by this family's change
    fn end(&mut self) {
        let Some(mut open) = self.open.take() else {
            self.end_alone();
            return;
        };
        let me = crate::percpu::this();
        if open.cell == CellPtr::NONE {
            debug_assert!(
                open.guard.as_ref().is_none_or(|v| v.is_empty()),
                "nothing is made in the store of no family"
            );
            self.end_alone();
            me.mem_open.store(0, Ordering::Relaxed);
            me.mem_fault.store(false, Ordering::Relaxed);
            drop(open.guard);
            return;
        }
        // SAFETY: the open section's cell: pinned, or kept by a live region, or the kernel's.
        let cell = unsafe { open.cell.cell() };
        let Some(vmos) = open.guard.as_mut() else {
            self.end_alone();
            me.mem_open.store(0, Ordering::Relaxed);
            me.mem_fault.store(false, Ordering::Relaxed);
            return;
        };
        let t: VmoTotals = vmos.totals();
        cell.live.store(t.live, Ordering::Release);
        self.publish(cell, &t);
        let need = vmos.take_need();
        self.drop_tail();
        // (no frame operation of this hart publishes to the family once its section is over)
        me.mem_open.store(0, Ordering::Relaxed);
        me.mem_fault.store(false, Ordering::Relaxed);
        // (T335 slice E, OD285: what this section left its thread owing, a sync of the copies it logged here and its own space's flush, goes with the
        // thread, which syncs it before it runs on; no list, no global flag)
        let owed = vmos.take_owed();
        if owed != (false, false) {
            let id = u64::from(cell.tag) << 32;
            let noted = crate::percpu::owed(|_, o| o.note(id, owed));
            debug_assert!(noted, "room was made for the family as its section opened");
        }
        // (a VMO this section left dying is the thread's to wait for, as its copies are: the thread's own return drains, `calls::cow_sync`, and a hot
        // call's quiet return looks at this and not at the global `DRAIN_PENDING`, so a thread that left nothing dying never pays for another's drain)
        if vmos.take_left_dying() {
            crate::percpu::owed(|_, o| o.owe_drain());
        }
        let dying = vmos.has_dying() && !cell.queued_drain.load(Ordering::Acquire);
        let notice = vmos.has_notices() && !cell.queued_notice.load(Ordering::Acquire);
        let reclaim = vmos.has_reclaim() && !cell.queued_reclaim.load(Ordering::Acquire);
        let swap = vmos.has_swap() && !cell.queued_swap.load(Ordering::Acquire);
        let empty = vmos.is_empty() && !cell.dead.load(Ordering::Acquire);
        let to_slot = if self.call { need } else { None };
        if !self.call && need.is_some() {
            self.need = need;
        }
        // (the family that went is pinned by `tell_store` as well, so its cell outlives its own lock's release: a pin for the session's own,
        // if it had one, and that one, each given back)
        let gone = (dying || notice || reclaim || swap || empty || to_slot.is_some())
            && tell_store(open.cell, (dying, notice, reclaim, swap, empty), to_slot);
        drop(open.guard);
        if open.pinned {
            unpin(open.cell);
        }
        if gone {
            unpin(open.cell);
        }
    }

    /// The end of a session's work outside any family's section: frames it moved between families counted (one atomic add), the tail let go.
    fn end_alone(&mut self) {
        if self.transit != 0 {
            TRANSIT.fetch_add(self.transit, Ordering::AcqRel);
            self.transit = 0;
        }
        self.drop_tail();
    }

    /// The family's totals published for the ledger's audit (J6, T311). The charge and the promises inside the ledger's gate, if the section took it (a
    /// section that did not charged and credited nothing); the frames, the DMA pages and the frames in transit with interrupts off (under the family's lock), stored here only
    /// if they moved otherwise than by this section's frame operations, which published their own (`frames_moved`). A frame of its own (KT13).
    #[inline(never)]
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: DMA counts are page counts far below 2^63; the published total moves by this family's change
    fn publish(&mut self, cell: &FamCell, t: &VmoTotals) {
        let ledgered = self.jobs.gate.is_some();
        if ledgered {
            cell.charged.store(t.charged, Ordering::Release);
        } else {
            debug_assert_eq!(
                cell.charged.load(Ordering::Acquire),
                t.charged,
                "a section outside the ledger's gate changed its family's charge"
            );
        }
        self.publish_promised(&cell.promised, t.promised);
        let dma_was = cell.dma.load(Ordering::Acquire);
        let moved = cell.frames.load(Ordering::Acquire) != t.frames
            || dma_was != t.dma
            || self.transit != 0;
        // (the frames its operations moved are published already, each as it went, so a section that moved frames only so (a fault's fresh
        // page, a free of the family's last reference) finds its family as it holds it and stores nothing here. One that let go of a frame
        // something else still holds (a decommit whose mappings a killed caller did not clear, a copy whose old page is mapped elsewhere until
        // the copy log is synced) holds fewer frames than its operations published: it publishes what it holds, as every section's end did
        // before T311, and the operation that frees such a frame later publishes the free, in the same family's section)
        if !moved {
            return;
        }
        // (the family's lock is held, so interrupts are off: the frames, the DMA pages and the frames in transit change in one stretch, which the audit, stopping the
        // other harts where they take interrupts, never reads half way)
        cell.frames.store(t.frames, Ordering::Release);
        let was = cell.dma.swap(t.dma, Ordering::AcqRel);
        if t.dma >= was {
            DMA_TOTAL.fetch_add(t.dma - was, Ordering::AcqRel);
        } else {
            DMA_TOTAL.fetch_sub(was - t.dma, Ordering::AcqRel);
        }
        // (frames between two families are counted in the section that moved them)
        if self.transit != 0 {
            TRANSIT.fetch_add(self.transit, Ordering::AcqRel);
            self.transit = 0;
        }
    }

    /// OD228: the family's index bytes promised and not built published, and the heap's promised headroom set from the total over families and
    /// the grant this section charged (inside the ledger's gate), or from the total alone (a section without it: a fault's build lowered a promise, T311).
    /// A frame of its own (KT13).
    #[inline(never)]
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: the total is the sum of the families' published values, each a byte count far below 2^63, and moves by this family's change
    fn publish_promised(&mut self, cell_promised: &AtomicU64, promised: u64) {
        let was = cell_promised.swap(promised, Ordering::AcqRel);
        if promised >= was {
            PROMISED.fetch_add(promised - was, Ordering::AcqRel);
        } else {
            PROMISED.fetch_sub(was - promised, Ordering::AcqRel);
        }
        // (nothing to hand over, no promise changed and the heap's promised part not moved since it was last set: it is right as it is, and the
        // section costs it nothing)
        match self.jobs.gate.as_ref().map(|_| crate::kmem::ledger()) {
            Some(jobs) => {
                if promised != was || jobs.heap_grant() != 0 || crate::heap::promise_moved() {
                    crate::heap::at_section_end();
                }
            }
            None => {
                debug_assert!(promised <= was, "a promise grew with no charge");
                if promised != was || crate::heap::promise_moved() {
                    crate::heap::at_section_end_unledgered();
                }
            }
        }
    }

    /// The open section, as a `Sec`.
    #[allow(clippy::expect_used)] // INVARIANT: called right after `open_cell`, which opened a section and took the locks after it
    fn sec(&mut self) -> Sec<'_, DirectMap> {
        let open = self.open.as_mut().expect("an open section");
        Sec {
            vmos: open.guard.as_mut().expect("a family's store"),
            mm: crate::kmem::section_mm(self.claimed.as_mut().expect("a claimed view")),
            jobs: &mut self.jobs,
        }
    }
}

/// What a section's end tells the store (`VMOSTORE`, taken here: the family's lock held, the ledger's gate let go): the family
/// has VMOs dying, or is empty; a need for the slot. Whether this took a pin on the cell (the family has gone: the cell must outlive its own lock's
/// release, and goes with the last pin). A frame of its own (KT13).
#[inline(never)]
fn tell_store(
    at: CellPtr,
    (dying, notice, reclaim, swap, empty): (bool, bool, bool, bool, bool),
    to_slot: Option<PagerNeed>,
) -> bool {
    // SAFETY: the caller's open section's cell: pinned, or kept by a live region, or the kernel's.
    let cell = unsafe { at.cell() };
    let mut g = STORE.lock();
    let st = store(&mut g);
    // (whether a family is on a list is decided here, under the store's lock, where the pops clear it: each list holds a family at most once,
    // which is the room it keeps)
    if dying && !cell.queued_drain.load(Ordering::Acquire) {
        st.drains.push(at);
        cell.queued_drain.store(true, Ordering::Release);
        kcore::aspace::DRAIN_PENDING.store(true, Ordering::Release);
    }
    if notice && !cell.queued_notice.load(Ordering::Acquire) {
        st.notices.push(at);
        cell.queued_notice.store(true, Ordering::Release);
        kcore::aspace::NOTICE_PENDING.store(true, Ordering::Release);
    }
    if reclaim && !cell.queued_reclaim.load(Ordering::Acquire) {
        st.reclaim.push(at);
        cell.queued_reclaim.store(true, Ordering::Release);
        kcore::reclaim::RECLAIM_PENDING.store(true, Ordering::Release);
    }
    if swap && !cell.queued_swap.load(Ordering::Acquire) {
        st.swap.push(at);
        cell.queued_swap.store(true, Ordering::Release);
        kcore::swap::SWAP_PENDING.store(true, Ordering::Release);
    }
    if let Some(n) = to_slot {
        // (a call's session ends in the thread that made the call: the need is that thread's)
        st.need.put(crate::thread::current(), n);
        kcore::aspace::PAGER_NEED_PENDING.store(true, Ordering::Release);
    }
    // A family still on a list is not retired, though it is empty (a pop may have handed it out and its section re-queued it, and another
    // section emptied it since): the list holds its address, so it stays alive until the pop that takes it off opens a section, whose end
    // retires it then. So a family on a list is never dead, and a pop never finds a cell that was freed.
    // (a family with nothing left has nothing to sweep: it leaves the reclaim list here, or its flag would keep it from being retired with no pressure
    // to pop it)
    if empty && cell.queued_reclaim.load(Ordering::Acquire) {
        if let Some(i) = st.reclaim.iter().position(|c| *c == at) {
            st.reclaim.remove(i);
        }
        cell.queued_reclaim.store(false, Ordering::Release);
    }
    if empty && cell.queued_swap.load(Ordering::Acquire) {
        if let Some(i) = st.swap.iter().position(|c| *c == at) {
            st.swap.remove(i);
        }
        cell.queued_swap.store(false, Ordering::Release);
    }
    let queued = cell.queued_swap.load(Ordering::Acquire)
        || cell.queued_drain.load(Ordering::Acquire)
        || cell.queued_notice.load(Ordering::Acquire)
        || cell.queued_reclaim.load(Ordering::Acquire);
    if empty && at != st.kernel && !queued {
        // the family has gone: its tag is never valid again (CNT1)
        if let Some(i) = st.tags.index_of(cell.tag) {
            if let Some(c) = st.cells.get_mut(i) {
                *c = CellPtr::NONE;
            }
        }
        st.tags.free(cell.tag);
        cell.dead.store(true, Ordering::Release);
        cell.pins.fetch_add(1, Ordering::Relaxed);
        return true;
    }
    false
}

impl Drop for Session {
    fn drop(&mut self) {
        self.end();
    }
}

impl MemAccess<DirectMap> for Session {
    fn fam_keyed(&mut self, id: u64, key: u64) -> Sec<'_, DirectMap> {
        let same = self.open.as_ref().is_some_and(|o| {
            if key != 0 {
                o.cell.0 as u64 == key
            } else {
                o.cell != CellPtr::NONE
                    // SAFETY: the open section's cell is alive (see `end`).
                    && unsafe { o.cell.cell() }.tag == Vmos::tag_of(id)
            }
        });
        if !same {
            self.end();
            if key != 0 {
                // (a region's key: the cell is alive while the region is, and the caller holds the region's address space)
                self.open_cell(CellPtr(key as *const FamCell), false);
            } else {
                match lookup(id) {
                    Some(c) => self.open_cell(c, true),
                    None => self.open_cell(CellPtr::NONE, false),
                }
            }
        }
        self.sec()
    }

    fn fresh(&mut self) -> Result<Sec<'_, DirectMap>, Status> {
        self.end();
        let cell = new_family()?;
        self.open_cell(cell, true);
        Ok(self.sec())
    }

    fn jobs(&mut self) -> &Jobs {
        self.jobs.ledger()
    }

    fn ledger(&mut self) -> &mut dyn JobsAt {
        &mut self.jobs
    }

    fn end(&mut self) {
        Session::end(self);
    }

    fn mm(&mut self) -> &mut Mm<DirectMap> {
        self.take_tail();
        self.view()
    }

    #[allow(clippy::expect_used)] // INVARIANT: take_tail took them and claimed the view
    fn jobs_mm(&mut self) -> (&mut dyn JobsAt, &mut Mm<DirectMap>) {
        self.take_tail();
        (
            &mut self.jobs,
            crate::kmem::section_mm(self.claimed.as_mut().expect("a claimed view")),
        )
    }

    fn transit(&mut self, delta: i64) {
        self.transit = self.transit.saturating_add(delta);
    }

    fn notices(&mut self) -> Option<Sec<'_, DirectMap>> {
        self.end();
        let next = {
            let mut g = STORE.lock();
            let st = store(&mut g);
            match st.notices.pop() {
                Some(c) => {
                    // SAFETY: on the list, so not dead (`tell_store` retires no family while it is queued), so alive; pinned here, under the
                    // store's lock.
                    let cell = unsafe { c.cell() };
                    cell.queued_notice.store(false, Ordering::Release);
                    cell.pins.fetch_add(1, Ordering::Relaxed);
                    Some(c)
                }
                None => {
                    kcore::aspace::NOTICE_PENDING.store(false, Ordering::Release);
                    None
                }
            }
        };
        let c = next?;
        self.open_cell(c, true);
        Some(self.sec())
    }

    fn reclaimable(&mut self) -> Option<Sec<'_, DirectMap>> {
        self.end();
        let next = {
            let mut g = STORE.lock();
            let st = store(&mut g);
            let first = if st.reclaim.is_empty() {
                None
            } else {
                st.reclaim.remove(0)
            };
            match first {
                Some(c) => {
                    // SAFETY: on the list, so not dead (`tell_store` retires no family while it is queued), so alive; pinned here, under the
                    // store's lock.
                    let cell = unsafe { c.cell() };
                    cell.queued_reclaim.store(false, Ordering::Release);
                    cell.pins.fetch_add(1, Ordering::Relaxed);
                    Some(c)
                }
                None => {
                    kcore::reclaim::RECLAIM_PENDING.store(false, Ordering::Release);
                    None
                }
            }
        };
        let c = next?;
        self.open_cell(c, true);
        Some(self.sec())
    }

    fn swappable(&mut self) -> Option<Sec<'_, DirectMap>> {
        self.end();
        let next = {
            let mut g = STORE.lock();
            let st = store(&mut g);
            let first = if st.swap.is_empty() {
                None
            } else {
                st.swap.remove(0)
            };
            match first {
                Some(c) => {
                    // SAFETY: on the list, so not dead (`tell_store` retires no family while it is queued), so alive; pinned here, under the
                    // store's lock.
                    let cell = unsafe { c.cell() };
                    cell.queued_swap.store(false, Ordering::Release);
                    cell.pins.fetch_add(1, Ordering::Relaxed);
                    Some(c)
                }
                None => {
                    kcore::swap::SWAP_PENDING.store(false, Ordering::Release);
                    None
                }
            }
        };
        let c = next?;
        self.open_cell(c, true);
        Some(self.sec())
    }
}

/// Families popped off the drains list by `drain_step` whose batch is under way (each goes back on the list at its section's end if it has
/// more). Changed with the store's lock held at the pop and after the section's end, so a `drain_step` that finds the list empty and this zero
/// knows that no VMO is dying anywhere.
static DRAINS_IN_FLIGHT: AtomicU64 = AtomicU64::new(0);

/// Give back up to `budget` pages of one family's dying VMOs (`Vmos::drain_dying`); whether any family still has some, **or is being drained
/// on another hart**: a caller that loops while this says so (`calls::drain_dying`, unless it holds the big lock: then it takes one step and
/// leaves the rest, which only the sleep paths that do not return to user mode do) returns only when nothing is dying, so a thread whose call
/// left a VMO dying is never back in user mode while another hart still holds that VMO's batches (the Fable review of the red epic gate
/// 47849355044's fix: the empty list seen while another hart had the family popped cleared `DRAIN_PENDING` and let the closer return with its
/// DMA pages still in the backstop).
pub fn drain_step(budget: usize) -> bool {
    let next = {
        let mut g = STORE.lock();
        let st = store(&mut g);
        match st.drains.pop() {
            Some(c) => {
                // SAFETY: on the list, so not dead (`tell_store` retires no family while it is queued), so alive; pinned here, under the store's
                // lock.
                let cell = unsafe { c.cell() };
                cell.queued_drain.store(false, Ordering::Release);
                cell.pins.fetch_add(1, Ordering::Relaxed);
                DRAINS_IN_FLIGHT.fetch_add(1, Ordering::AcqRel);
                Some(c)
            }
            None => {
                // (a batch under way on another hart puts its family back on the list at its end if it has more, and only then leaves the
                // count: the flag stays up, and the caller looks again, until it is done)
                if DRAINS_IN_FLIGHT.load(Ordering::Acquire) != 0 {
                    return true;
                }
                kcore::aspace::DRAIN_PENDING.store(false, Ordering::Release);
                None
            }
        }
    };
    let Some(c) = next else {
        return false;
    };
    {
        let mut s = Session::local();
        s.open_cell(c, true);
        let f = s.sec();
        let _ = f.vmos.drain_dying(f.mm, f.jobs, budget);
    } // (the section's end puts the family back on the list if it has more)
    DRAINS_IN_FLIGHT.fetch_sub(1, Ordering::AcqRel);
    true // (the next step pops the family again, another, or finds the list empty and nothing in flight, and clears the flag)
}

/// Take the pager need the calling thread's call left (another thread's is never taken: it is that thread's to wait for). The flag that says some need is
/// held stays up while another thread's is.
pub fn take_need() -> Option<PagerNeed> {
    let me = crate::thread::current();
    let mut g = STORE.lock();
    let st = store(&mut g);
    let n = st.need.take(me);
    kcore::aspace::PAGER_NEED_PENDING.store(st.need.any(), Ordering::Release);
    n
}

/// Put the calling thread's need in its slot (the call that waited for a pager's page: its `pager_after_call` reads it).
pub fn put_need(need: PagerNeed) {
    let me = crate::thread::current();
    let mut g = STORE.lock();
    store(&mut g).need.put(me, need);
    kcore::aspace::PAGER_NEED_PENDING.store(true, Ordering::Release);
}

/// Sum what every family published (under `VMOSTORE`, held by the caller).
fn sum(st: &Store) -> VmoTotals {
    let mut t = VmoTotals::default();
    for &c in st.cells.iter().filter(|&&c| c != CellPtr::NONE) {
        // SAFETY: in the table under `VMOSTORE`: alive.
        let cell = unsafe { c.cell() };
        #[allow(clippy::arithmetic_side_effects)] // INVARIANT: `VmoTotals`'s sum saturates
        {
            t += VmoTotals {
                live: cell.live.load(Ordering::Acquire),
                frames: cell.frames.load(Ordering::Acquire),
                charged: cell.charged.load(Ordering::Acquire),
                dma: cell.dma.load(Ordering::Acquire),
                promised: cell.promised.load(Ordering::Acquire),
            };
        }
    }
    t
}

/// The frame ledger's audit (J6): `f` runs with `VMOSTORE` held (no family is made or freed meanwhile), takes the locks after it that it needs
/// (the ledger's gate shut, `KPT`, `FRAME`), and calls the reader it is given **with `FRAME` held and every other hart stopped** (`quiesce`): what every family
/// published, summed, and the frames in transit between two families. Every section publishes with interrupts off, so none is half-published while the reader runs.
pub fn audit<R>(f: impl FnOnce(&dyn Fn() -> (VmoTotals, i64)) -> R) -> R {
    let mut g = STORE.lock();
    let st: &Store = store(&mut g);
    f(&|| (sum(st), TRANSIT.load(Ordering::Acquire)))
}

/// VMOs alive, over every family, as last published (`debug_stat` 204, the leak checks of the tests).
pub fn vmo_count() -> u64 {
    let mut g = STORE.lock();
    sum(store(&mut g)).live
}

/// Families alive.
pub fn family_count() -> usize {
    let mut g = STORE.lock();
    store(&mut g).tags.live()
}

/// Family cells on the heap (`debug_stat` 250).
pub fn cell_count() -> u64 {
    CELLS.load(Ordering::Relaxed)
}

/// Waits for a family's lock since boot, over every family (`debug_stat` 247).
pub fn family_spins() -> u64 {
    FAMILY_SPINS.load(Ordering::Relaxed)
}

/// Waits for the lock of the family of VMO `id` since it was made (`None`: no family has its tag).
pub fn spins_of(id: u64) -> Option<u64> {
    let c = lookup(id)?;
    // SAFETY: pinned by `lookup`.
    let n = unsafe { c.cell() }.spins.load(Ordering::Relaxed);
    unpin(c);
    Some(n)
}

/// For each family in turn, under its lock alone (no entry of the ledger's gate, no `FRAME`): `f` of its store (a debug count; a family made or gone meanwhile may
/// be missed or seen once, never twice).
pub fn each_family(mut f: impl FnMut(&Vmos)) {
    let mut i = 0usize;
    loop {
        let c = {
            let mut g = STORE.lock();
            let st = store(&mut g);
            let Some((at, &c)) = st
                .cells
                .iter()
                .enumerate()
                .skip(i)
                .find(|&(_, &c)| c != CellPtr::NONE)
            else {
                return;
            };
            i = at.saturating_add(1);
            // SAFETY: in the table under `VMOSTORE`: alive; pinned here.
            unsafe { c.cell() }.pins.fetch_add(1, Ordering::Relaxed);
            c
        };
        {
            // SAFETY: pinned above. (the lock itself, not `FamCell::lock`: a debug walk is not a wait the acceptance test counts)
            let g = unsafe { c.cell() }.store.lock();
            if let Some(v) = g.as_ref() {
                f(v);
            }
        }
        unpin(c);
    }
}

/// A swap area was attached (T324): every family's resident anonymous pages are candidates of the swap-out sweep now, so each family is marked due and put
/// on the swap list (a family made or gone meanwhile may be missed or seen once: a family made later marks itself when it makes a frame). One family's lock at
/// a time, no entry of the ledger's gate, no `FRAME`.
pub fn swap_mark_all_due() {
    let mut i = 0usize;
    loop {
        let c = {
            let mut g = STORE.lock();
            let st = store(&mut g);
            let Some((at, &c)) = st
                .cells
                .iter()
                .enumerate()
                .skip(i)
                .find(|&(_, &c)| c != CellPtr::NONE)
            else {
                return;
            };
            i = at.saturating_add(1);
            // SAFETY: in the table under `VMOSTORE`: alive; pinned here.
            unsafe { c.cell() }.pins.fetch_add(1, Ordering::Relaxed);
            c
        };
        {
            // SAFETY: pinned above.
            let cell = unsafe { c.cell() };
            let mut g = cell.store.lock();
            if let Some(v) = g.as_mut() {
                v.mark_swap_due();
                if v.has_swap() && !cell.queued_swap.load(Ordering::Acquire) {
                    // (the family is not empty, so it is not retired by this)
                    let _ = tell_store(c, (false, false, false, true, false), None);
                }
            }
        }
        unpin(c);
    }
}

/// A new VMO of a family of its own holding `bytes`, charged to `job` whole (the kernel's images and tables it hands to programs). QUOTA: the
/// job is at a limit; NO_MEMORY: no memory. A frame of its own (KT13).
#[inline(never)]
pub fn vmo_with_bytes(bytes: &[u8], job: kcore::job::JobId) -> Result<u64, Status> {
    let status = |e: kcore::aspace::VmoError| match e {
        kcore::aspace::VmoError::Quota => Status::Quota,
        _ => Status::NoMemory,
    };
    let mut mem = Session::call();
    let k = mem.fresh()?;
    k.vmos.reserve_one()?; // (KT9: the slot's room before anything changes)
    let pages = (bytes.len() as u64).div_ceil(4096).max(1);
    let id = k.vmos.create_in(k.jobs, pages, job).map_err(status)?;
    if let Err(e) = k.vmos.write(k.mm, k.jobs, id, 0, bytes) {
        let _ = k.vmos.release(k.mm, k.jobs, id);
        return Err(status(e));
    }
    Ok(id)
}

/// Let a reference on VMO `id` go (an object's, when its last handle went; a VMO made for a call that failed after). A frame of its own (KT13).
#[inline(never)]
pub fn release_vmo(id: u64) {
    let mut mem = Session::call();
    let f = mem.fam(id);
    let _ = f.vmos.release(f.mm, f.jobs, id);
}
