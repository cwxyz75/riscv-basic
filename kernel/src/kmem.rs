//! Kernel memory: the leaf frame allocator (`PALLOC`), the frame database above it (records changed by compare-and-swap, no lock; `FRAME` only for the audit), the real kernel page table (built with the
//! same pure `kcore` code the host tests exercise), and the kernel's own address space, whose lazily committed regions the self-tests use.
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::panic,
    clippy::unreachable
)] // KT3 (KERNEL-V1-SPEC 7.4): no panic a program can cause; remaining sites carry `#[allow] // INVARIANT:` (scripts/kernel_allows.py)

/// Where physical address 0 is in the direct map: the first slot's address plus the gigabytes `_start` moved it up (HD3: random, from the device tree's seed).
pub fn direct_base() -> u64 {
    abi::layout::DIRECT_BASE.wrapping_add(crate::arch::direct_shift() << 30)
}

use core::ptr::{addr_of, addr_of_mut, read_volatile, write_volatile};
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use kcore::aspace::AddressSpace;
use kcore::buddy::{Link, LINK_BYTES};
use kcore::frame::{FrameDb, FrameSource, Pfn, Record, PAGE_SIZE, RECORD_BYTES};
use kcore::pagetable::{PageTable, Perms, PhysMem};
use kcore::palloc::{CacheLeaf, Class, Palloc, RunLeaf};
use kcore::Mm;

/// Physical memory contents through the direct map.
pub struct DirectMap;

impl PhysMem for DirectMap {
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: crate::kmem::direct_base() + pa: pa is a physical address inside RAM, which the direct map covers
    fn read_u64(&self, pa: u64) -> u64 {
        // SAFETY: callers pass the address of a frame the frame database manages
        // (page tables and VMO pages), which `init` direct-maps read-write; the
        // address is 8-byte aligned by construction.
        unsafe { read_volatile((crate::kmem::direct_base() + pa) as *const u64) }
    }

    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: crate::kmem::direct_base() + pa: pa is a physical address inside RAM, which the direct map covers
    fn write_u64(&mut self, pa: u64, value: u64) {
        // SAFETY: as for `read_u64`.
        unsafe { write_volatile((crate::kmem::direct_base() + pa) as *mut u64, value) }
    }

    // (not the trait's own, which assemble a word of the caller's slice from its bytes: `crate::copy`)
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: as `read_u64`
    fn read_bytes(&self, pa: u64, out: &mut [u8]) {
        // SAFETY: the callers pass bytes of frames that `init` direct-maps read-write, as for `read_u64`; `out` is kernel memory, which
        // overlaps no frame of theirs.
        unsafe {
            crate::copy::copy_bytes(
                (crate::kmem::direct_base() + pa) as *const u8,
                out.as_mut_ptr(),
                out.len(),
            )
        }
    }

    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: as `read_u64`
    fn write_bytes(&mut self, pa: u64, data: &[u8]) {
        // SAFETY: as for `read_bytes`.
        unsafe {
            crate::copy::copy_bytes(
                data.as_ptr(),
                (crate::kmem::direct_base() + pa) as *mut u8,
                data.len(),
            )
        }
    }
}

/// Physical memory through the direct map for a walk that takes no lock (T82, the trap path's `stale_entry`): a read outside the usable RAM the direct map
/// covers is 0 (an invalid entry), not a read of an unmapped address, so a walk that follows an entry it read while another hart edited it cannot fault
/// in the fault handler. Reads only; a write is refused (it does nothing).
pub struct RamOnly;

impl PhysMem for RamOnly {
    fn read_u64(&self, pa: u64) -> u64 {
        let frame = pa >> 12;
        let mapped = usable_ranges()
            .iter()
            .any(|&(first, count)| frame.checked_sub(first).is_some_and(|d| d < count as u64));
        if mapped && pa.is_multiple_of(8) {
            DirectMap.read_u64(pa)
        } else {
            0
        }
    }

    fn write_u64(&mut self, _pa: u64, _value: u64) {}
}

/// A 64-bit word of user memory reached by its physical address through the direct map, with atomic operations (the PI futex's lock word, L23: the
/// user stores to it with its own compare-and-swaps, so the kernel's reads and writes must be atomic too).
pub struct PhysWord(pub u64);

impl kcore::pifutex::Word for PhysWord {
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: crate::kmem::direct_base() + pa: pa is a physical address inside RAM, which the direct map covers
    fn load(&self) -> u64 {
        // SAFETY: `self.0` is the physical address of a resident, 8-aligned user word that the caller keeps from going (it holds the address-space lock
        // of the space the word was resolved in, or an equal hold of the page, for as long as this value lives); the direct map covers it.
        unsafe {
            core::sync::atomic::AtomicU64::from_ptr(
                (crate::kmem::direct_base() + self.0) as *mut u64,
            )
        }
        .load(core::sync::atomic::Ordering::SeqCst)
    }
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: as `load`
    fn cas(&self, old: u64, new: u64) -> Result<u64, u64> {
        // SAFETY: as in `load`.
        unsafe {
            core::sync::atomic::AtomicU64::from_ptr(
                (crate::kmem::direct_base() + self.0) as *mut u64,
            )
        }
        .compare_exchange(
            old,
            new,
            core::sync::atomic::Ordering::SeqCst,
            core::sync::atomic::Ordering::SeqCst,
        )
    }
}

/// The kernel's memory state in locks of their own (L16, T305 B): the VMO families (`VMO`, one per family, and `VMOSTORE`: `crate::vmofam`), the
/// job ledger's gate (`ledger_gate`, LGS3: no lock) and the frame database (no lock since MLK1: `FRAME` is the audit's), nested in that order; and the leaf frame allocator (`PALLOC`,
/// after `HEAP`: T271, OD224).
type Cell<T> = klock::Spin<Option<T>, crate::lockcheck::Machine>;
pub(crate) type Held<'a, T> = klock::Guard<'a, Option<T>, crate::lockcheck::Machine>;

/// The leaf frame allocator and the frame database's records, which the per-hart caches' refill and drain set and clear (`palloc::CacheLeaf`:
/// a cached frame has reference count 1, held by the cache).
struct Leaf {
    palloc: Palloc,
    records: &'static [Record],
}

/// The leaf lock (T271, OD224; SCHED-SMP-SPEC 3.3 as amended 2026-11-30): class `PALLOC`, after `HEAP`, taken with interrupts off. Under it
/// nothing takes another lock and nothing allocates, so a frame may be taken under any other lock, `FRAME` and `HEAP` included.
static PALLOC: Cell<Leaf> = klock::Spin::new(klock::Class::Palloc, 0, None);

/// The leaf's free frames as of the last take of `PALLOC` (stored by [`with_leaf`] under the lock, so it is exact whenever no take is under way).
static LEAF_FREE: AtomicUsize = AtomicUsize::new(0);

/// Run `f` on the leaf under `PALLOC` (`None` before `init` made it). As the lock is released, `FRAMES_TIGHT` is brought up to date with the
/// free count (T255, FC1), so the flag changes only under the leaf lock and after every change of the count.
fn with_leaf<R>(f: impl FnOnce(&mut Leaf) -> R) -> Option<R> {
    let mut g = PALLOC.lock();
    let leaf = g.as_mut()?;
    let r = f(leaf);
    let free = leaf.palloc.free_count();
    // (MLK2: the count is stored under the lock after every change of it, so `FrameSource::free_count` reads it with no take of `PALLOC`)
    LEAF_FREE.store(free, Ordering::Release);
    note_tight(free);
    // (T320) the memory-pressure level's second input: the leaf's free frames above the kernel's reserve, a store of one word under `PALLOC`
    crate::ledger::PRESSURE.note_frames((free as u64).saturating_sub(crate::ledger::reserve()));
    Some(r)
}

/// The class of a frame request on this hart now (KT9): class N inside `heap::nofail` or with a scheduler lock held, as the heap's own gate
/// says. The leaf refuses class R below its floor: the class-N reserve (OD223) less what the heap has drawn from it ([`set_heap_drawn`]).
fn class_now() -> Class {
    let was = crate::irq::save_and_disable();
    let n = crate::heap::is_class_n();
    crate::irq::restore(was);
    if n {
        Class::N
    } else {
        Class::R
    }
}

/// The class of a request of `n` frames from the leaf, asked of the hart only where it decides (under `PALLOC`): with `n` frames free above the
/// floor, the leaf serves class R and class N alike, so a fault's frame does not pay for the hart's question (KT5).
fn class_for(l: &Leaf, n: usize) -> Class {
    if l.palloc.free_count() >= n.saturating_add(l.palloc.floor()) {
        Class::R
    } else {
        class_now()
    }
}

/// The class-N reserve in frames (OD223, T271 PR B; `kcore::limits::class_n_reserve_frames`), set once by the frame ledger's `init` (0 until
/// then: nothing is refused at the leaf before the commit limit exists), and the frames the heap has drawn from it (the machine's heap account,
/// read under `PALLOC` by [`set_heap_drawn`] after each change of it). The leaf's floor is the first less the second, so a class-R take a commit promised is never refused for a frame class
/// N took (J6 L4).
static CLASS_N_RESERVE: AtomicU64 = AtomicU64::new(0);
static HEAP_DRAWN: AtomicU64 = AtomicU64::new(0);

/// Set the leaf's floor from the two figures (under `PALLOC`, which every change of either takes after storing it, so the last take sees both).
fn apply_floor(l: &mut Leaf) {
    let floor = CLASS_N_RESERVE
        .load(Ordering::Acquire)
        .saturating_sub(HEAP_DRAWN.load(Ordering::Acquire));
    l.palloc
        .set_floor(usize::try_from(floor).unwrap_or(usize::MAX));
}

/// Set the class-N reserve (the frame ledger's `init`, once).
pub fn set_class_n_reserve(frames: u64) {
    CLASS_N_RESERVE.store(frames, Ordering::Release);
    with_leaf(apply_floor);
}

/// The class-N reserve (`debug_stat` 240).
pub fn class_n_reserve() -> u64 {
    CLASS_N_RESERVE.load(Ordering::Acquire)
}

/// The heap drew from the class-N reserve or paid it back (`PALLOC` after `HEAP` where that is held): the drawn frames are read from the
/// machine's heap account **under `PALLOC`** (LGS2: the account changes with no lock, on any hart), so the last of two calls sets the floor
/// from the account as it stands after both changes.
pub fn set_heap_drawn() {
    // (MLK4: the class-N reserve's floor moves only when the heap's drawn frames did, a draw or its repayment: a batch of one, in the refill column)
    crate::census::refill_begin();
    with_leaf(|l| {
        HEAP_DRAWN.store(machine().heap().drawn(), Ordering::Release);
        apply_floor(l);
    });
    crate::census::refill_end();
}

/// A run of `2^order` frames for the kernel heap (`palloc::RunLeaf`, one take of `PALLOC`): every frame held by the heap, the first frame's
/// record keeping the order. Not zeroed (the heap zeroes it outside its lock). Callable under any lock but `PALLOC` itself.
pub fn run_take(order: usize, class: Class) -> Option<Pfn> {
    let mut one = [0; 1];
    (run_take_many(order, class, &mut one) == 1).then(|| one[0])
}

/// Up to `out.len()` runs of `2^order` frames for the heap in **one** take of `PALLOC` (the heap's run caches' refill, MLK4): each as [`run_take`] makes it.
/// Returns how many; the rest of `out` is untouched. A refusal (class R at the floor, no block) ends the batch.
#[inline(never)]
pub fn run_take_many(order: usize, class: Class, out: &mut [Pfn]) -> usize {
    crate::lockcheck::check_use(klock::Class::Palloc);
    with_leaf(|l| {
        let mut run = RunLeaf {
            palloc: &mut l.palloc,
            records: l.records,
        };
        let mut n: usize = 0;
        for slot in out.iter_mut() {
            match run.take(order, class) {
                Some(p) => {
                    *slot = p;
                    n = n.saturating_add(1);
                }
                None => break,
            }
        }
        n
    })
    .unwrap_or(0)
}

/// Give heap runs of `order` back in one take of `PALLOC` (the run caches' drain, and a run too large to cache); returns how many the leaf took back. A run the leaf
/// refuses (not a run of that order, a stray or double free) is left out and not counted.
#[inline(never)]
pub fn run_give_many(order: usize, runs: &[Pfn]) -> usize {
    crate::lockcheck::check_use(klock::Class::Palloc);
    with_leaf(|l| {
        let mut run = RunLeaf {
            palloc: &mut l.palloc,
            records: l.records,
        };
        runs.iter().filter(|&&p| run.give(p, order)).count()
    })
    .unwrap_or(0)
}

/// The record of a managed frame, with no lock (MLK4: the heap's run caches set and test a run's cached mark where they are touched, with interrupts off).
static RECORD_INDEX: core::sync::atomic::AtomicPtr<kcore::frame::RecordIndex> =
    core::sync::atomic::AtomicPtr::new(core::ptr::null_mut());

/// The record of frame `pfn`, if it is managed (and the database is made).
pub fn record_of(pfn: Pfn) -> Option<&'static Record> {
    let p = RECORD_INDEX.load(Ordering::Acquire);
    // SAFETY: the pointer is null or the address of the index `init` leaked (a box that is never freed), written once before any hart but the boot hart is started.
    unsafe { p.as_ref() }.and_then(|i| i.get(pfn))
}

/// The order of the heap run that starts at `pfn`, if one does (its record: the self-tests).
pub fn run_order_of(pfn: Pfn) -> Option<usize> {
    with_leaf(|l| {
        l.palloc
            .index(pfn)
            .and_then(|i| l.records.get(i))
            .and_then(Record::run_order)
    })
    .flatten()
}

/// The frame database's allocator (OD224: the database takes a frame from the allocator and sets its count by compare-and-swap; a count that falls to zero
/// gives the frame back, MLK1: no lock above the leaf's). **Order-0 frames pass through the hart's frame cache** (MLK2, OD315 (2): user pages, page-table
/// frames and the I/O page tables' frames, as the kernel's own frames do), so the leaf's lock `PALLOC` is taken once per batch, not once per frame; the
/// cache holds a frame at count 1, so the database leaves the count of a frame it takes as the cache had it and puts a frame it gives back to count 1
/// first (`FrameSource::order0_counted`). Frames are tight (T255): the cache is emptied and a frame goes straight to or from the leaf, as for a kernel frame.
/// A frame leaves the cache **not zeroed** (the database's callers zero what they take, as they did from the leaf: OD226; `frame_alloc` zeroes a kernel
/// frame). Larger blocks (`alloc_contiguous`: a device domain's root, the block of a LARGE VMO) stay on the leaf.
struct KernelLeaf;

impl FrameSource for KernelLeaf {
    fn alloc(&mut self, order: usize) -> Option<Pfn> {
        // (an order past the largest is refused by the leaf; it is not shifted here)
        let n = 1usize.checked_shl(order as u32)?;
        if order == 0 {
            return cache_take();
        }
        with_leaf(|l| {
            let class = class_for(l, n);
            l.palloc.alloc(order, class)
        })
        .flatten()
    }
    fn alloc_contiguous(&mut self, n: usize) -> Option<Pfn> {
        // (a LARGE VMO's block, one take of the leaf's lock a 2 MiB block, is a batch under exception 1, SCHED-SMP-SPEC (k): its take is in the refill column; a device
        // domain's root (4 frames) is an administrative call and is seen as a take, exception 4)
        let block = n as u64 == kcore::aspace::BLOCK_PAGES;
        let take = || {
            if block {
                crate::census::refill_begin();
            }
            let got = with_leaf(|l| {
                let class = class_for(l, n);
                l.palloc.alloc_contiguous(n, class)
            })
            .flatten();
            if block {
                crate::census::refill_end();
            }
            got
        };
        take().or_else(|| {
            // (this hart's cache may hold the frame that breaks the block: its frames go back to the leaf, which joins them with their neighbours, and the take is made once more)
            if n > 1 && crate::percpu::this().frame_cache.mirror() != 0 {
                flush_frame_cache();
                take()
            } else {
                None
            }
        })
    }
    fn free(&mut self, pfn: Pfn, order: usize) {
        if order == 0 {
            cache_give(pfn);
            return;
        }
        with_leaf(|l| l.palloc.free(pfn, order));
    }
    fn total(&self) -> usize {
        with_leaf(|l| l.palloc.total()).unwrap_or(0)
    }
    fn free_count(&self) -> usize {
        // (no take of `PALLOC`: the page-table and commit checks ask on every map and commit)
        LEAF_FREE.load(Ordering::Acquire)
    }
    fn has_order(&self, order: usize) -> bool {
        with_leaf(|l| l.palloc.has_order(order)).unwrap_or(false)
    }
    #[allow(clippy::expect_used)] // INVARIANT: the database over this source is made in `init` after the leaf is in `PALLOC`
    fn audit(&self, held: &dyn Fn(Pfn) -> bool) -> Result<(), kcore::buddy::AuditError> {
        with_leaf(|l| l.palloc.audit(held))
            .expect("the leaf allocator is made before the database over it")
    }
    fn order0_counted(&self) -> bool {
        true
    }
}

/// A memory section's way to the leaf (T311, OD231; MLK1, OD315 (1)): the leaf as [`KernelLeaf`] reaches it, and a **frame operation** of its own. A
/// frame that leaves the leaf for its first holder, or whose last holder gives it back, is one operation: the hart's interrupts stay off from its
/// begin to its end (`FrameSource::op_begin`, no lock), and an operation that is not inside another or inside a whole-run hold publishes the frames
/// it moved as the open section's family's (`vmofam::frames_moved`) before interrupts come back. So the frame ledger's audit, which pauses the other
/// harts (they stop only with interrupts on: `quiesce`), finds every frame the leaf handed out owned by a family's published count or by the terms
/// it reads apart (tables, stacks, the heap), whatever the sections are doing. A reference taken or dropped that is not the first or the last needs
/// no operation, and the records are changed by compare-and-swap (`kcore::frame::Record`): **no lock covers a frame record or an operation.**
pub(crate) struct SectionLeaf;

/// The frame operation under way on each hart (`SectionLeaf::op_begin` to `op_end`), or the whole-run hold of a section (`op_hold`): `depth` is 1
/// from the begin to the end, and `was` the interrupt state it saved. A slot is touched only by its own hart, with interrupts off from the store to the
/// release.
struct OpSlot {
    depth: AtomicUsize,
    was: AtomicBool,
}

impl OpSlot {
    const fn new() -> OpSlot {
        OpSlot {
            depth: AtomicUsize::new(0),
            was: AtomicBool::new(false),
        }
    }
}

static OP_HELD: crate::percpu::Table<OpSlot> =
    crate::percpu::Table::new(OpSlot::new(), OpSlot::new);

/// This hart's slot in [`OP_HELD`] (a table sized for the machine's harts, `size_for`). The caller's interrupts are off (the hart is its own).
fn op_slot() -> &'static OpSlot {
    OP_HELD.get(crate::percpu::this().index.load(Ordering::Relaxed))
}

impl FrameSource for SectionLeaf {
    fn alloc(&mut self, order: usize) -> Option<Pfn> {
        KernelLeaf.alloc(order)
    }
    fn order0_counted(&self) -> bool {
        true
    }
    fn alloc_contiguous(&mut self, n: usize) -> Option<Pfn> {
        KernelLeaf.alloc_contiguous(n)
    }
    fn free(&mut self, pfn: Pfn, order: usize) {
        KernelLeaf.free(pfn, order);
    }
    fn total(&self) -> usize {
        KernelLeaf.total()
    }
    fn free_count(&self) -> usize {
        KernelLeaf.free_count()
    }
    fn has_order(&self, order: usize) -> bool {
        KernelLeaf.has_order(order)
    }
    fn audit(&self, held: &dyn Fn(Pfn) -> bool) -> Result<(), kcore::buddy::AuditError> {
        KernelLeaf.audit(held)
    }
    fn op_begin(&mut self) -> bool {
        op_hold()
    }
    fn op_end(&mut self, took: bool, delta: i64) {
        if !took {
            return;
        }
        if delta != 0 {
            crate::vmofam::frames_moved(delta);
        }
        op_release();
    }
}

/// Begin a frame operation or a whole-run hold on this hart: interrupts off (no lock), the hart's slot marked, so an operation inside it is counted by it
/// (not published on its own). `false` (nothing done) when the hart is inside one already.
pub(crate) fn op_hold() -> bool {
    let was = crate::irq::save_and_disable();
    let slot = op_slot();
    if slot.depth.load(Ordering::Relaxed) != 0 {
        crate::irq::restore(was);
        return false;
    }
    slot.was.store(was, Ordering::Relaxed);
    slot.depth.store(1, Ordering::Relaxed);
    true
}

/// End what [`op_hold`] began (it returned `true`): interrupts back as they were.
pub(crate) fn op_release() {
    let slot = op_slot();
    let was = slot.was.load(Ordering::Relaxed);
    slot.depth.store(0, Ordering::Relaxed);
    crate::irq::restore(was);
}

/// The frame database as each hart's memory sections reach it (T311): a view over the same records and leaf with a [`SectionLeaf`], one a hart,
/// made by `init` (the source is a unit: no allocation), kept here rather than in every session (KT13: a session is a local of many frames).
/// A slot is claimed by the section that uses it (`section_mm_claim`, with its family's lock or the whole-run hold on, so interrupts are off on its hart)
/// and given back at the section's end.
struct MmSlot {
    mm: core::cell::UnsafeCell<Option<Mm<DirectMap>>>,
    claimed: core::sync::atomic::AtomicBool,
}

// SAFETY: a slot's view is reached only through `section_mm`, by its own hart, while that hart's claim on it holds (`section_mm_claim`, which
// refuses a second claim): no two references to one view exist; `init` writes every slot once, on the boot hart before any other hart runs.
unsafe impl Sync for MmSlot {}

static SECTION_MM: crate::percpu::Table<MmSlot> =
    crate::percpu::Table::new(MmSlot::empty(), MmSlot::empty);

/// The frame database as the kernel's own code reaches it (`frame_ops`; MLK1: it was the one behind `FRAME`): a view over the same records and leaf for
/// each hart, with the plain `KernelLeaf` as its source (nothing is published to a family). A slot is claimed by the guard that uses it, which keeps the
/// hart's interrupts off, so no second claim on the hart is made but by a bug (refused with a panic).
static PLAIN_MM: crate::percpu::Table<MmSlot> =
    crate::percpu::Table::new(MmSlot::empty(), MmSlot::empty);

impl MmSlot {
    const fn empty() -> MmSlot {
        MmSlot {
            mm: core::cell::UnsafeCell::new(None),
            claimed: core::sync::atomic::AtomicBool::new(false),
        }
    }
}

/// This hart's slot in [`SECTION_MM`] (a table sized for the machine's harts, `size_for`).
fn mm_slot() -> &'static MmSlot {
    SECTION_MM.get(crate::percpu::this().index.load(Ordering::Relaxed))
}

/// Size the per-hart tables of this module for `harts` harts (OD279, `smp::size_for`: boot, one hart, before any session): the operation slots, and the section and
/// frame views of every hart but the boot hart's (which `init` made with the frame database).
#[allow(clippy::expect_used)] // INVARIANT: boot only; the frame database exists since `init`
pub fn size_for(harts: usize) {
    OP_HELD.init(harts);
    job_dir_size_for(harts);
    SECTION_MM.init(harts);
    PLAIN_MM.init(harts);
    let mut g = FRAMES.lock();
    let mm = g.as_mut().expect("the frame database exists (kmem::init)");
    make_views(&SECTION_MM, 1, mm, true);
    make_views(&PLAIN_MM, 1, mm, false);
}

/// The views of `table`'s slots from `skip` on, over `mm`'s records and leaf: a memory section's (`section`, with the `SectionLeaf`) or the kernel's own code's (the plain
/// `KernelLeaf`). A frame of its own (KT13: a view is 100 bytes, and a function that makes two is a large one).
#[inline(never)]
fn make_views(
    table: &crate::percpu::Table<MmSlot>,
    skip: usize,
    mm: &Mm<DirectMap>,
    section: bool,
) {
    for slot in table.iter().skip(skip) {
        let source: alloc::boxed::Box<dyn FrameSource> = if section {
            alloc::boxed::Box::new(SectionLeaf)
        } else {
            alloc::boxed::Box::new(KernelLeaf)
        };
        // SAFETY: boot, one hart, before any other hart runs: nothing reaches the slots yet (`MmSlot`).
        unsafe { *slot.mm.get() = mm.db.view(source).map(|db| Mm { db, mem: DirectMap }) };
    }
}

/// A memory section's claim on its hart's section view (`section_mm_claim`): neither `Copy` nor `Clone` nor `Send`, so at most one exists on a hart
/// (a second claim panics), it stays on that hart, and the view (`section_mm`) is reached only by borrowing it.
pub(crate) struct SectionClaim {
    _not_send: core::marker::PhantomData<*const ()>,
}

/// Claim this hart's section view for a memory section (its family's lock or the whole-run hold is on: interrupts are off, so the claim stays on this
/// hart until `section_mm_release`). Two claims at once on one hart would be two mutable views of one value: refused with a panic.
pub(crate) fn section_mm_claim() -> SectionClaim {
    let was = mm_slot().claimed.swap(true, Ordering::Relaxed);
    assert!(!was, "two memory sections at once on one hart");
    SectionClaim {
        _not_send: core::marker::PhantomData,
    }
}

/// Give this hart's section view back (the section's end, before its locks go): the claim is consumed.
pub(crate) fn section_mm_release(claim: SectionClaim) {
    let SectionClaim { _not_send: _ } = claim;
    mm_slot().claimed.store(false, Ordering::Relaxed);
}

/// This hart's section view, for the section that holds `_claim`, for as long as the claim is borrowed (the claim is consumed only by
/// `section_mm_release`, so no reference outlives it).
#[allow(clippy::expect_used)] // INVARIANT: `init` filled every slot before any session (boot order)
pub(crate) fn section_mm(_claim: &mut SectionClaim) -> &mut Mm<DirectMap> {
    let slot = mm_slot();
    assert!(
        slot.claimed.load(Ordering::Relaxed),
        "a section's view reached without its claim"
    );
    // SAFETY: this hart's slot, claimed by the caller's section (checked above; a second claim on this hart panics, and the claim is a token
    // that is neither copied nor sent), with interrupts off while the claim holds (the family's lock or the whole-run hold is on), so this is the only
    // reference; it borrows the claim (`_claim`), which `section_mm_release` consumes only after every borrow of it has ended.
    unsafe { (*slot.mm.get()).as_mut() }.expect("kmem::init made the views")
}

/// Waits for `FRAME` (T311, `debug_stat` 268; since MLK1 only the audit's and boot's takes of it) and those of them in a
/// page fault's section (269).
static FRAME_WAITS: AtomicU64 = AtomicU64::new(0);
static FRAME_WAITS_FAULT: AtomicU64 = AtomicU64::new(0);
/// Waits at the job ledger's gate (`debug_stat` 266; T311 counted the waits for `JOBS`, which LGS3 deleted): an entry that found the frame ledger's
/// audit reading the books (`ledger_gate`), and those of them by a page fault's section's ledger (267).
static JOBS_WAITS: AtomicU64 = AtomicU64::new(0);
static JOBS_WAITS_FAULT: AtomicU64 = AtomicU64::new(0);

/// Count a wait at the ledger's gate or for `FRAME` (`frame`), and a page fault's (`in_fault`) apart.
fn note_wait(frame: bool, in_fault: bool) {
    let (all, fault) = if frame {
        (&FRAME_WAITS, &FRAME_WAITS_FAULT)
    } else {
        (&JOBS_WAITS, &JOBS_WAITS_FAULT)
    };
    all.fetch_add(1, Ordering::Relaxed);
    if in_fault {
        fault.fetch_add(1, Ordering::Relaxed);
    }
}

/// The waits at the ledger's gate and for `FRAME` since boot: `(gate, gate in faults, FRAME, FRAME in faults)` (`debug_stat` 266 to 269).
pub fn lock_waits() -> (u64, u64, u64, u64) {
    (
        JOBS_WAITS.load(Ordering::Relaxed),
        JOBS_WAITS_FAULT.load(Ordering::Relaxed),
        FRAME_WAITS.load(Ordering::Relaxed),
        FRAME_WAITS_FAULT.load(Ordering::Relaxed),
    )
}

/// Set while the frame ledger's audit reads the books (`audit_gate`): a hart that enters the job ledger's gate from outside it waits while it is.
static AUDIT: AtomicBool = AtomicBool::new(false);

/// A hart inside the job ledger's gate (LGS3, OD342): what took `JOBS` before reaches the ledger here (`jobs`, `LazyJobs`, a memory section's
/// ledger), with interrupts off for as long as the guard lives, and the frame ledger's audit (`audit_gate`) waits for every hart to be out of it,
/// so it reads the ledger and the families' published totals together, as it did inside the ledger's gate. It is no lock: entering it writes only this hart's
/// count and reads one word nobody writes but the audit, so a charge from many harts shares no line. An entry inside it (nested) does not wait.
#[must_use]
pub struct Gate {
    was: bool,
}

/// Enter the job ledger's gate (the heap's headroom settled at the outermost entry, OD227, as at a entry of the ledger's gate), counting a wait for the audit
/// (`lock_waits`), a page fault's section's (`fault`) apart.
pub fn ledger_gate(fault: bool) -> Gate {
    let was = crate::irq::save_and_disable();
    let me = crate::percpu::this();
    if me.ledger_open.load(Ordering::Relaxed) != 0 {
        me.ledger_open.fetch_add(1, Ordering::Relaxed);
        return Gate { was };
    }
    // (the gate stands where `JOBS` stood: nothing after it is held at an outer entry, or the audit, which shuts the gate and then takes the kernel
    // table's lock and `FRAME`, could wait for this hart while it waits for the audit)
    #[cfg(debug_assertions)]
    {
        let order = me.held.with(|h| h.check(klock::Class::Job, 0));
        debug_assert!(
            order.is_ok(),
            "the job ledger's gate entered holding {:?} (it stands where JOBS stood)",
            order.err().map(|v| (v.held, v.held_instance))
        );
    }
    // (the hart's count, then a look at the flag, each `SeqCst`; the audit stores the flag, then reads every count: one of the two sees the other)
    let mut waited = false;
    loop {
        let mut spins = 0u64;
        while AUDIT.load(Ordering::SeqCst) {
            waited = true;
            core::hint::spin_loop();
            crate::lockcheck::gate_watchdog(
                &mut spins,
                "the ledger's gate, shut by the frame ledger's audit",
            );
        }
        me.ledger_open.store(1, Ordering::SeqCst);
        if !AUDIT.load(Ordering::SeqCst) {
            break;
        }
        me.ledger_open.store(0, Ordering::SeqCst);
    }
    if waited {
        note_wait(false, fault);
    }
    crate::lockcheck::count_ledger_entry();
    crate::heap::at_jobs();
    Gate { was }
}

impl Drop for Gate {
    fn drop(&mut self) {
        let me = crate::percpu::this();
        debug_assert!(
            me.ledger_open.load(Ordering::Relaxed) != 0,
            "the ledger's gate left on another hart than it was entered on"
        );
        me.ledger_open.fetch_sub(1, Ordering::SeqCst);
        crate::irq::restore(self.was);
    }
}

/// Is this hart inside the job ledger's gate (a promised build through the ledger itself, `heap`)? Interrupts are off for the answer to hold.
pub fn in_ledger() -> bool {
    crate::percpu::this().ledger_open.load(Ordering::Relaxed) != 0
}

/// The frame ledger's audit holding the job ledger's gate shut (LGS3, OD342): no hart is inside it, and none enters until this goes. Taken where
/// the audit took `JOBS` (after `VMOSTORE`, before the kernel table's lock and `FRAME`); the audits are serialised by `VMOSTORE`.
pub(crate) struct AuditGate;

/// Shut the ledger's gate and wait for every hart inside it to leave.
pub(crate) fn audit_gate() -> AuditGate {
    debug_assert!(!in_ledger(), "the audit inside the ledger's gate");
    AUDIT.store(true, Ordering::SeqCst);
    for i in 0..crate::percpu::count() {
        let h = crate::percpu::hart(i);
        let mut spins = 0u64;
        while h.ledger_open.load(Ordering::SeqCst) != 0 {
            core::hint::spin_loop();
            crate::lockcheck::gate_watchdog(
                &mut spins,
                "the ledger's audit, for a hart inside the ledger's gate",
            );
        }
    }
    AuditGate
}

impl Drop for AuditGate {
    fn drop(&mut self) {
        AUDIT.store(false, Ordering::SeqCst);
    }
}

/// The guard of `FRAME`, taken by the frame ledger's audit alone (with the other harts paused: `quiesce`) and by boot (MLK1, OD315 (1)): the lock covers the
/// primary database, which nothing else reaches. Every other frame operation goes through a hart's own view (`frame_ops`, a memory section's), with no lock.
pub(crate) struct FrameHeld(Held<'static, Mm<DirectMap>>);

impl FrameHeld {
    /// Take `FRAME`, counting a wait (`lock_waits`).
    pub(crate) fn take_counted() -> FrameHeld {
        if let Some(g) = FRAMES.try_lock() {
            return FrameHeld(g);
        }
        note_wait(
            true,
            crate::percpu::this().mem_fault.load(Ordering::Relaxed),
        );
        FrameHeld(FRAMES.lock())
    }
    /// The frame database and the physical memory, borrowed from the guard.
    #[allow(clippy::expect_used)] // INVARIANT: `init` fills the cell before anything takes it (boot order)
    pub(crate) fn mm(&mut self) -> &mut Mm<DirectMap> {
        self.0.as_mut().expect("kmem::init was not called")
    }
}

/// Frames are tight (T255, FC1, `kcore::fcache`): the leaf's free count fell below the low mark (the kernel's reserve and 64 frames a hart) and
/// has not yet passed twice that. While it is up, `frame_alloc` and `frame_free_sole` go straight to the leaf's lists, and every hart empties its
/// own cache at its next safe point (`heap::service`, the idle loop), so no frame the ledger counts as free sits where a fault on another hart
/// cannot take it. Written under `PALLOC` (`with_leaf`); read without it, as a hint (`kernel_reserve_frames` keeps a cache's worth for every
/// hart). The marks live with the leaf, where a later memory-pressure signal would be raised (M5).
static FRAMES_TIGHT: AtomicBool = AtomicBool::new(false);
/// The flag's marks (`kcore::fcache::tight_marks`), set once the reserve is known (`set_tight_marks`, the frame ledger's `init`); 0 until then.
static TIGHT_LOW: AtomicUsize = AtomicUsize::new(0);
static TIGHT_HIGH: AtomicUsize = AtomicUsize::new(0);
/// Times the flag went up (`debug_stat` 233).
static TIGHT_RISES: AtomicU64 = AtomicU64::new(0);

fn note_tight(free: usize) {
    let marks = (
        TIGHT_LOW.load(Ordering::Relaxed),
        TIGHT_HIGH.load(Ordering::Relaxed),
    );
    let was = FRAMES_TIGHT.load(Ordering::Relaxed);
    let now = kcore::fcache::tight_next(was, free, marks);
    if now != was {
        FRAMES_TIGHT.store(now, Ordering::Release);
        if now {
            TIGHT_RISES.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// Set the marks of `FRAMES_TIGHT` from the kernel's reserve (frames) and the harts online (once, at the end of boot).
pub fn set_tight_marks(reserve: u64, harts: usize) {
    let (low, high) =
        kcore::fcache::tight_marks(usize::try_from(reserve).unwrap_or(usize::MAX), harts);
    TIGHT_HIGH.store(high, Ordering::Relaxed);
    TIGHT_LOW.store(low, Ordering::Relaxed);
    with_leaf(|_| ());
}

/// [`FRAMES_TIGHT`] (a hint: read without `FRAME`).
pub fn frames_tight() -> bool {
    FRAMES_TIGHT.load(Ordering::Acquire)
}

/// How many times frames became tight.
pub fn tight_rises() -> u64 {
    TIGHT_RISES.load(Ordering::Relaxed)
}

/// Does this hart hold frames in its cache while frames are tight (its next safe point must flush it)?
pub fn cache_wants_flush() -> bool {
    frames_tight() && crate::percpu::this().frame_cache.mirror() != 0
}

static FRAMES: Cell<Mm<DirectMap>> = klock::Spin::new(klock::Class::Frame, 0, None);
/// The kernel's own address space object (regions the kernel maps lazily, which only the self-tests use, and its page table): under its own lock (class
/// `KSTACK`, instance 2), before `FRAME` (`get_as`).
pub(crate) static KASPACE: Cell<AddressSpace> = klock::Spin::new(klock::Class::Kstack, 2, None);

/// The kernel's root page table (a frame number), set once at boot. The top-level entries never change after boot (OD41); the second level and below of the
/// stack window are edited under `KPT`.
static KERNEL_ROOT: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// The lock of the kernel page table's edits (class `KSTACK`, instance 1: the stack slots, instance 0, come first): the stack window is mapped under
/// it, before the frame lock (T224).
pub static KPT: klock::Spin<(), crate::lockcheck::Machine> =
    klock::Spin::new(klock::Class::Kstack, 1, ());

/// A view of the kernel's page table (for the creation of a process, which copies its upper half, and for the edits made under `KPT`). Do not `destroy` it.
pub fn kernel_table() -> PageTable {
    PageTable::from_root(KERNEL_ROOT.load(core::sync::atomic::Ordering::Relaxed))
}

/// The shared side of the per-hart frame caches: the leaf, each call one take of `PALLOC` (SCHED-SMP-SPEC 3.10 as amended 2026-11-30). A
/// refill or a drain moves frames between the leaf's free count and a cache whose mirror is stored only when the cache's section ends, after
/// `PALLOC` is released; so the first one in a section opens the bracket of [`CACHE_FLUSHING`] that the frame ledger's audit and the leak oracle
/// wait out, and [`with_cache`] closes it once the mirror is stored (`FRAME` no longer covers the move, T271).
struct SharedFrames {
    opened: bool,
}

impl SharedFrames {
    fn open(&mut self) {
        if !self.opened {
            flush_begin();
            self.opened = true;
        }
    }
}

impl kcore::fcache::Shared for SharedFrames {
    fn refill(&mut self, out: &mut [u64]) -> usize {
        self.open();
        let class = class_now();
        // (LA1: the takes of the leaf's lock (and what it takes) are the cache's refill, the lock census's refill column. While frames are tight (T255) the cache is
        // emptied and a frame goes straight to or from the leaf: the cache's refill at its smallest, a batch of one, which is not a take on the call's own account
        // (OD312's rule is for the steady state; MLK4's acceptance: no take of `PALLOC` outside the refill column, tight frames included)
        crate::census::refill_begin();
        let got = with_leaf(|l| {
            CacheLeaf {
                palloc: &mut l.palloc,
                records: l.records,
                class,
            }
            .refill(out)
        })
        .unwrap_or(0);
        crate::census::refill_end();
        got
    }
    fn drain(&mut self, frames_back: &[u64]) {
        self.open();
        crate::census::refill_begin();
        with_leaf(|l| {
            CacheLeaf {
                palloc: &mut l.palloc,
                records: l.records,
                class: Class::R,
            }
            .drain(frames_back)
        });
        crate::census::refill_end();
    }
}

/// A zeroed frame (reference count 1) from this hart's cache, which refills from the leaf in batches under `PALLOC` (L16, T271). Callable under
/// any lock but `PALLOC` itself (OD224): with `FRAME` or `HEAP` held or inside the ledger's gate (the heap refills a slab with it inline).
///
/// The frame is zeroed, all of it, before it is handed out: the leaf's lists are LIFO, so a refill brings the frames a process teardown has
/// just freed, and a kernel frame would otherwise carry another owner's bytes, its user code included. Under QEMU's TCG that code is the
/// trouble (the T315 hang): a page that held executed code keeps its translated blocks until a store overwrites each one, and until then every
/// store to the page takes the emulator's slow path, about a microsecond each; a 2048-byte slab object fills half a frame, so the blocks in the
/// other half lived on, and a scheduler run-queue node on such a frame made every scheduler operation a hundred times slower. Writing the whole
/// frame retires them all (OD226).
pub fn frame_alloc() -> Option<u64> {
    let pfn = cache_take()?;
    zero_frame_now(pfn);
    Some(pfn)
}

/// A frame (reference count 1, **not zeroed**) from this hart's cache: the order-0 path of the frame database ([`KernelLeaf`]) and of [`frame_alloc`]. Callable
/// under any lock but `PALLOC` itself.
fn cache_take() -> Option<u64> {
    crate::lockcheck::check_use(klock::Class::Palloc); // (the order checker sees every call, not only the ones that refill)
    if frames_tight() {
        // (straight to the leaf, the cache emptied first: a flush, which the ledger's audit waits out)
        tight_op(|c, s| c.alloc_tight(s))
    } else {
        with_cache(|c, s| c.alloc(s))
    }
}

/// Zero frame `pfn` through the direct map.
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: a frame number is below 2^52, so its address in the direct map does not overflow
fn zero_frame_now(pfn: u64) {
    // SAFETY: a frame the cache or the leaf has just handed out (reference count 1, held by the caller alone), in direct-mapped RAM (the
    // direct map covers every managed frame), one page, nothing else reads or writes it yet.
    unsafe {
        core::ptr::write_bytes(
            (direct_base() + (pfn << 12)) as *mut u8,
            0,
            PAGE_SIZE as usize,
        )
    };
}

/// Run `f` on this hart's cache with interrupts off, and close the bracket a refill or drain inside it opened once the cache's mirror is stored.
fn with_cache<R>(f: impl FnOnce(&mut kcore::fcache::FrameCache, &mut SharedFrames) -> R) -> R {
    let mut shared = SharedFrames { opened: false };
    let was = crate::irq::save_and_disable();
    // SAFETY: interrupts are off, and this is the calling hart's own record.
    let r = unsafe {
        crate::percpu::this()
            .frame_cache
            .with(|c| f(c, &mut shared))
    };
    // (the bracket closed with interrupts still off, MLK1: the frame ledger's audit pauses harts only where they take interrupts, so a hart it stops is never
    // between the leaf's move and the mirror)
    if shared.opened {
        flush_end();
    }
    crate::irq::restore(was);
    r
}

/// Run `f` on this hart's cache as a flush (frames are tight: the cache is emptied and a frame goes straight to or from the leaf), inside the
/// bracket of [`CACHE_FLUSHING`] that the frame ledger's audit and the leak oracle wait out (the mirror of the cache's length is stored after the
/// leaf has the frames).
fn tight_op<R>(f: impl FnOnce(&mut kcore::fcache::FrameCache, &mut SharedFrames) -> R) -> R {
    let was = crate::irq::save_and_disable();
    flush_begin();
    let r = with_cache(f);
    flush_end();
    crate::irq::restore(was);
    r
}

/// Flushes of a hart's frame cache under way (T294, T255: several harts flush at once when frames become tight, so a count, not a parity): the
/// cache's length is mirrored after the leaf has the frames back, a moment the frame ledger's audit must not read in.
static CACHE_FLUSHING: AtomicU64 = AtomicU64::new(0);
/// Flushes begun and ended, one each (a reading with none under way at its start keeps its terms only if this has not moved meanwhile).
static CACHE_FLUSHES: AtomicU64 = AtomicU64::new(0);

fn flush_begin() {
    CACHE_FLUSHING.fetch_add(1, Ordering::AcqRel);
    CACHE_FLUSHES.fetch_add(1, Ordering::AcqRel);
}

fn flush_end() {
    CACHE_FLUSHES.fetch_add(1, Ordering::AcqRel);
    CACHE_FLUSHING.fetch_sub(1, Ordering::AcqRel);
}

/// `(flushes under way, flushes begun and ended)`: a reading is quiet when the first is 0 at its start and the pair is the same at its end.
pub fn cache_flushes() -> (u64, u64) {
    (
        CACHE_FLUSHING.load(Ordering::Acquire),
        CACHE_FLUSHES.load(Ordering::Acquire),
    )
}

/// Give every frame in this hart's cache back to the leaf (a hart going offline, PM1).
pub fn flush_frame_cache() {
    // (the order checker's record is the hart's own and is read with interrupts off: the heap's `service` calls this with them on when frames are tight, and the check
    // came before they were masked; AVR6's frame exhaustion tests are the first to run the machine out of frames with the service running)
    let was = crate::irq::save_and_disable();
    crate::lockcheck::check_use(klock::Class::Palloc);
    flush_begin();
    with_cache(|c, s| c.flush(s));
    flush_end();
    crate::irq::restore(was);
}

/// Give a frame back to this hart's cache; the caller holds its only reference (a kernel-owned frame: a slab, a stack, an IOMMU structure).
/// Callable under any lock but `PALLOC` itself, as [`frame_alloc`].
pub fn frame_free_sole(pfn: u64) {
    cache_give(pfn);
}

/// Give a frame at count 1, its only reference the giver's, to this hart's cache ([`frame_free_sole`]; the frame database's order-0 free, [`KernelLeaf`]).
fn cache_give(pfn: u64) {
    crate::lockcheck::check_use(klock::Class::Palloc);
    if frames_tight() {
        tight_op(|c, s| c.free_tight(pfn, s));
        return;
    }
    with_cache(|c, s| c.free_sole(pfn, s));
}

/// Frames the harts' caches hold (free for the leak oracles).
pub fn cached_frames() -> usize {
    (0..crate::percpu::count())
        .map(|i| crate::percpu::hart(i).frame_cache.mirror())
        .sum()
}

/// The frame database alone, for the code that needs only frames (the kernel stacks, the IOMMU's structures, the leak oracles, the self-tests): this hart's
/// own view of it, with this hart's interrupts off until the guard goes (MLK1, OD315 (1): no lock; the frame ledger's audit pauses the other harts, which
/// stop only with interrupts on, so it never sees what a holder of this guard has half done). A hart holds at most one.
pub struct Frames {
    mm: &'static mut Mm<DirectMap>,
    was: bool,
    _not_send: core::marker::PhantomData<*const ()>,
}

/// [`Frames`]'s state, borrowed from the guard.
pub struct FramesParts<'g> {
    pub mm: &'g mut Mm<DirectMap>,
}

/// [`JobsRef`]'s state, borrowed from the guard.
pub struct JobsParts<'g> {
    pub jobs: &'g kcore::job::Jobs,
}

impl Drop for Frames {
    fn drop(&mut self) {
        // (the claim let go before interrupts are back: nothing on this hart can reach the slot while it is still marked)
        plain_slot().claimed.store(false, Ordering::Relaxed);
        crate::irq::restore(self.was);
    }
}

/// This hart's slot in [`PLAIN_MM`] (a table sized for the machine's harts, `size_for`). Interrupts are off for the caller.
fn plain_slot() -> &'static MmSlot {
    PLAIN_MM.get(crate::percpu::this().index.load(Ordering::Relaxed))
}

impl Frames {
    /// The state, borrowed from the guard.
    pub fn parts(&mut self) -> FramesParts<'_> {
        FramesParts { mm: &mut *self.mm }
    }
    /// The frame database and the physical memory, borrowed from the guard.
    pub fn mm(&mut self) -> &mut Mm<DirectMap> {
        &mut *self.mm
    }
}

/// The job ledger inside its gate (`ledger_gate`, LGS3: it was `JOBS`), for the code that reads or changes the ledger outright.
pub struct JobsRef {
    _gate: Gate,
}

impl JobsRef {
    /// The state, borrowed from the guard.
    pub fn parts(&mut self) -> JobsParts<'_> {
        JobsParts { jobs: ledger() }
    }
    /// The ledger.
    pub fn jobs(&mut self) -> &kcore::job::Jobs {
        ledger()
    }
}

/// The job ledger reached lazily (OSP4 part 2; LGS3): each charge or credit enters the ledger's gate around itself alone (`JobsAt::with`,
/// `<dyn JobsAt>::at`), and a reach of the whole ledger (`JobsAt::ledger`) enters it and stays until this goes. No lock is taken.
pub struct LazyJobs {
    gate: Option<Gate>,
}

impl LazyJobs {
    pub fn new() -> LazyJobs {
        LazyJobs { gate: None }
    }
}

impl Default for LazyJobs {
    fn default() -> Self {
        Self::new()
    }
}

impl kcore::job::JobsAt for LazyJobs {
    fn step_point(&mut self) {
        // (the gate holds interrupts off: let go of it first)
        self.gate = None;
        crate::irq::window();
    }

    fn ledger(&mut self) -> &kcore::job::Jobs {
        if self.gate.is_none() {
            self.gate = Some(ledger_gate(false));
        }
        ledger()
    }

    fn counters(&mut self) -> &kcore::job::Jobs {
        ledger()
    }

    fn heads(&self) -> &kcore::jobhead::JobHeads {
        job_heads()
    }

    fn machine(&self) -> &kcore::machine::Machine {
        machine()
    }

    fn processes(&self, id: kcore::job::JobId) -> u64 {
        ledger().processes(id)
    }

    fn with(&mut self, f: &mut dyn FnMut(&kcore::job::Jobs)) {
        let _gate = self.gate.is_none().then(|| ledger_gate(false));
        f(ledger());
    }

    /// As a memory section's ledger (`vmofam::Ledger`): the build's allocations are paid from the promise.
    fn promised_build(&mut self, f: &mut dyn FnMut()) {
        let me = crate::percpu::this();
        me.promise_build
            .fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        f();
        me.promise_build
            .fetch_sub(1, core::sync::atomic::Ordering::Relaxed);
    }
}

/// The job ledger (LGS3, OD342): one handle, made at boot (`init`) and kept for good. Its charges and credits take no lock (atomics with a
/// per-hart stock, `PerHart::ledger_stock`); a change of a job's structure takes that job's lock (`JobLocks`). Reached inside the ledger's gate
/// (`jobs`, `LazyJobs`, a memory section's ledger) where the frame ledger's audit must not read between two of its changes.
static LEDGER: core::sync::atomic::AtomicPtr<kcore::job::Jobs> =
    core::sync::atomic::AtomicPtr::new(core::ptr::null_mut());

/// The job ledger if it is made (null before `init`): for the collector's looks, which may run before it.
pub fn ledger_if_made() -> Option<&'static kcore::job::Jobs> {
    let p = LEDGER.load(Ordering::Acquire);
    // SAFETY: as `ledger`.
    unsafe { p.as_ref() }
}

/// The job ledger, with no lock and outside the gate (for readers the audit does not care about: a count, a policy, a job's scheduling limits).
#[allow(clippy::expect_used)] // INVARIANT: `init` stores the pointer before anything that reaches a job runs
pub fn ledger() -> &'static kcore::job::Jobs {
    let p = LEDGER.load(Ordering::Acquire);
    // SAFETY: the pointer is null or the box `init` leaked, which is never freed; it is only read through `&` (a handle: its state is atomics and
    // the per-job locks).
    unsafe { p.as_ref() }.expect("the job ledger is made at boot")
}

/// The directory of job slots (KLIM1, OD407 (1), `klock::jobdir`): chunks of 64 slots that never move, each slot the job's record and its `klock` spin lock
/// of class `JOB` (the instance the job's index), made on demand up to the objects backstop. One share is kept here for good for `size_for` (the caches of free
/// slots of the harts once their number is known); the ledger, the job heads and the CPU accounting table hold the others.
type JobDirectory = klock::jobdir::Dir<crate::lockcheck::Machine>;

/// The directory `init` made (null before it), a share of the ledger's.
static JOB_DIR: core::sync::atomic::AtomicPtr<JobDirectory> =
    core::sync::atomic::AtomicPtr::new(core::ptr::null_mut());

// A job slot's memory: the record the directory keeps and the job's lock beside it, as the allocator charges a slot of them (`kcore::job::JOB_RECORD_BYTES` holds
// twice that, a chunk being made whole). The kernel's share, the lock of the body, is what `KERNEL_JOB_SLOT_EXTRA` allows.
const _: () = assert!(
    core::mem::size_of::<klock::Spin<kcore::job::JobBody, crate::lockcheck::Machine>>()
        <= kcore::job::KERNEL_JOB_SLOT_EXTRA as usize
);
const _: () = assert!(
    core::mem::size_of::<klock::jobdir::KSlot<crate::lockcheck::Machine>>()
        <= core::mem::size_of::<kcore::job::JobSlot>() + kcore::job::KERNEL_JOB_SLOT_EXTRA as usize
);

/// The takes of job `index`'s lock since boot (`debug_stat` 355).
pub fn job_lock_takes(index: usize) -> u64 {
    u32::try_from(index)
        .ok()
        .and_then(|i| ledger().dir().slot(i))
        .map_or(0, kcore::job::JobSlot::takes)
}

/// Give the job directory's free slots a cache for each of `harts` harts (`size_for`).
fn job_dir_size_for(harts: usize) {
    let p = JOB_DIR.load(Ordering::Acquire);
    // SAFETY: the pointer is null or the one `init` kept from the `Arc` it made the directory in (never freed).
    if let Some(d) = unsafe { p.as_ref() } {
        // SAFETY: boot, one hart, before any other hart starts (`smp::size_for`'s contract), so no other reference to the directory's pool is in use: the
        // ledger's lookups end with each call, and none runs across this one.
        unsafe { d.size_for(harts) };
    }
}

/// The job ledger's stocks (LGS3, `kcore::ledger::Stocks`): each hart's `PerHart::ledger_stock`, the hart's dense index its place.
struct KernelStocks;

impl kcore::ledger::Stocks for KernelStocks {
    fn stock(&self, h: usize) -> Option<&kcore::ledger::Stock> {
        (h < crate::percpu::count()).then(|| &crate::percpu::hart(h).ledger_stock)
    }
    fn count(&self) -> usize {
        crate::percpu::count()
    }
}

/// The job heads (JBO1, `kcore::jobhead`): a share of the ledger's, kept for good when the ledger is made at boot (`init`).
static JOB_HEADS: core::sync::atomic::AtomicPtr<kcore::jobhead::JobHeads> =
    core::sync::atomic::AtomicPtr::new(core::ptr::null_mut());

/// The job heads, with no lock (JBO1): made with the ledger, before any job, process or user call exists.
#[allow(clippy::expect_used)] // INVARIANT: `init` stores the pointer before anything that reaches a job runs
pub fn job_heads() -> &'static kcore::jobhead::JobHeads {
    let p = JOB_HEADS.load(core::sync::atomic::Ordering::Acquire);
    // SAFETY: the pointer is null or points into an `Arc` of which `init` leaked one share, so the heads are never freed; they are only read through
    // `&` (their fields are atomics).
    unsafe { p.as_ref() }.expect("the job heads are made with the ledger at boot")
}

/// A share of the job heads (JBO1: the user state's, for the sweep's roots), with no lock.
#[allow(clippy::expect_used)] // INVARIANT: `init` stores the pointer before anything that reaches a job runs
pub fn job_heads_shared() -> alloc::sync::Arc<kcore::jobhead::JobHeads> {
    let p = JOB_HEADS.load(core::sync::atomic::Ordering::Acquire);
    assert!(
        !p.is_null(),
        "the job heads are made with the ledger at boot"
    );
    // SAFETY: `p` came from `Arc::into_raw` in `init`, whose share is never given back, so the allocation is live and its count at least 1: one more
    // share is counted before `from_raw` makes it, and the share kept by `init` stays.
    unsafe {
        alloc::sync::Arc::increment_strong_count(p);
        alloc::sync::Arc::from_raw(p)
    }
}

/// The machine's state (LGS2, OD341, `kcore::machine`): the commit counter, the heap's account, the swap maps, the kernel's own charges, read
/// and changed with no lock. A share of the ledger's, kept for good when the ledger is made at boot (`init`), as the job heads are.
static MACHINE: core::sync::atomic::AtomicPtr<kcore::machine::Machine> =
    core::sync::atomic::AtomicPtr::new(core::ptr::null_mut());

/// The machine's state, with no lock: made in `init`, before the heap leaves its early-boot arena and before anything charges.
#[allow(clippy::expect_used)] // INVARIANT: `init` stores the pointer before anything that reaches the machine's state runs
pub fn machine() -> &'static kcore::machine::Machine {
    let p = MACHINE.load(core::sync::atomic::Ordering::Acquire);
    // SAFETY: the pointer is null or points into an `Arc` of which `init` leaked one share, so the state is never freed; it is only read
    // through `&` (its fields are atomics).
    unsafe { p.as_ref() }.expect("the machine's state is made with the ledger at boot")
}

/// The commit counter's cells (`kcore::commit::Harts`): each hart's `PerHart::commit_stock`, the hart's dense index its place.
struct KernelHarts;

impl kcore::commit::Harts for KernelHarts {
    fn here(&self) -> usize {
        crate::percpu::this().index.load(Ordering::Relaxed)
    }
    fn cell(&self, i: usize) -> Option<&AtomicU64> {
        (i < crate::percpu::count()).then(|| &crate::percpu::hart(i).commit_stock)
    }
    fn merging(&self, i: usize) -> Option<&AtomicU64> {
        (i < crate::percpu::count()).then(|| &crate::percpu::hart(i).commit_merging)
    }
    fn count(&self) -> usize {
        crate::percpu::count()
    }
    /// With interrupts off, so the hart is not left mid-way (the ledger's stock and the commit's cell are this hart's for all of `f`).
    fn pinned(&self, f: &mut dyn FnMut(usize)) {
        let was = crate::irq::save_and_disable();
        f(crate::percpu::this().index.load(Ordering::Relaxed));
        crate::irq::restore(was);
    }
}

/// The swap areas' maps (`kcore::swapmap::SwapStore`): for each place the box of its map (`kcore::swapmap::Blocks`, made outside the ledger's gate by
/// `swap_prepare` and charged to the job that attaches the area), its address kept in an atomic. `kcore::swapmap` puts a place's box at an attach (the place is
/// the attach's by a compare-and-swap of its state word), reads it only while it holds a use of the area there, and takes it out only for the reaper, after the
/// area's last use is gone, so a box is never freed while it is read.
struct KernelStore {
    maps: [core::sync::atomic::AtomicPtr<kcore::swapmap::Blocks>; kcore::swapmap::SWAP_AREAS_MAX],
}

impl KernelStore {
    const fn new() -> KernelStore {
        KernelStore {
            maps: [const { core::sync::atomic::AtomicPtr::new(core::ptr::null_mut()) };
                kcore::swapmap::SWAP_AREAS_MAX],
        }
    }
}

impl kcore::swapmap::SwapStore for KernelStore {
    fn put(
        &self,
        i: usize,
        map: kcore::fbox::FBox<kcore::swapmap::Blocks>,
    ) -> Result<(), kcore::fbox::FBox<kcore::swapmap::Blocks>> {
        let Some(slot) = self.maps.get(i) else {
            return Err(map);
        };
        let raw = alloc::boxed::Box::into_raw(map.into_box()).cast::<kcore::swapmap::Blocks>();
        // (the box before the pointer: a reader that sees the pointer sees the map; the swap map publishes the area after both)
        match slot.compare_exchange(
            core::ptr::null_mut(),
            raw,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => Ok(()),
            Err(_) => {
                // SAFETY: `raw` is the box just leaked above, taken back unchanged; the place's box is another's.
                Err(kcore::fbox::FBox::from_box(unsafe {
                    alloc::boxed::Box::from_raw(raw.cast::<[kcore::swapmap::Blocks; 1]>())
                }))
            }
        }
    }

    fn word(&self, i: usize, w: u64) -> Option<&AtomicU64> {
        let p = self.maps.get(i)?.load(Ordering::Acquire);
        // SAFETY: `p` is the box `put` leaked for place `i`, and the caller holds a use of the area there, so the reaper has not taken it out (it takes it
        // only after the area's last use is gone) and cannot until the use is dropped: the map is live for the borrow, and is only reached through `&`
        // (its words are atomics).
        unsafe { p.as_ref() }?.get(w)
    }

    fn take(&self, i: usize) -> Option<kcore::fbox::FBox<kcore::swapmap::Blocks>> {
        let p = self
            .maps
            .get(i)?
            .swap(core::ptr::null_mut(), Ordering::AcqRel);
        if p.is_null() {
            return None;
        }
        // SAFETY: `p` is the box `put` leaked (a one-element box of the map); the swap above took it out of the store, and the caller took the area's last use (or
        // found none at its death), so no reference into it is live.
        Some(kcore::fbox::FBox::from_box(unsafe {
            alloc::boxed::Box::from_raw(p.cast::<[kcore::swapmap::Blocks; 1]>())
        }))
    }
}

/// A lazy ledger (`LazyJobs`): the ledger's gate entered at each charge or credit, not now.
pub fn lazy_jobs() -> LazyJobs {
    LazyJobs::new()
}

/// The ledger inside its gate (LGS3: it was a take of `JOBS`), until the guard goes.
pub fn jobs() -> JobsRef {
    JobsRef {
        _gate: ledger_gate(false),
    }
}

/// The frame database alone: this hart's view of it, interrupts off until the guard goes (no lock: `Frames`).
#[track_caller]
#[allow(clippy::expect_used, clippy::panic)] // INVARIANT: `init` made the views before anything asks; a second guard on a hart is a kernel bug, refused as a second take of a lock was
pub fn frame_ops() -> Frames {
    let was = crate::irq::save_and_disable();
    let slot = plain_slot();
    assert!(
        !slot.claimed.swap(true, Ordering::Relaxed),
        "two frame guards at once on one hart"
    );
    // SAFETY: this hart's slot, claimed by this guard alone (a second claim on this hart panics above), with interrupts off until the guard drops, so this is the only
    // reference to the view; the guard releases the claim first when it drops, and the field is private, so safe code cannot move the reference out and past it.
    let mm = unsafe { (*slot.mm.get()).as_mut() }.expect("kmem::init made the views");
    Frames {
        mm,
        was,
        _not_send: core::marker::PhantomData,
    }
}

/// This hart is inside a frame operation, a whole-run hold or a frame guard (MLK1: what `FRAME` held was before): the switch-point check (`lockcheck::switch_point`, which
/// `irq::window` calls) refuses a switch there: it would leave this hart's slot marked. The caller's interrupts are off (the hart is its own).
pub(crate) fn frame_ops_held() -> bool {
    op_slot().depth.load(Ordering::Relaxed) != 0 || plain_slot().claimed.load(Ordering::Relaxed)
}

/// The order of the largest block the leaf has free, plus one (0: none), for `debug_stat` 408 (asked of `has_order`, one take of the leaf's lock an order, as the
/// allocator's other questions are).
pub fn leaf_largest_order_plus_one() -> u64 {
    (0..=kcore::buddy::MAX_ORDER)
        .rev()
        .find(|&k| KernelLeaf.has_order(k))
        .map_or(0, |k| (k as u64).saturating_add(1))
}

/// The frames the leaf has free (under the leaf's own lock).
pub fn leaf_free_count() -> usize {
    KernelLeaf.free_count()
}

/// The primary frame database under `FRAME` (the frame ledger's audit, with every other hart paused: `quiesce::stop_others`).
pub(crate) fn audit_frames() -> FrameHeld {
    FrameHeld::take_counted()
}

extern "C" {
    static __text_start: u8;
    static __text_end: u8;
    static __rodata_start: u8;
    static __rodata_end: u8;
    static __data_start: u8;
    static __kernel_end: u8;
    static __stack_bottom: u8;
    static __stack_top: u8;
}

/// The boot hart's boot stack, `[low, high)` (the linker's `.stack`; its idle thread runs on it).
pub fn boot_stack() -> (u64, u64) {
    (sym(addr_of!(__stack_bottom)), sym(addr_of!(__stack_top)))
}

fn sym(s: *const u8) -> u64 {
    s as u64
}

pub struct Sections {
    pub text: (u64, u64),
    pub rodata: (u64, u64),
    pub data: (u64, u64),
}

/// The kernel image's sections (virtual addresses).
pub fn sections() -> Sections {
    // Taking the address of a linker-defined symbol reads nothing.
    Sections {
        text: (sym(addr_of!(__text_start)), sym(addr_of!(__text_end))),
        rodata: (sym(addr_of!(__rodata_start)), sym(addr_of!(__rodata_end))),
        data: (sym(addr_of!(__data_start)), sym(addr_of!(__kernel_end))),
    }
}

#[allow(clippy::arithmetic_side_effects, clippy::expect_used)] // INVARIANT: boot code: the linker's section bounds, mapped once; a failure to map is a kernel that cannot run
fn map_image(pt: &mut PageTable, mm: &mut Mm<DirectMap>, (start, end): (u64, u64), perms: Perms) {
    let mut va = start;
    while va < end {
        pt.map(
            mm,
            va,
            (va - crate::arch::kernel_delta()) / PAGE_SIZE,
            perms,
        )
        .expect("mapping the kernel image");
        va += PAGE_SIZE;
    }
}

/// Build the kernel page table and switch to it. Needs the heap and the early
/// boot table (which maps the direct map, so new tables can be written).
#[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under
#[allow(clippy::arithmetic_side_effects, clippy::expect_used)] // INVARIANT: boot code: addresses come from the device tree and the linker script; a kernel that cannot build its own page table cannot run
pub fn init() {
    let s = sections();
    // What memory exists and which of it the allocator may have (PL4, KERNEL-V1-SPEC 2.3): the tree's `memory` ranges, minus its reserved
    // ranges (firmware), the loader's reservation block, the tree's own frames and the kernel image. Nothing here is a constant.
    let delta = crate::arch::kernel_delta();
    let image_start = s.text.0 - delta;
    let image_end = s.data.1 - delta;
    let (memory, mut reserved) =
        crate::dtb::memory_map().expect("a device tree below 64 GiB that describes the machine's memory (T180: RAM above 64 GiB is not supported yet)");
    reserved.push((image_start, image_end - image_start));
    // Firmware keeps its footprint just below the load address. The tree normally says so (OpenSBI adds `/reserved-memory`), but a tree
    // that does not must not make the firmware's own memory the first thing handed out (and the frame metadata's home): the 2 MiB below the
    // image (where OpenSBI's own region ends at the default load address) stays reserved when it lies in the same RAM range. Nothing more:
    // the cost is a fixed 2 MiB wherever the image is.
    if let Some(&(base, _)) = memory
        .iter()
        .find(|&&(b, s)| b <= image_start && image_start < b.saturating_add(s))
    {
        reserved.push((
            base.max(image_start.saturating_sub(2 << 20)),
            image_start - base.max(image_start.saturating_sub(2 << 20)),
        ));
    }
    // Only the physical space the direct map reaches is used (`DIRECT_MAP_PHYS_LIMIT`): RAM above it is left alone, loudly.
    let limit = abi::layout::DIRECT_MAP_PHYS_LIMIT;
    if memory.iter().any(|&(b, s)| b.saturating_add(s) > limit) {
        use core::fmt::Write;
        let _ = writeln!(
            crate::console::Console,
            "kernel: RAM above {} GiB is not used (the direct map ends there)",
            limit >> 30
        );
    }
    let memory: alloc::vec::Vec<(u64, u64)> = memory
        .iter()
        .filter(|&&(b, _)| b < limit)
        .map(|&(b, s)| (b, s.min(limit - b)))
        .collect();
    let usable = kcore::memmap::usable_frames(&memory, &reserved);
    let usable_total: usize = usable.iter().map(|r| r.1).sum();
    // The frame metadata (MM2, T271): for every managed frame the database's `Record` and the leaf allocator's `Link`, two arrays (KERNEL-V1-SPEC
    // 6 as amended 2026-11-30) carved from the start of the first usable range that can hold them, before any allocator exists and never from
    // the kernel heap: the records first, then the links. Their frames are not managed (the allocator starts after them) but are direct-mapped
    // read-write with the rest of the usable memory, by the loop below.
    let meta_frames =
        (usable_total * (RECORD_BYTES + LINK_BYTES)).div_ceil(PAGE_SIZE as usize) as u64;
    let host = usable
        .iter()
        .position(|r| r.1 as u64 > meta_frames)
        .expect("a range of memory big enough for the frame metadata");
    let managed_ranges: alloc::vec::Vec<(u64, usize)> = usable
        .iter()
        .enumerate()
        .map(|(i, &(f, c))| {
            if i == host {
                (f + meta_frames, c - meta_frames as usize)
            } else {
                (f, c)
            }
        })
        .collect();
    let managed: usize = managed_ranges.iter().map(|r| r.1).sum();
    // SAFETY: boot code, one hart, before anything reads it.
    unsafe { *addr_of_mut!(USABLE) = usable.clone() };
    let meta_at =
        crate::kmem::direct_base() + usable.get(host).expect("the host range").0 * PAGE_SIZE;
    let records: &'static [Record] = {
        let at = meta_at as *mut Record;
        // SAFETY: the first `meta_frames` frames of a usable range are RAM that nothing else uses and the allocator will not hand out; the
        // early boot table direct-maps all physical space below 64 GiB; `managed` records and `managed` links fit in `meta_frames` frames
        // (sized from the larger `usable_total`); the start of a frame is aligned for a `Record`; an all-zero `Record` is a valid value (two
        // atomic words at zero) and the memory is cleared before the slice is formed; the links' slice below starts past this one's end, so
        // the two never overlap, and nothing else refers to that memory.
        unsafe {
            core::ptr::write_bytes(at, 0, managed);
            core::slice::from_raw_parts(at, managed)
        }
    };
    let links: &'static mut [Link] = {
        let at = (meta_at + (managed * RECORD_BYTES) as u64) as *mut Link;
        // SAFETY: as for the records: inside the carved frames, past the records' end (`managed * RECORD_BYTES` bytes from a frame's start,
        // a multiple of `Link`'s alignment of 4), cleared before it is formed (an all-zero `Link` is a valid value), the only reference.
        unsafe {
            core::ptr::write_bytes(at, 0, managed);
            core::slice::from_raw_parts_mut(at, managed)
        }
    };
    let memory_frames: usize = kcore::memmap::usable_frames(&memory, &[])
        .iter()
        .map(|r| r.1)
        .sum();
    // SAFETY: boot code, one hart, before anything reads it.
    unsafe {
        *addr_of_mut!(STATS) = MemStats {
            memory_frames: memory_frames as u64,
            usable_frames: usable_total as u64,
            managed_frames: managed as u64,
            meta_frames,
            ram_first: memory.iter().map(|r| r.0).min().unwrap_or(0) / PAGE_SIZE,
            ram_end: memory
                .iter()
                .map(|r| r.0.saturating_add(r.1))
                .max()
                .unwrap_or(0)
                / PAGE_SIZE,
            image_first: image_start / PAGE_SIZE,
            image_end: image_end.div_ceil(PAGE_SIZE),
        };
    }
    // What the tree says about the devices (parsed once): the IOMMU (IOMMU5) and the interrupt controller (PL5c, with the IOMMU's sources),
    // and what the windows a physical VMO may name (PL5, D1) are made of: every admitted device range minus what the kernel itself drives
    // (the console, the test finisher, the APLIC's pages and the IOMMU's registers, all found in the tree) and minus RAM and everything
    // reserved. The windows themselves are built only once the IOMMU denies every device (`build_windows`, IOMMU-SPEC 2.4).
    {
        let nodes: &'static [kcore::fdt::Node] = crate::dtb::boot_tree().unwrap_or_default();
        let ram: alloc::vec::Vec<(u64, u64)> =
            memory.iter().chain(reserved.iter()).copied().collect();
        crate::iommu::discover(nodes, &ram);
        crate::aia::discover(
            nodes,
            &crate::dtb::intc_harts(),
            &ram,
            crate::iommu::kernel_sources(),
        );
        let mut driven: alloc::vec::Vec<(u64, u64)> = alloc::vec::Vec::new();
        driven.extend(crate::console::base().map(|b| (b, 0x1000)));
        driven.extend(crate::finisher::base().map(|b| (b, 0x1000)));
        driven.extend(crate::aia::pages().map(|p| (p, 0x1000)));
        driven.extend(crate::iommu::page().map(|p| (p, 0x1000)));
        // a host whose map puts only some of its functions behind the IOMMU gets no window (IOMMU-SPEC 2.6): say so, or the
        // cause of every later PCI failure is invisible
        for host in nodes.iter().filter(|n| {
            n.is_compatible(kcore::iommutree::PCI_HOST)
                && n.prop("iommu-map").is_some()
                && !kcore::iommutree::fully_behind_the_iommu(n, nodes)
        }) {
            use core::fmt::Write;
            let _ = writeln!(
                crate::console::Console,
                "kernel: iommu: PCI host {} is not wholly behind the IOMMU (its iommu-map): no device window",
                host.path
            );
        }
        // SAFETY: boot code, one hart, before anything reads it.
        unsafe { *addr_of_mut!(WINDOW_INPUTS) = Some((nodes, driven, ram)) };
    }
    // the leaf first (the database takes its frames from it), then the database over it, sharing the records with the caches' side
    *PALLOC.lock() = Some(Leaf {
        palloc: Palloc::with_ranges(&managed_ranges, links)
            .expect("room for the allocator's links"),
        records,
    });
    with_leaf(|_| ()); // (the free count's first store)
    RECORD_INDEX.store(
        alloc::boxed::Box::into_raw(alloc::boxed::Box::new(kcore::frame::RecordIndex::new(
            &managed_ranges,
            records,
        ))),
        Ordering::Release,
    );
    let mut mm = Mm {
        db: FrameDb::over(&managed_ranges, records, alloc::boxed::Box::new(KernelLeaf))
            .expect("room for the frame records"),
        mem: DirectMap,
    };
    let mut pt = PageTable::new(&mut mm).expect("a frame for the kernel root");
    // The image, section by section, with the permissions each deserves (W^X).
    map_image(&mut pt, &mut mm, s.text, Perms::RX);
    map_image(&mut pt, &mut mm, s.rodata, Perms::R);
    map_image(&mut pt, &mut mm, s.data, Perms::RW);
    // The direct map: every usable frame (the managed ones and the metadata's), never the image or the firmware's reserved ranges, so
    // the code cannot be written through an alias. MM3: the largest aligned pages that fit, 1 GiB then 2 MiB, 4 KiB only at the
    // unaligned edges; user mappings stay 4 KiB.
    for &(first, count) in &usable {
        for (pfn, level) in kcore::pagetable::plan_range(first, count as u64, 2) {
            pt.map_large(
                &mut mm,
                crate::kmem::direct_base() + pfn * PAGE_SIZE,
                pfn,
                level,
                Perms::RW,
            )
            .expect("direct map");
        }
    }
    // The device tree's own frames (not usable memory: reserved above) are mapped read-only (the interrupt controller probe reads them).
    // Only frames inside the RAM the tree describes are mapped, and a tree that overlaps the image is refused (the image is never
    // reachable through the direct map, readable or not).
    let tree = crate::dtb::dtb_blob().map_or(0..0, |b| {
        let pa = crate::dtb::DTB.load(core::sync::atomic::Ordering::Relaxed) as u64;
        pa / PAGE_SIZE..(pa + b.len() as u64).div_ceil(PAGE_SIZE)
    });
    assert!(
        tree.is_empty()
            || tree.end <= image_start / PAGE_SIZE
            || tree.start >= image_end.div_ceil(PAGE_SIZE),
        "the device tree overlaps the kernel image"
    );
    let in_ram = |pfn: u64| {
        memory
            .iter()
            .any(|&(b, s)| pfn * PAGE_SIZE >= b && (pfn + 1) * PAGE_SIZE <= b.saturating_add(s))
    };
    for pfn in tree.filter(|&p| in_ram(p)) {
        pt.map(
            &mut mm,
            crate::kmem::direct_base() + pfn * PAGE_SIZE,
            pfn,
            Perms::R,
        )
        .expect("device tree map");
    }
    // the devices the kernel drives, found in the tree: the console, the test device, the interrupt controller's pages. Each page once (the
    // console and the test device may share one, and a page may not be mapped twice).
    let mut pages: alloc::vec::Vec<u64> = crate::console::base()
        .into_iter()
        .chain(crate::finisher::base().filter(|_| !crate::RELEASE))
        .chain(crate::aia::pages())
        .chain(crate::iommu::page())
        .map(|d| d & !(PAGE_SIZE - 1))
        .collect();
    pages.sort_unstable();
    pages.dedup();
    for page in pages {
        pt.map(
            &mut mm,
            crate::kmem::direct_base() + page,
            page / PAGE_SIZE,
            Perms::RW,
        )
        .expect("device page");
    }
    let root = pt.root();
    *KASPACE.lock() = Some(AddressSpace::new(PageTable::from_root(root)));
    KERNEL_ROOT.store(root, core::sync::atomic::Ordering::Relaxed);
    // (the shared zero frame is made now, so that a count of free frames taken later has it in its baseline)
    let zero = mm.db.alloc();
    if let Some(pfn) = zero {
        mm.mem.zero_frame(pfn);
    }
    // (PL8) the DMA backstop is derived from RAM, like the others
    let backstops = kcore::limits::Backstops::for_ram(
        (memory_frames as u64).saturating_mul(PAGE_SIZE),
        kcore::kwindow::user_slots((memory_frames as u64).saturating_mul(PAGE_SIZE)) as usize,
    );
    let dma_cap = backstops.dma_total_pages;
    // (LGS2, OD341: the machine's state, one share kept for good for the paths that take no ledger lock, `machine`; the pressure input is
    // noted in the frame ledger's cell from here, as UNLIMITED until the limit is set at the end of boot)
    let machine = alloc::sync::Arc::new(kcore::machine::Machine::new(
        alloc::boxed::Box::new(KernelHarts),
        kcore::commit::BATCH,
        alloc::boxed::Box::new(KernelStore::new()),
        Some(&crate::ledger::PRESSURE),
    ));
    MACHINE.store(
        alloc::sync::Arc::into_raw(alloc::sync::Arc::clone(&machine)).cast_mut(),
        core::sync::atomic::Ordering::Release,
    );
    // (LGS3, OD342: the ledger's counters with each hart's stock, the per-job locks, one handle kept for good: `ledger`)
    let dir = alloc::sync::Arc::new(
        JobDirectory::new(crate::percpu::count(), backstops.objects as u64)
            .expect("the job directory's top array"),
    );
    JOB_DIR.store(
        alloc::sync::Arc::into_raw(alloc::sync::Arc::clone(&dir)).cast_mut(),
        core::sync::atomic::Ordering::Release,
    );
    let ledger = kcore::job::Jobs::with_parts(machine, alloc::boxed::Box::new(KernelStocks), dir);
    // (JBO1: the job heads, one share kept for good, read with no lock: `job_heads`)
    JOB_HEADS.store(
        alloc::sync::Arc::into_raw(alloc::sync::Arc::clone(ledger.heads_shared())).cast_mut(),
        core::sync::atomic::Ordering::Release,
    );
    LEDGER.store(
        alloc::boxed::Box::into_raw(alloc::boxed::Box::new(ledger)),
        core::sync::atomic::Ordering::Release,
    );
    // (the boot hart's views; the other harts' are made by `size_for` once the device tree's hart count is known)
    make_views(&SECTION_MM, 0, &mm, true);
    make_views(&PLAIN_MM, 0, &mm, false);
    *FRAMES.lock() = Some(mm);
    // the families' store and the kernel's own family (T305 B), once the ledger and the frames are there
    crate::vmofam::init(zero, dma_cap, backstops.objects);
    let token = crate::arch::aspace_token(root);
    KERNEL_ASPACE.store(token, core::sync::atomic::Ordering::SeqCst);
    // SAFETY: the new table maps everything the kernel is executing from and
    // touching: text, rodata, data/bss/stack, the direct map and the devices;
    // installing it drops the translations of the early table.
    unsafe { crate::arch::aspace_install(token) };
}

/// What `init` found, for the self-tests and `debug_stat`.
#[derive(Clone, Copy, Default)]
pub struct MemStats {
    /// Frames of RAM the device tree describes (whole frames).
    pub memory_frames: u64,
    /// Of those, the frames not reserved, not the image and not the tree: what the kernel may use.
    pub usable_frames: u64,
    /// Of those, the frames the allocator manages (usable minus the metadata's own).
    pub managed_frames: u64,
    /// Frames the frame metadata occupies.
    pub meta_frames: u64,
    /// The first frame of the lowest RAM range and the frame after the last of the highest.
    pub ram_first: u64,
    pub ram_end: u64,
    /// The kernel image's frames, first to one past the last.
    pub image_first: u64,
    pub image_end: u64,
}

/// The device windows (page-aligned `(start, end)` byte ranges) built at boot from the tree; read-only afterwards.
static mut WINDOWS: alloc::vec::Vec<(u64, u64)> = alloc::vec::Vec::new();

/// What `build_windows` builds the windows from (the parsed tree, the ranges the kernel drives, RAM and reserved memory), kept by
/// `init` until then.
#[allow(clippy::type_complexity)]
static mut WINDOW_INPUTS: Option<(
    &'static [kcore::fdt::Node],
    alloc::vec::Vec<(u64, u64)>,
    alloc::vec::Vec<(u64, u64)>,
)> = None;

/// Build the device windows (PL5, D1; IOMMU-SPEC 2.6). Only after the IOMMU denies every device (2.4 step 5, asserted): a PCI
/// window lets the holder of the root resource make a function a bus master, and that is safe only with the directory empty.
/// Boot only, once, on the boot hart.
pub fn build_windows() {
    assert!(
        crate::iommu::is_on(),
        "the device windows were built before the IOMMU denied every device (IOMMU-SPEC 2.4)"
    );
    // SAFETY: boot code, one hart, before any other hart or thread runs and before anything reads `WINDOWS`.
    unsafe {
        if let Some((nodes, driven, ram)) = (*addr_of_mut!(WINDOW_INPUTS)).take() {
            *addr_of_mut!(WINDOWS) = kcore::devwin::device_windows(nodes, &driven, &ram);
        }
    }
}

/// The device windows a physical VMO may name.
pub fn device_windows() -> &'static [(u64, u64)] {
    // SAFETY: written once by `init` at boot, before any other hart or thread runs; read-only afterwards.
    unsafe { &*addr_of!(WINDOWS) }
}

/// The usable ranges `init` gave the direct map, `(first frame, count)` (read-only after boot).
static mut USABLE: alloc::vec::Vec<(u64, usize)> = alloc::vec::Vec::new();

/// The usable ranges (read-only after boot).
pub fn usable_ranges() -> &'static [(u64, usize)] {
    // SAFETY: written once by `init` at boot, before any other hart or thread runs; read-only afterwards.
    unsafe { &*addr_of!(USABLE) }
}

static mut STATS: MemStats = MemStats {
    memory_frames: 0,
    usable_frames: 0,
    managed_frames: 0,
    meta_frames: 0,
    ram_first: 0,
    ram_end: 0,
    image_first: 0,
    image_end: 0,
};

/// What `init` found (read-only after boot).
pub fn stats() -> MemStats {
    // SAFETY: written once by `init` at boot, before any other hart or thread runs; read-only afterwards.
    unsafe { *addr_of!(STATS) }
}

/// The kernel's own address-space token, recorded once by `init` (the secondary harts load it).
pub static KERNEL_ASPACE: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// Switch back to the kernel's own page table (before a process's root is freed).
pub fn use_kernel_table() {
    let root = kernel_table().root();
    // SAFETY: the kernel's table maps everything the kernel executes from and touches;
    // installing it drops the translations of the table being left.
    unsafe { crate::arch::aspace_install(crate::arch::aspace_token(root)) };
}

/// Load the kernel's own table if the hart has something else in it (a user process's root).
pub fn use_kernel_table_if_needed() {
    if cfg!(feature = "fault-skip-kernel-satp") {
        return; // negative control: a hart keeps a dead process's page table
    }
    let want = KERNEL_ASPACE.load(core::sync::atomic::Ordering::Relaxed);
    if crate::arch::aspace_current() != want {
        // SAFETY: the kernel table maps everything the kernel runs from and touches. No flush (L18): the user entries of the space being
        // left stay cached under its ASID, which nothing runs under until its owner does (a hart flushes before it takes a newer
        // generation's ASID, and teardown's shootdown reaches every hart before the table's frames are reused).
        unsafe { crate::arch::aspace_install_noflush(want) };
    }
}

/// Flush the whole TLB.
pub fn flush_tlb() {
    crate::arch::tlb_flush_all();
}

/// Flush the translations of the pages `first..=last` (virtual addresses, 4 KiB apart) of address space `asid`, one `sfence.vma`
/// each (MM1): a resolved page fault drops only what it changed, not every other page this hart has cached.
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: va runs over page-aligned addresses of pages a fault mapped inside the user half or the kernel's own table
pub fn flush_pages(first: u64, last: u64, asid: u16) {
    let mut va = first & !0xfff;
    while va <= last {
        crate::arch::tlb_flush_page(va, asid);
        va += 4096;
    }
}

/// The kernel's top-level (upper half) page-table entries as `init` left them. Process page
/// tables copy these at creation, so the kernel must never create or free a top-level slot
/// afterwards (OD41); `kernel_half_unchanged` checks.
static mut KERNEL_HALF: [u64; 256] = [0; 256];

/// Top-level entry `256 + i` of the kernel table now (each entry read where it is: no copy of the half on the stack, KT13).
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: i < 256 slots of the root table plus 256, and the root is a frame of the direct map
fn kernel_half_entry(i: usize) -> u64 {
    let root = kernel_table().root();
    let f = frame_ops();
    kcore::pagetable::PhysMem::read_u64(&f.mm.mem, (root << 12) + (256 + i as u64) * 8)
}

/// Remember the kernel half now (called once, after the S1 memory tests, before any process).
pub fn snapshot_kernel_half() {
    for i in 0..256 {
        let e = kernel_half_entry(i);
        // SAFETY: the one call (`kmain`, after the memory tests) is before any reader: `kernel_half_unchanged` is called only on the paths that load or end a process, and
        // the first process is loaded after it. Interrupts are on and the other harts are running by then, but none of them reads `KERNEL_HALF` yet (T242), and the first reader runs after the spawn of the process's first thread, whose thread-table lock orders this store before the read (KT14). One entry at a time, through a pointer made without a reference to the array.
        unsafe {
            if let Some(slot) = (*addr_of_mut!(KERNEL_HALF)).get_mut(i) {
                *slot = e;
            }
        }
    }
}

/// Whether the kernel half is as `snapshot_kernel_half` saw it (on every process load: compared entry by entry, nothing copied, KT13).
#[inline(never)]
pub fn kernel_half_unchanged() -> bool {
    (0..256).all(|i| {
        // SAFETY: read of a static written once by `snapshot_kernel_half`, before any process (one entry, by value).
        let saved = unsafe { (*addr_of!(KERNEL_HALF)).get(i).copied() };
        saved == Some(kernel_half_entry(i))
    })
}

/// Free frames (the leaf's and the harts' caches'), plus the frames the heap holds and the frames the kernel-stack window holds (a slot made or
/// trimmed in between moves frames between them: a leak check that compares before and after must not count it as a leak, nor as frames found).
/// The free frames, the caches and the heap's frames are read under one take of `HEAP` (inside the slot lock, T303; MLK1: no frame lock), so a slab
/// refilled or emptied inline, which moves a frame between a cache and the heap under `HEAP` (T271), is never half seen.
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: a sum of frame counts, each at most the number of frames
pub fn free_frames_accounted() -> usize {
    // (the counts are read under the locks the moves between them take, but for the moves between the leaf and a hart's cache, whose mirror is
    // stored after `PALLOC` is released: a flush, a refill and a drain each open the bracket of `cache_flushes`, T271; and the sum is read until
    // two reads agree)
    let read = || {
        let before = cache_flushes();
        let (free, stacks) = crate::kstack::free_and_held();
        let sum = free + stacks;
        // (T255: and no flush of a hart's cache under way or finished meanwhile: a tight hart's safe point flushes, and a flush moves frames from
        // the cache's term to the leaf's before its mirror says so)
        let quiet = before.0 == 0 && cache_flushes() == before;
        (sum, quiet)
    };
    let mut last = read();
    for _ in 0..1000 {
        let now = read();
        if now.1 && now == last {
            return now.0;
        }
        last = now;
    }
    last.0
}

/// AVR6, test kernels only: frames held by `debug_stat` 399 (their numbers plus one, 0 for an empty place) and how many.
#[cfg(not(all(feature = "release", not(feature = "release-suite"))))]
const HELD_MAX: usize = 8192;
#[cfg(not(all(feature = "release", not(feature = "release-suite"))))]
static HELD: [AtomicU64; HELD_MAX] = [const { AtomicU64::new(0) }; HELD_MAX];
#[cfg(not(all(feature = "release", not(feature = "release-suite"))))]
static HELD_COUNT: AtomicU64 = AtomicU64::new(0);

/// `debug_stat` 399: take frames for the kernel (`frame_alloc`) until `leave` frames are free (0: until none is given) or `HELD_MAX` are held, and hold them
/// until [`release_held_frames`]. The suite's swap tests use it to make the machine run out of frames, which a user program cannot (the commit is refused first).
/// Returns the frames held. A frame of its own (KT13).
#[cfg(not(all(feature = "release", not(feature = "release-suite"))))]
#[inline(never)]
pub fn hold_frames(leave: u64) -> u64 {
    let mut n = HELD_COUNT.load(Ordering::SeqCst) as usize;
    while n < HELD_MAX {
        // (the count of free frames is read every 32 frames: it takes the heap's lock)
        if n.is_multiple_of(32) && leave != 0 && free_frames_accounted() as u64 <= leave {
            break;
        }
        let Some(pfn) = frame_alloc() else { break };
        if let Some(c) = HELD.get(n) {
            c.store(pfn.saturating_add(1), Ordering::SeqCst);
        }
        n = n.saturating_add(1);
        HELD_COUNT.store(n as u64, Ordering::SeqCst);
    }
    n as u64
}

/// `debug_stat` 400: give back every frame [`hold_frames`] holds. Returns how many.
#[cfg(not(all(feature = "release", not(feature = "release-suite"))))]
#[inline(never)]
pub fn release_held_frames() -> u64 {
    let n = HELD_COUNT.swap(0, Ordering::SeqCst) as usize;
    for c in HELD.iter().take(n) {
        let w = c.swap(0, Ordering::SeqCst);
        if let Some(pfn) = w.checked_sub(1) {
            frame_free_sole(pfn);
        }
    }
    n as u64
}
