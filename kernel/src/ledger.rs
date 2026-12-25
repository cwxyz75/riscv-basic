//! The frame ledger (T294, OD187, OD192, KERNEL-V1-SPEC 4.7): every frame in use has an owner, and every owner is charged to a job or is
//! the kernel's own reserve. This module reads both sides and says whether they agree.
//!
//! **The physical side** (`in_use`): the frames the leaf allocator has handed out and not been given back, less the ones in the harts'
//! frame caches (free). They are held by the VMOs (plain, hidden, dying, detached, and DMA), the page tables of the processes and the
//! kernel's own table, the kernel stacks' pages, the heap (slabs and runs) and the IOMMU's structures; one more term, the
//! `baseline`, is what boot left that none of those count (read once, before the first process runs).
//!
//! **The charged side** (the root job's usage, which holds every job's, and the ledger's own account of kernel frames): `Pages` is the pages the VMOs
//! are charged (an ordinary VMO its whole size from the call that made it, a RESERVE VMO the pages `vmo_commit` committed, a pager's VMO the pages
//! supplied: OD192, T297; a frame is taken when a page is touched, with nothing more charged, so a frame may not be there yet) and the DMA VMOs'
//! pages. The page tables each process holds (charged exactly when a region is mapped, T297: the root and the tables its regions need) and the kernel
//! stack of each user thread are kernel memory: their jobs pay for them in kernel bytes, and their frames are the ledger's `kernel_frames`, inside
//! the commit (`Jobs::charge_frames`, OD152, T254), and so are a domain's IOMMU frames, its root, MSI table and page tables (`Jobs::io_frames`,
//! T255). The kernel's own memory is charged against the commit too, as the kernel's own accounts (T255, OD216, NT's non-paged pool): the heap's
//! frames (`Own::Heap`: slabs and runs, and the headroom charged ahead of them, OD225, less what the heap drew from the class-N reserve, OD223), the IOMMU's directory pages and interrupt files (`Own::Io`), and the kernel stacks no user
//! thread pays for (`Jobs::stack_own`: free slots and kernel threads' stacks). The machine commits no more than its commit limit (RAM less the
//! kernel's reserve, `init`, `kcore::limits::kernel_reserve_frames`), all of these together, so every page charged can be backed.
//!
//! Six identities, each exact (no retry of readings until some agree): a reading is taken under the memory locks, the kernel
//! table's lock and the heap's lock (inside which the leaf's free count and the caches are read: a slab's frame moves between a cache and the
//! heap only under `HEAP`, T271), with every other hart stopped (MLK1: `quiesce`; the frame operations and the families' published totals change with interrupts off and
//! take no lock, so a hart stopped where it takes an interrupt is between them), a process on its way out (out of the process table, its tables and charges still on the books) is a term of
//! its own (`dying_begin` to `dying_end`, changed in the same sections as the frames and the credit), the IOMMU's frames are counted where they
//! are taken (`ksys::iodomain::io_frames`), and the one move the locks do not cover, frames between the leaf and a hart's frame cache (a
//! flush, a refill or a drain, whose cache length is mirrored after `PALLOC` is released), is waited out (`kmem::cache_flushes`):
//!
//! * **L1, no frame without an owner**: `in_use == vmo + dma + tables + kstack + heap + iommu + held + baseline`. `held` is the frames no owner holds
//!   but the mapping of a process on its way out does (`read_held`): a VMO that lets go of a frame (a decommit, a shrink) while such a process still maps
//!   it leaves the frame to that mapping until the teardown reaches it (T349). `kstack` is the stack pages of the
//!   slots that hold frames (T303: a trimmed slot holds none; a trim keeps its frames in hand, counted, until it frees them under `KPT` and
//!   `FRAME`, which this reading holds).
//! * **L2, no frame without a payer**: `pages_used == charged + dma`.
//! * **L6, the kernel frames jobs pay for are their stacks, tables and IOMMU frames** (T254, T255): `kernel_frames == table_charge + 4 * threads +
//!   io_frames`, which is to say the kernel bytes charged for them are exactly their frames (each is `FRAME_BYTES` of kernel bytes with its frame of
//!   commit).
//! * **L7, the kernel's own charge is its frames** (T255): `own(Heap) == heap + headroom - drawn` (the heap's slabs and runs, the headroom
//!   charged ahead of them, OD225, less the frames it drew from the class-N reserve, which are outside the commit, OD223) and the stack frames the job ledger counts are the frames the stack slots hold
//!   (`stack_frames == kstack`).
//! * **L3, a process's tables are exactly its charge**: the table frames a live process holds are its root and the tables its regions need, which it counts
//!   as it builds them and its job is charged for (T297); a process on its way out holds that many (counted when it left the process table) until it
//!   starts freeing them in slices, and no more after.
//! * **L4, every committed page can be backed** (enforced, T255): the pages committed and not yet backed by a frame (`Jobs::committed`: `pages_used`,
//!   `kernel_frames` and the kernel's own charge, less the frames VMOs, DMA VMOs, process tables, kernel stacks, the heap (less what it drew from
//!   the class-N reserve) and the IOMMU hold) are at most the free frames (the heap's headroom is such a charge: commit with a free frame behind it). No VMO's frames pass what the VMOs are charged (`vmo <= charged`), and the IOMMU holds no frame its jobs or the kernel's
//!   own account did not pay for (`iommu <= io_frames + own(Io)`; a charge may come before its frame, never after). What is outside the commit is
//!   the kernel's table (the stack window's page tables), the harts' frame caches, what boot left and the class-N reserve: they fit in the
//!   reserve.
//!
//! The kernel's heap is in bytes, not frames, and its high-water and retained capacity make an absolute bound meaningless; what each kind of
//! record holds is charged (`kcore::job::THREAD_RECORD_BYTES` and the like) and the suite's `kernel_records_are_charged_for_what_they_hold`
//! measures each kind against its charge.
#![allow(dead_code)]

use crate::kmem::{self, DirectMap};
use crate::user;
use core::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use kcore::aspace::VmoTotals;
use kcore::frame::FrameDb;
use kcore::job::{JobId, Resource};
use kcore::pagetable::PageTable;

/// What one reading found.
#[derive(Clone, Copy)]
pub struct Terms {
    pub in_use: u64,
    pub vmo: u64,
    pub dma: u64,
    pub user_tables: u64,
    pub kernel_tables: u64,
    pub kstack: u64,
    pub heap: u64,
    pub iommu: u64,
    /// The frames dying processes' mappings alone hold (`read_held`).
    pub held: u64,
    pub pages_used: u64,
    /// The pages the VMOs are charged for (`Vmos::charged_pages`).
    pub charged: u64,
    pub table_charge: u64,
    /// Frames free (in the database or in a hart's cache).
    pub free: u64,
    pub threads: u64,
    pub kernel_bytes: u64,
    /// The frames of kernel stacks and page tables jobs pay for in kernel bytes, inside the commit (`Jobs::kernel_frames`).
    pub kernel_frames: u64,
    pub processes: u64,
    /// The frames of dying processes' tables that differ from what they were charged for (L3), in all.
    pub table_over: u64,
    /// The machine's commit (`Jobs::committed`).
    pub committed: u64,
    /// Pages out on swap (T324): the slots in use less the writes in flight (a page under write-out still has its frame and holds its slot).
    pub swapped: u64,
    /// The slots of the live swap areas that hold nothing (T324): they back committed pages not yet touched, as free frames do.
    pub swap_free: u64,
    /// The slots of the areas that died (T324): the commit they backed may stand unbacked.
    pub swap_lost: u64,
    /// The kernel's own charge for the heap (`Own::Heap`), and for the IOMMU (`Own::Io`).
    pub heap_charge: u64,
    /// The heap's charged headroom (OD225): frames of `Own::Heap` no slab or run holds yet.
    pub headroom: u64,
    /// The heap's frames drawn from the class-N reserve, uncharged (OD223).
    pub drawn: u64,
    pub own_io: u64,
    /// The IOMMU frames jobs pay for (`Jobs::io_frames`, inside `kernel_frames`).
    pub io_frames: u64,
    /// The stack frames the job ledger counts (`Jobs::stack_frames`).
    pub stack_frames: u64,
}

impl Terms {
    const ZERO: Terms = Terms {
        in_use: 0,
        vmo: 0,
        dma: 0,
        user_tables: 0,
        kernel_tables: 0,
        kstack: 0,
        heap: 0,
        iommu: 0,
        held: 0,
        pages_used: 0,
        charged: 0,
        table_charge: 0,
        free: 0,
        threads: 0,
        kernel_bytes: 0,
        kernel_frames: 0,
        processes: 0,
        table_over: 0,
        committed: 0,
        swapped: 0,
        swap_free: 0,
        swap_lost: 0,
        heap_charge: 0,
        headroom: 0,
        drawn: 0,
        own_io: 0,
        io_frames: 0,
        stack_frames: 0,
    };
}

/// The frames boot left that no term counts (set once by [`init`]).
static BASELINE_FRAMES: AtomicI64 = AtomicI64::new(0);

/// The baseline is taken: the debug check has something to compare with.
static READY: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// A process on its way out of the books (the teardown has taken it out of the process table, and its memory and its charges are still counted):
/// `pid` (0: the slot is free), the root of the process's table (0: its tables are freed), the table frames it was charged, 1 in `freeing` once its
/// tables are being freed in slices (what they hold is at most what they were charged until they are all gone), and the region records it was charged
/// as kernel bytes (credited with its job at `dying_end`).
struct DyingRec {
    pid: AtomicU64,
    root: AtomicU64,
    charge: AtomicU64,
    freeing: AtomicU64,
    regions: AtomicU64,
}

impl DyingRec {
    const fn new() -> DyingRec {
        DyingRec {
            pid: AtomicU64::new(0),
            root: AtomicU64::new(0),
            charge: AtomicU64::new(0),
            freeing: AtomicU64::new(0),
            regions: AtomicU64::new(0),
        }
    }
}

/// The processes on their way out, one record for each address-space cell of the pool (KLIM8, OD407: the pool is sized to the process backstop, and a
/// process holds its cell from its creation to after `dying_end`, so the cell's index is the process's own slot, unique while it is held: no scan, no
/// claim, and no limit but the backstop). Made once at boot (`init_dying`) and kept for good, read with `Acquire` as `kmem`'s `LEDGER` is. A slot is
/// filled with interrupts off, in the region that takes the process out of the table, or written under the memory locks (the other fields); the audit
/// reads them with the other harts stopped where they take interrupts and the memory locks held, so no reading falls between a process leaving the table
/// and its charges and frames leaving the books (T294).
static DYING_TABLE: core::sync::atomic::AtomicPtr<kcore::chunkvec::ChunkVec<DyingRec>> =
    core::sync::atomic::AtomicPtr::new(core::ptr::null_mut());

/// The table of dying processes, `n` slots (one for each address-space cell: `fill_as_pool`'s `n`). Boot, once, before any process is made.
#[allow(clippy::expect_used)] // INVARIANT: boot only: an allocation failure there is a failure to start
pub fn init_dying(n: usize) {
    let mut table = kcore::chunkvec::ChunkVec::new();
    table
        .try_reserve(n)
        .expect("memory for the dying-process table");
    for _ in 0..n {
        table.try_push(DyingRec::new()).expect("room was reserved");
    }
    let old = DYING_TABLE.swap(
        alloc::boxed::Box::into_raw(alloc::boxed::Box::new(table)),
        Ordering::Release,
    );
    assert!(old.is_null(), "the dying-process table is made once");
}

/// The table (empty before `init_dying`).
fn dying_table() -> Option<&'static kcore::chunkvec::ChunkVec<DyingRec>> {
    // SAFETY: the pointer is null or the box `init_dying` leaked, which is never freed or changed after it is stored; it is read only through `&`
    // (its fields are atomics).
    unsafe { DYING_TABLE.load(Ordering::Acquire).as_ref() }
}

/// Slot `index` of the table.
fn rec(index: usize) -> Option<&'static DyingRec> {
    dying_table()?.get(index)
}

/// Process `pid`, which holds address-space cell `index`, leaves the process table (`teardown_take`, interrupts off) with the root of its table and the
/// table frames it was charged.
pub fn dying_begin(index: usize, pid: u64, root: u64, (charge, regions): (u64, u64)) {
    let Some(r) = rec(index) else {
        return;
    };
    debug_assert_eq!(
        r.pid.load(Ordering::Acquire),
        0,
        "the dying slot of a cell is free when its process leaves the table"
    );
    r.root.store(root, Ordering::Release);
    r.charge.store(charge, Ordering::Release);
    r.regions.store(regions, Ordering::Release);
    r.pid.store(pid, Ordering::Release);
}

/// The table frames the dying process in cell `index` was charged (the root and the tables of its regions), until its job is credited.
pub fn dying_charge(index: usize) -> (u64, u64) {
    rec(index).map_or((0, 0), |r| {
        (
            r.charge.load(Ordering::Acquire),
            r.regions.load(Ordering::Acquire),
        )
    })
}

/// The tables of the dying process in cell `index` begin to be freed, a slice at a time (`teardown_mappings`): L3 is then "at most the charge" instead of equality (the flag is set before the first frame goes, and it is a hint: the audit that reads it early still sees equality).
pub fn dying_tables_freeing(index: usize) {
    if let Some(r) = rec(index) {
        r.freeing.store(1, Ordering::Release);
    }
}

/// The tables of the dying process in cell `index` are freed (`finish_destroy_user`, under the memory locks, in the same section).
pub fn dying_tables_freed(index: usize) {
    if let Some(r) = rec(index) {
        r.root.store(0, Ordering::Release);
    }
}

/// The job of the dying process in cell `index` is credited (`teardown_credits`, under the memory locks, in the same section): it leaves the books.
pub fn dying_end(index: usize) {
    if let Some(r) = rec(index) {
        r.charge.store(0, Ordering::Release);
        r.regions.store(0, Ordering::Release);
        r.freeing.store(0, Ordering::Release);
        r.root.store(0, Ordering::Release);
        r.pid.store(0, Ordering::Release);
    }
}

/// Read the processes' side of the books (OMM4, M46: with no `OBJ0`): the live processes from the process table's index (ORG3's ordered walk,
/// `klock::ptab::Shared::next_at_or_after`), inside an epoch read section, each header's address-space cell giving its root and its published table count. The
/// other harts are stopped (`read`), so no process is made or torn down meanwhile and the reading is one instant's.
#[inline(never)]
fn read_processes(t: &mut Terms) {
    let Some(procs) = user::proc_index() else {
        return;
    };
    let pin = klock::kdomain::pin();
    let mut next = 0u64;
    while let Some(h) = procs.next_at_or_after(next, &pin) {
        let last = h.pid() == u64::MAX;
        next = h.pid().saturating_add(1);
        // SAFETY: the header was found by this open epoch read section and the other harts are stopped: the process's teardown removes the header and waits
        // for a grace period before it vacates the cell (`ProcHead::aspace_arc`'s contract, PT2), so the cell is the process's while the share is held here.
        let cell = unsafe { h.aspace_arc() };
        let frames = PageTable::from_root(cell.root()).table_frames(&DirectMap, true);
        // (a live process's tables are charged exactly, T297: its root, and one frame for each table its regions need, which `reserve_tables` counts as it
        // builds them. The count is read with no AS lock, and agrees with the tables there are because both change only under the memory locks and the other
        // harts are stopped where they take interrupts, outside every section. A process that holds more or fewer than it counts, hence than its job was charged
        // for, is L3 here, and shows in L2 too.)
        let counted = cell.published_tables().saturating_add(1);
        drop(cell);
        t.user_tables += frames;
        t.table_charge += counted;
        if frames != counted {
            t.table_over += frames.abs_diff(counted);
        }
        t.processes += 1;
        if last {
            break;
        }
    }
}

/// The processes on their way out: their table frames (while they have any) and what they were charged for them. The memory locks are held.
#[inline(never)]
fn read_dying(t: &mut Terms) {
    let Some(table) = dying_table() else {
        return;
    };
    for r in table.iter() {
        if r.pid.load(Ordering::Acquire) == 0 {
            continue;
        }
        let root = r.root.load(Ordering::Acquire);
        let charged = r.charge.load(Ordering::Acquire);
        let frames = if root == 0 {
            0
        } else {
            PageTable::from_root(root).table_frames(&DirectMap, true)
        };
        t.user_tables += frames;
        t.table_charge += charged;
        // (exact: the tables a dying process still has are the tables it was charged for, until they are freed all at once)
        let freeing = r.freeing.load(Ordering::Acquire) != 0;
        if root != 0 && (frames > charged || (!freeing && frames != charged)) {
            t.table_over += frames.abs_diff(charged);
        }
    }
}

/// The frames **no owner holds** (J6 L1): held by the mappings of processes on their way out, alone. A VMO that lets go of a frame (a decommit, a shrink)
/// while such a process still maps it cannot take that mapping away (the process is out of the table, and its space is its teardown's), so the frame stays
/// allocated, in no term above, until the teardown reaches the mapping. Each dying space's user half is walked, once to count each frame's mappings and once
/// to see which have no other reference. **A live space is not walked**: a frame that only a live mapping holds is one with no owner. The memory locks are
/// held and the other harts stopped.
#[inline(never)]
fn read_held(db: &FrameDb) -> u64 {
    each_dying_frame(&mut |pfn| db.note_mapping(pfn));
    let mut held = 0u64;
    each_dying_frame(&mut |pfn| held = held.saturating_add(u64::from(db.take_held(pfn))));
    HELD_SEEN.fetch_add(held, Ordering::Relaxed);
    held
}

/// The frames the audits have found held by dying mappings alone since boot (`debug_stat` 383: a test sees that the case it makes was met).
static HELD_SEEN: AtomicU64 = AtomicU64::new(0);

/// [`HELD_SEEN`].
pub fn held_seen() -> u64 {
    HELD_SEEN.load(Ordering::Relaxed)
}

/// `f` with every frame a user mapping of a dying process names.
#[inline(never)]
fn each_dying_frame(f: &mut dyn FnMut(u64)) {
    let Some(table) = dying_table() else {
        return;
    };
    for r in table.iter() {
        let root = r.root.load(Ordering::Acquire);
        if r.pid.load(Ordering::Acquire) != 0 && root != 0 {
            PageTable::from_root(root).for_each_user_frame(&DirectMap, f);
        }
    }
}

/// Read the frame database, the job books, the processes on their way out and the kernel's own table, stacks and heap, under the memory
/// locks, the kernel table's lock and the heap's lock.
#[inline(never)]
fn read_books(t: &mut Terms) {
    // (`VMOSTORE`, the job ledger's gate shut, `KPT`, `FRAME`, `HEAP`: no family is made or freed, no stack slot made, no family's section half-published, T305 B,
    // and no slab refilled or emptied and no heap run taken or given back, T271)
    crate::vmofam::audit(|families| read_locked(t, families));
}

#[inline(never)]
fn read_locked(t: &mut Terms, families: &dyn Fn() -> (VmoTotals, i64)) {
    // (the ledger's gate shut, where `JOBS` was taken: no hart charges or credits while the books are read, LGS3)
    let _gate = kmem::audit_gate();
    let _kpt = kmem::KPT.lock();
    let mut f_g = kmem::audit_frames();
    let jobs = kmem::ledger();
    let mm = f_g.mm();
    // (the live processes' tables are walked under the memory locks too: a fault builds a table with no big lock, under the memory locks)
    read_processes(t);
    read_dying(t);
    t.kernel_tables = kmem::kernel_table().table_frames(&DirectMap, false);
    t.kstack = crate::kstack::leaf_frames_held() as u64;
    // (the heap's frames, its headroom and what it drew, the leaf's free count and the caches under one take of `HEAP`: a slab's frame moves
    // between a cache and the heap, and a run between the leaf and the heap, only under it, and the account with them; the leaf's lock,
    // `PALLOC`, is taken inside for the counts)
    let (heap, headroom, drawn, total, free, cached) = crate::heap::locked(|h| {
        (
            h.frames_held as u64,
            h.headroom as u64,
            h.drawn as u64,
            mm.db.total() as u64,
            mm.db.free_count() as u64,
            kmem::cached_frames() as u64,
        )
    });
    t.heap = heap;
    t.headroom = headroom;
    t.drawn = drawn;
    // (every family's published totals, and the frames between two families: `pager_supply` took them out of one and has not put them in the
    // other; they are still the VMOs' frames)
    let (v, transit) = families();
    // (T324: the frames of the reads in flight are allocated for pages that are in no index yet: they are the VMOs' frames in motion, as `pager_supply`'s)
    t.vmo = v
        .frames
        .saturating_add_signed(transit)
        .saturating_add(kcore::swap::reads_all());
    t.dma = v.dma;
    t.charged = v.charged;
    let u = jobs.usage(JobId::ROOT).unwrap_or_default();
    t.pages_used = u.get(Resource::Pages);
    t.threads = u.get(Resource::Threads);
    t.kernel_bytes = u.get(Resource::KernelBytes);
    t.kernel_frames = jobs.kernel_frames();
    t.committed = jobs.committed();
    t.swapped = jobs.swap_used().saturating_sub(kcore::swap::writes_all());
    t.swap_free = jobs.swap_free_slots();
    t.swap_lost = jobs.swap_lost();
    t.heap_charge = jobs.own(kcore::job::Own::Heap);
    t.own_io = jobs.own(kcore::job::Own::Io);
    t.io_frames = jobs.io_frames();
    t.stack_frames = jobs.stack_frames();
    t.in_use = total - free - cached;
    t.free = total - t.in_use;
    t.iommu = ksys::iodomain::io_frames();
    // (the dying spaces' mappings are walked only when the terms above leave frames with no owner: the walk costs what those spaces still map)
    if l1(t) > 0 {
        t.held = read_held(&mm.db);
    }
}

/// Read every term once, with the moves between the leaf and the harts' frame caches checked to have stood still across the reading
/// (`kmem::cache_flushes`: a flush's, refill's or drain's cache length is mirrored after the leaf has changed, so a reading in between counts
/// the frames twice or not at all). `None`: one was under way or finished meanwhile.
pub fn read() -> Option<Terms> {
    // (MLK1, OD315 (1): no lock covers a frame operation any more, so the reading stops every other hart where it takes an interrupt (outside every section, frame operation
    // and entry of the ledger's gate) before it takes a lock, and lets them go when it is done. A reading that is not still (below) is made again after they have run)
    // (the cheap refusals first, so a wait for a write-out or a flush does not stop every hart on each turn)
    if kmem::cache_flushes().0 != 0 || kcore::swap::staging() != 0 {
        return None;
    }
    let _stopped = crate::quiesce::stop_others();
    let before = kmem::cache_flushes();
    // (LGS2, OD341: the heap's transfers between its account and the commit take no lock; each is one move of the machine's, and a reading made
    // while one was under way, or across one, could see the commit and `Own::Heap` with the headroom before or after it)
    let moves = kmem::machine().commit().moves();
    // (T324: a write-out between its begin and its stage holds a frame its page may have left: no term counts that frame, so the books are not read now)
    if before.0 != 0 || moves.0 != 0 || kcore::swap::staging() != 0 {
        return None;
    }
    let mut t = Terms::ZERO;
    // (OMM4, M46: no `OBJ0`; the processes from the table's index, with the other harts stopped. Interrupts off: an epoch read section needs them off)
    let was = crate::irq::save_and_disable();
    read_books(&mut t);
    crate::irq::restore(was);
    (kmem::cache_flushes() == before && kmem::machine().commit().moves() == moves).then_some(t)
}

/// Take the baselines: what boot left that no term counts. Called once, on the boot hart, after the kernel's own tests and before the first
/// process is made.
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: frame counts below 2^40 as i64
pub fn init() {
    let t = loop {
        if let Some(t) = read() {
            break t;
        }
    };
    BASELINE_FRAMES.store(t.in_use as i64 - owned(&t), Ordering::Relaxed);
    set_commit_limit(&t);
    READY.store(true, Ordering::Release);
}

/// The machine's commit limit, from the books at the end of boot (KERNEL-V1-SPEC 4.7, OD192, T255): what is charged now, and every free frame no
/// charge is waiting for, less the kernel's reserve (`kcore::limits::kernel_reserve_frames`: what the commit does not cover, the stack window's
/// page tables, the harts' frame caches and the class-N reserve, sized from the harts and the user-thread backstop). A page charged after this
/// can be backed, and a call that would pass it is refused (NO_MEMORY). The marks of `FRAMES_TIGHT` are set from the same reserve, and the leaf's
/// floor from its class-N part (OD223: from here class R is refused below it).
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: frame counts below 2^40
fn set_commit_limit(t: &Terms) {
    let total = t.in_use + t.free;
    let ram = total * kcore::frame::PAGE_SIZE;
    let harts = crate::smp::started();
    let slots =
        kcore::limits::Backstops::for_ram(ram, crate::kstack::max_slots() as usize).user_threads;
    let reserve = kcore::limits::kernel_reserve_frames(harts, slots);
    let unbacked = t.committed.saturating_sub(backed(t));
    let room = t.free.saturating_sub(unbacked).saturating_sub(reserve);
    // (T320) the pressure level's marks come from the RAM, and the ledger notes its free commit in the cell from now on; the leaf notes its free
    // frames in it at every change of its count (`kmem::with_leaf`), above the reserve set just below
    RESERVE.store(reserve, Ordering::Relaxed);
    PRESSURE.set_thresholds(kcore::pressure::Thresholds::for_ram(total));
    // (the machine notes its input in the cell since it was made, `kmem::init`: UNLIMITED until now)
    kmem::machine().set_commit_limit(t.committed + room);
    // (KLIM9: the RAM the backstops are derived from, kept for the MACHINE topic: `kmem::stats().memory_frames`, the figure `user::fresh_state` and `kmem::init` use)
    kmem::machine().set_ram_pages(kmem::stats().memory_frames);
    kmem::set_tight_marks(reserve, harts);
    kmem::set_class_n_reserve(kcore::limits::class_n_reserve_frames(slots));
}

/// The memory-pressure level and its inputs (T320, OD236 (4)): the job ledger notes the free commit in it at every charge and credit, the leaf allocator
/// the free frames above [`reserve`] at every change of its count, each a store of one word. `kernel::user::wake` brings the pressure objects up to date
/// with its level at the end of the next critical section (`user::call_end`).
pub static PRESSURE: kcore::pressure::PressureCell = kcore::pressure::PressureCell::new();

/// The kernel's reserve, set by [`init`] (`debug_stat` 236).
static RESERVE: AtomicU64 = AtomicU64::new(0);

/// [`RESERVE`].
pub fn reserve() -> u64 {
    RESERVE.load(Ordering::Relaxed)
}

/// The frames that back the commit: the ones VMOs, DMA VMOs, process tables, kernel stacks, the heap (but what it drew from the class-N
/// reserve, outside the commit) and the IOMMU hold.
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: sums of frame counts below 2^40
fn backed(t: &Terms) -> u64 {
    t.vmo + t.dma + t.user_tables + t.kstack + t.heap.saturating_sub(t.drawn) + t.iommu
}

/// Frames the terms account for (everything but the baseline).
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: sums of frame counts below 2^40
fn owned(t: &Terms) -> i64 {
    (t.vmo + t.dma + t.user_tables + t.kernel_tables + t.kstack + t.heap + t.iommu + t.held) as i64
}

/// The identities of the module comment against one reading: `Ok`, or the number of the one that does not hold.
pub fn check(t: &Terms) -> Result<(), u64> {
    if l1(t) != 0 {
        return Err(1);
    }
    if l2(t) != 0 {
        return Err(2);
    }
    if l6(t) != 0 {
        return Err(6);
    }
    if l7(t) != (0, 0) {
        return Err(7);
    }
    if t.table_over != 0 {
        return Err(3);
    }
    if l4(t) > 0 {
        return Err(5);
    }
    Ok(())
}

/// Frames in use with no owner (a negative number is owners with no frame).
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: frame counts below 2^40 as i64
fn l1(t: &Terms) -> i64 {
    t.in_use as i64 - owned(t) - BASELINE_FRAMES.load(Ordering::Relaxed)
}

/// Pages the root job is charged that the books do not explain.
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: page counts below 2^40 as i64
fn l2(t: &Terms) -> i64 {
    t.pages_used as i64 - (t.charged + t.dma) as i64
}

/// Kernel frames charged (in kernel bytes and commit) that the stacks of the user threads and the tables of the processes do not explain (T254).
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: frame counts below 2^40 as i64
fn l6(t: &Terms) -> i64 {
    t.kernel_frames as i64 - (t.table_charge + t.threads * ksys::KSTACK_PAGES + t.io_frames) as i64
}

/// The kernel's own heap charge less the heap's frames and headroom, with what it drew from the class-N reserve added back (OD223, OD225), and the stack frames the job ledger counts less the frames the slots
/// hold (T255).
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: frame counts below 2^40 as i64
fn l7(t: &Terms) -> (i64, i64) {
    (
        (t.heap_charge + t.drawn) as i64 - (t.heap + t.headroom) as i64,
        t.stack_frames as i64 - t.kstack as i64,
    )
}

/// Pages charged with no frame yet, beyond the frames free (a positive number is a commit that could not be backed), and frames VMOs hold beyond what
/// they are charged (also positive when it is wrong): the larger of the two.
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: page counts below 2^40 as i64
fn l4(t: &Terms) -> i64 {
    // (T324: a page out on swap is committed and has no frame: its slot backs it, as a free frame backs a page not yet touched)
    // (a frame a dying mapping alone holds is free as soon as the teardown reaches it: what was committed against it is backed)
    let unbacked = t.committed as i64 - backed(t) as i64 - t.held as i64 - t.swapped as i64;
    (unbacked - t.free as i64 - t.swap_free as i64 - t.swap_lost as i64)
        .max(t.vmo as i64 - t.charged as i64)
        .max(t.iommu as i64 - (t.io_frames + t.own_io) as i64)
}

/// Say what one reading found, to the console (a function for each identity, so that no frame of this module is large).
fn report(t: &Terms, code: u64) {
    match code {
        1 => report_l1(t),
        2 => report_l2(t),
        6 => report_l6(t),
        7 => report_l7(t),
        5 => report_l4(t),
        _ => report_l3(t),
    }
}

#[inline(never)]
fn report_l1(t: &Terms) {
    use core::fmt::Write;
    let mut c = crate::console::Console;
    let base = BASELINE_FRAMES.load(Ordering::Relaxed);
    let _ = writeln!(
        c,
        "ledger: L1: {} frames in use, {} owned, {base} left by boot: {:+} with no owner",
        t.in_use,
        owned(t),
        l1(t)
    );
    let _ = writeln!(
        c,
        "ledger:   VMOs {}, DMA {}, process tables {}, kernel tables {}",
        t.vmo, t.dma, t.user_tables, t.kernel_tables
    );
    let _ = writeln!(
        c,
        "ledger:   kernel stacks {}, heap {}, IOMMU {}, held by dying mappings alone {}",
        t.kstack, t.heap, t.iommu, t.held
    );
}

#[inline(never)]
fn report_l2(t: &Terms) {
    use core::fmt::Write;
    let mut c = crate::console::Console;
    let _ = writeln!(
        c,
        "ledger: L2: the root job is charged {} pages: {:+} unexplained",
        t.pages_used,
        l2(t)
    );
    let _ = writeln!(
        c,
        "ledger:   VMOs charged {} (they hold {} frames), DMA {}",
        t.charged, t.vmo, t.dma
    );
    let _ = writeln!(
        c,
        "ledger:   kernel frames {} (page tables {}, {} threads of {} pages)",
        t.kernel_frames,
        t.table_charge,
        t.threads,
        ksys::KSTACK_PAGES
    );
}

#[inline(never)]
fn report_l6(t: &Terms) {
    use core::fmt::Write;
    let mut c = crate::console::Console;
    let _ = writeln!(
        c,
        "ledger: L6: {} kernel frames charged (kernel bytes {}): {:+} unexplained",
        t.kernel_frames,
        t.kernel_bytes,
        l6(t)
    );
    let _ = writeln!(
        c,
        "ledger:   page tables {}, {} threads of {} pages, IOMMU frames {}, root job pages {}",
        t.table_charge,
        t.threads,
        ksys::KSTACK_PAGES,
        t.io_frames,
        t.pages_used
    );
}

#[inline(never)]
fn report_l7(t: &Terms) {
    use core::fmt::Write;
    let mut c = crate::console::Console;
    let (heap, stack) = l7(t);
    let _ = writeln!(
        c,
        "ledger: L7: the kernel's heap charge {} against {} heap frames, {} headroom and {} drawn from the class-N reserve ({heap:+}); stack frames counted {} against {} held ({stack:+})",
        t.heap_charge, t.heap, t.headroom, t.drawn, t.stack_frames, t.kstack
    );
}

#[inline(never)]
fn report_l4(t: &Terms) {
    use core::fmt::Write;
    let mut c = crate::console::Console;
    let _ = writeln!(
        c,
        "ledger: L4: {} committed ({} pages, {} kernel frames, the rest the kernel's own) against {} frames held by VMOs, DMA, tables, stacks, heap and IOMMU, {} frames free: {:+} beyond",
        t.committed,
        t.pages_used,
        t.kernel_frames,
        backed(t),
        t.free + t.swap_free,
        l4(t)
    );
    let _ = writeln!(
        c,
        "ledger:   VMOs charged {} and hold {} frames; IOMMU holds {} against {} jobs' and {} the kernel's own",
        t.charged, t.vmo, t.iommu, t.io_frames, t.own_io
    );
}

#[inline(never)]
fn report_l3(t: &Terms) {
    use core::fmt::Write;
    let mut c = crate::console::Console;
    let _ = writeln!(
        c,
        "ledger: L3: {} process table frames beyond the pages the processes were charged for them",
        t.table_over
    );
}

/// Audit: read the books and check the identities; 0 when they balance, else the number of the one that does not (the reading goes
/// to the console). Exact: a reading is taken under the memory locks and the heap's lock with the processes on their way out
/// among its terms, and kept only if no hart's frame cache was flushed and no move of the machine's ran meanwhile (a move whose mirror lags the leaf, or a heap transfer made with no lock, LGS2, that the reading waits
/// out rather than averages away). Stops the other harts first (`quiesce`), so it is called with no lock held.
pub fn audit() -> Result<(), u64> {
    let mut tries = 0u32;
    let t = loop {
        if let Some(t) = read() {
            break t;
        }
        tries += 1;
        if tries >= 10_000_000 {
            return Err(4); // (no still moment: not an identity that fails)
        }
        core::hint::spin_loop();
        // (KW1: `debug_stat` 230 waits for a still moment with a preemption point between two readings)
        crate::irq::window();
    };
    match check(&t) {
        Ok(()) => Ok(()),
        Err(code) => {
            report(&t, code);
            Err(code)
        }
    }
}

/// `debug_stat` 230: audit the ledger; 0 when it balances, else the number of the identity that does not.
pub fn stat() -> u64 {
    audit().err().unwrap_or(0)
}

/// The debug build's own check (T294): every `CHECK_EVERY`th process teardown asks for an audit, and a book that does not balance stops the
/// kernel with the identity that fails (the reading is on the console). Release kernels do not run it. The audit reads every process, so it is
/// not made on the teardown that asked (that call would then cost what every process costs, and a count of its instructions would grow with them,
/// T335): the request is a flag, O(1), and an idle hart makes the audit at its next safe point (`debug_audit_if_asked`).
#[cfg(debug_assertions)]
pub fn debug_check() {
    const CHECK_EVERY: u64 = 16;
    static TEARDOWNS: AtomicU64 = AtomicU64::new(0);
    if READY.load(Ordering::Acquire)
        && TEARDOWNS.fetch_add(1, Ordering::Relaxed) % CHECK_EVERY == CHECK_EVERY - 1
    {
        AUDIT_ASKED.store(true, Ordering::Release);
    }
}

/// An audit has been asked for by `debug_check` and not made yet.
#[cfg(debug_assertions)]
static AUDIT_ASKED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// Is an audit waiting?
#[cfg(debug_assertions)]
pub fn debug_asked() -> bool {
    AUDIT_ASKED.load(Ordering::Acquire)
}

/// The idle loop's call: make the audit `debug_check` asked for, if one is waiting (one hart takes it: the flag is cleared by the swap). Interrupts
/// are on and no lock is held. Returns whether it audited.
#[cfg(debug_assertions)]
pub fn debug_audit_if_asked() -> bool {
    if !AUDIT_ASKED.swap(false, Ordering::AcqRel) {
        return false;
    }
    // (`audit` holds no lock across its retries, as `debug_stat` 230 does not, so a hart that needs a lock to finish what the reading waits for, a swap
    // write-out between its begin and its stage, can take it)
    if let Err(code) = audit() {
        // (T401: a first sighting of L2 off by one was not reproduced; the audit is made again, after the harts have run, so that the next sighting says whether
        // the books stayed apart (a frame or a charge leaked) or came back together (a reading taken between two halves of one move))
        let again = audit();
        panic!("frame ledger: identity L{code} does not hold (audit asked for by a process teardown; L4 is no still moment); the audit made again at once: {again:?} (Ok: the books balanced again, a reading across a move; Err: they stayed apart, a leak)");
    }
    true
}

/// The pages out on swap, counted from every family's page index, each family under its own lock alone (T324; a debug count: pages that move meanwhile may
/// be missed or seen once).
pub fn swap_pages() -> u64 {
    let mut n = 0u64;
    crate::vmofam::each_family(|v| n = n.saturating_add(v.swapped_pages()));
    n
}

/// J6's swap identity (T324, INVARIANTS J6): the slots the ledger has in use are the pages out on swap (counted from the page indexes) and the writes in flight.
/// 0 when they agree. Exact when no page is moving; the suite reads it at rest.
pub fn swap_balance() -> u64 {
    let writes = kcore::swap::writes_all();
    let swapped = swap_pages();
    let used = kmem::jobs().jobs().swap_used();
    used.abs_diff(swapped.saturating_add(writes))
}
