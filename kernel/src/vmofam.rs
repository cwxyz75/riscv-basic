//! The kernel's VMO families (T305 B; KERNEL-V1-SPEC 4.3 and 6 and SCHED-SMP-SPEC 3.3 as amended 2026-11-30; OD213 (7)).
//!
//! Every family (a VMO and what `vmo_create_child` made from it) is a store of its own (`Vmos::new_family`) in a heap cell of its own, behind a
//! lock of its own (class `VMO`, the family's tag the instance; never two held). **No lock is taken to find, pin, make or queue a family** (MLK3, OD315 (4),
//! OD347): the families are in a table read under an epoch (`klock::famtab::Famtab`), a family's tag comes from the hart's own cache of free slots, a cell
//! is pinned by an atomic count and freed through the epoch, and a section's end queues a family that owes a drain, a notice, a reclaim or a swap by a
//! lock-free push with a flag in its header. The leaf lock `VMOSTORE` ([`STORE`]) is the consumers' alone: the lists of families taken off those queues
//! (the drain on the call tails, the notices, the reclaim and swap sweeps) and the frame ledger's audit. The pager need a call leaves is its thread's own
//! (`cowsync::Owed`). Counters that every section brings up to date with interrupts off (the DMA total, the frames in transit) are
//! atomics, so the frame ledger's audit (J6), which stops every other hart where it takes an interrupt (`quiesce`), reads the families' published totals and finds them exact.
//!
//! Code reaches the families through a [`Session`], `kcore::vmofam::MemAccess` for the kernel: a section is one family's lock, and asking for
//! another family ends it. After the family's lock a section enters the job ledger's gate (`kmem::ledger_gate`, LGS3: where it took `JOBS`) only to
//! charge or credit (its first reach of the ledger, kept to the section's end), and a frame operation (a frame leaving the leaf for its first holder or its last holder giving it back,
//! `kmem::SectionLeaf`) is a stretch with interrupts off, no lock (MLK1, OD315): it publishes the frames it moved as the family's before interrupts come back (T311, OD231). A page
//! fault on committed memory takes neither the gate nor a lock for its frame. A section that asks for the frame database or the ledger outright (`MemAccess::mm`, `jobs_mm`) and the kernel's own
//! (`kernel_as`, with `KASPACE` between them) are inside the gate and hold the hart's frame operations (`kmem::op_hold`) from then to the end, as every section once held `FRAME`; none of
//! them takes a lock for it, so a user copy takes the address space's lock and nothing global. A family is found by a region's
//! key (the cell's address: a fault takes no table, the region's reference to the VMO keeping the family alive) or by the tag of a VMO's id
//! (a call: the cell is looked up in the table and **pinned**, so it is not freed while the session reaches it). A section that leaves its
//! family empty takes it out of the table (its slot goes back to the pool with the next generation, and the tag wraps after the last: a later family of the slot may have it, VID2; every holder holds the VMO's uid, which tells them apart); the cell is freed through the epoch when the last pin goes, with its lock let go first.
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
use core::sync::atomic::{AtomicI64, AtomicPtr, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use kcore::aspace::{AddressSpace, FrozenImage, Hold, PagerNeed, VmoRef, VmoTotals, Vmos};
use kcore::frame::Pfn;
use kcore::ipc;
use kcore::job::{Jobs, JobsAt};
use kcore::vmofam::{MemAccess, Sec};
use kcore::Mm;
use klock::famtab::{
    idle_look, lower_and_look, note_dead, Epoch, Fam, Famtab, Hdr, Private, Queue, QUEUES,
};

type Lock<T> = klock::Spin<T, crate::lockcheck::Machine>;
type Guard<T> = klock::Guard<'static, T, crate::lockcheck::Machine>;

/// One family: its store under its own lock, what its last section published for the audit, and the header the table keeps (its tag, its pins and its
/// places on the queues: `klock::famtab`).
pub struct FamCell {
    hdr: Hdr,
    store: Lock<Option<Vmos>>,
    /// Times a hart found this family's lock taken (T305 B's acceptance: unrelated families do not contend).
    spins: AtomicU64,
    /// Times this family's lock was taken (`debug_stat` 480: the figure a fault or a spawn is judged by, as `spins` depends on the host's load).
    takes: AtomicU64,
    /// The family's frozen image (DL10, `kcore::aspace::FrozenImage`), null with none. Written under the family's lock (`publish_image`), read with
    /// **no lock** by a fault that holds the address space of a region with a view of it (`Session::frozen_image`).
    image: AtomicPtr<FrozenImage>,
    // published by every section with interrupts off, under the family's lock (`Session::end`; a frame operation's own, `frames_moved`)
    frames: AtomicU64,
    charged: AtomicU64,
    dma: AtomicU64,
    live: AtomicU64,
    /// The heap's bytes of index promised to this family's VMOs and not built (OD228), published inside the ledger's gate.
    promised: AtomicU64,
    /// The threads asleep on the fences of this family's VMOs (OMM2): the head (the first node's address, 0: empty; nodes are linked at the front, so no
    /// last is kept: the cell stays one word larger, KT13) of an intrusive list of `kcore::fence::FenceSleeper`s on the sleepers' own stacks
    /// (`klock::waitlist::WaitList`), **read and written only under the family's lock** (`Session::fence_sleepers`; an atomic only so that the cell
    /// stays `Sync`, `Relaxed`). A family with a sleeper linked is not empty (`Session::end`), so it stays in the table, where the walk's end finds it
    /// by its VMO's id.
    fence_first: AtomicUsize,
}

/// The queues a family can be on: the drain (VMOs dying in batches), the dirty notices owed to a pager (T317), the families a reclaim sweep may find a clean
/// page of a pager's VMO in (T321) and those the swap-out sweep may find a resident anonymous page in (T324).
const Q_DRAIN: usize = 0;
const Q_NOTICE: usize = 1;
const Q_RECLAIM: usize = 2;
const Q_SWAP: usize = 3;

impl Fam for FamCell {
    fn hdr(&self) -> &Hdr {
        &self.hdr
    }
}

// A family's heap beyond its VMOs' records is no more than what a VMO's record pays for it (`kcore::vmofam::FAMILY_CELL_BYTES`,
// `kcore/tests/record_bytes.rs`): the cell, as the heap's size class charges it, and its slot in the table (which keeps room for every family at up
// to twice its count: a chunk of slots is made whole).
const _: () = assert!(
    kcore::job::charged_bytes(core::mem::size_of::<[FamCell; 1]>() as u64) as usize
        + 2 * TABLE_SLOT_BYTES
        <= kcore::vmofam::FAMILY_CELL_BYTES
);
/// The bytes of one slot of the table (`klock::famtab`: a cell address, a generation and a link).
const TABLE_SLOT_BYTES: usize = 16;
/// Slots in a chunk of the table; the chunks it may have are `max_families(index_bits)` of them (KLIM3: the split of a tag is chosen at boot from the objects
/// backstop, `kcore::vmofam::index_bits_for`).
const TABLE_CHUNK: usize = 256;

/// The lock and the empty store of a family's cell. A frame of its own (KT13: the store's record and the lock round it are both on the stack here).
#[inline(never)]
fn empty_store(tag: u32) -> Lock<Option<Vmos>> {
    klock::Spin::new(klock::Class::Vmo, tag, None)
}

impl FamCell {
    fn new(tag: u32) -> FamCell {
        // (VID2: the `VMO` lock's instance is the tag, and a tag can be given again once its slot's generations wrap, so a dying cell and a new one may share an
        // instance. Nothing is keyed by it in a way that would merge them: the held stack (`klock::Held`) is per hart and a hart never holds two `VMO` locks (the
        // class is never held twice, `Class::allows_two`), `lockcheck`'s memory-take counts and `scripts/lock_census.py` are by class, and no counter or table
        // reads the instance. A lock is also never held across the cell's end: the last pin is given back after the family's lock is let go.)
        FamCell {
            // (one pin: the creator's)
            hdr: Hdr::new(tag, 1),
            store: empty_store(tag),
            spins: AtomicU64::new(0),
            takes: AtomicU64::new(0),
            image: AtomicPtr::new(core::ptr::null_mut()),
            frames: AtomicU64::new(0),
            charged: AtomicU64::new(0),
            dma: AtomicU64::new(0),
            live: AtomicU64::new(0),
            promised: AtomicU64::new(0),
            fence_first: AtomicUsize::new(0),
        }
    }

    /// The family's tag.
    fn tag(&self) -> u32 {
        self.hdr.tag()
    }

    /// What the store's frozen image is now (the caller holds the family's lock): stored only when it changed. The image does not move or change
    /// while it is there, and it goes only with its root VMO, which every region with a view of it keeps (`kcore::aspace::FrozenImage`).
    fn publish_image(&self, image: Option<&FrozenImage>) {
        let now = image.map_or(core::ptr::null_mut(), |i| core::ptr::from_ref(i).cast_mut());
        if self.image.load(Ordering::Relaxed) != now {
            self.image.store(now, Ordering::Release);
        }
    }

    /// Take the family's lock, counting a wait.
    fn lock(&'static self) -> Guard<Option<Vmos>> {
        let g = match self.store.try_lock() {
            Some(g) => g,
            None => {
                self.spins.fetch_add(1, Ordering::Relaxed);
                FAMILY_SPINS.fetch_add(1, Ordering::Relaxed);
                self.store.lock()
            }
        };
        self.takes.fetch_add(1, Ordering::Relaxed);
        // (the lock is held, so interrupts are off and the hart's path is this code's)
        watch::took(self.tag());
        g
    }
}

/// One chosen family's takes by census path (`debug_stat` 478 and 479): which code comes to a lock many programs share. Only the takes a
/// session makes (`FamCell::lock`) are counted, not a walk over every family's (`each_family`, `swap_mark_all_due`). A release kernel counts
/// nothing, and its 478 says so.
mod watch {
    #[cfg(not(all(feature = "release", not(feature = "release-suite"))))]
    mod on {
        use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

        /// The watched family's tag (`u32::MAX`: none, which no family's tag is).
        static TAG: AtomicU32 = AtomicU32::new(u32::MAX);
        /// One count for each path id (`census::path`).
        static BY_PATH: [AtomicU64; 512] = [const { AtomicU64::new(0) }; 512];

        pub fn set(tag: u32) -> bool {
            TAG.store(u32::MAX, Ordering::SeqCst);
            for c in &BY_PATH {
                c.store(0, Ordering::Relaxed);
            }
            TAG.store(tag, Ordering::SeqCst);
            true
        }

        pub fn took(tag: u32) {
            if TAG.load(Ordering::Relaxed) == tag {
                if let Some(c) = BY_PATH.get(usize::from(crate::census::path_now())) {
                    c.fetch_add(1, Ordering::Relaxed);
                }
            }
        }

        pub fn takes(path: u64) -> u64 {
            usize::try_from(path)
                .ok()
                .and_then(|p| BY_PATH.get(p))
                .map_or(u64::MAX, |c| c.load(Ordering::Relaxed))
        }
    }
    #[cfg(all(feature = "release", not(feature = "release-suite")))]
    mod on {
        pub fn set(_tag: u32) -> bool {
            false
        }
        pub fn took(_tag: u32) {}
        pub fn takes(_path: u64) -> u64 {
            u64::MAX
        }
    }
    pub use on::{set, takes, took};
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

/// What the queues' consumers hold (`VMOSTORE`): for each queue, the families taken off the stack and not yet served, in the order they were queued. The
/// consumers (the drain on the call tails, the notices, the reclaim and swap passes) take the lock to pop; **a producer takes none** (`tell_store`).
struct Store {
    private: [Private; QUEUES],
    /// Dead places counted (`DEAD_PLACES`) and taken over by the scrub, not yet found by a finished sweep.
    pending: usize,
    /// A sweep of the notice, reclaim and swap lists is under way: the cells of each still to look at.
    sweeping: bool,
    sweep: [usize; QUEUES],
}

static STORE: Lock<Option<Store>> = klock::Spin::new(klock::Class::VmoStore, 0, None);
/// The queues' producer sides: a lock-free push each (`klock::famtab::Queue`), drained by the consumers under `STORE`.
static QUEUE: [Queue; QUEUES] = [Queue::new(), Queue::new(), Queue::new(), Queue::new()];
/// The families' table (made by `init`, kept for good).
static TABLE: AtomicPtr<Famtab<crate::lockcheck::Machine>> = AtomicPtr::new(core::ptr::null_mut());
/// The zero frame every family shows (`u64::MAX`: none), set once by `init`.
static ZERO: AtomicU64 = AtomicU64::new(u64::MAX);
/// The kernel's own family (the self-tests' lazy regions in its address space), pinned for ever: its cell's address, set once by `init`.
static KERNEL: AtomicUsize = AtomicUsize::new(0);
/// Families alive (`debug_stat` 249): published and not yet gone.
static FAMILIES: AtomicU64 = AtomicU64::new(0);
/// Pager needs held by threads (`put_need`, `take_need`): the one load after every call that says none is, so a call that met no absent page takes nothing.
static NEEDS_HELD: AtomicU64 = AtomicU64::new(0);

/// **Test builds only** (VID2): the next family to take the slot `tag` names is given `tag` itself, as if its slot's generations had come all the way round
/// (a boot with `ff=vmotag:` takes at least 64 families to bring a tag round, and other harts take slots meanwhile). Call it after the family of `tag` has
/// gone, before the next family is made on this hart (the slot is in this hart's cache, which only it takes from); a family another hart made in the slot
/// meanwhile only changes which generation the slot's next family has, and every lookup compares the cell's own tag.
#[cfg(not(feature = "release"))]
pub(crate) fn bring_tag_round(tag: u32) {
    let t = table();
    if let Some(i) = t.index_of(tag) {
        t.force_generation(i, tag >> t.index_bits());
    }
}

/// The table.
fn table() -> &'static Famtab<crate::lockcheck::Machine> {
    let p = TABLE.load(Ordering::Acquire);
    // SAFETY: null before `init`, else the address of the leaked table `init` made, which is never freed.
    let t = unsafe { p.as_ref() };
    #[allow(clippy::expect_used)] // INVARIANT: `init` makes the table at boot, before any session
    t.expect("vmofam::init was not called")
}

/// The epoch the cells are read and freed under: the kernel's domain (`klock::kdomain`), a read section with interrupts off for its length.
struct KEpoch;

/// Free a family's cell (a leaked one-element box made by `make_cell`).
///
/// # Safety
/// `addr` is such a cell, dead and unpinned, out of the table, and no reader can hold it.
unsafe fn drop_cell(addr: usize) {
    // SAFETY: the caller's contract: the cell was made by `new_family` as a leaked one-element box; it is dead (out of the table: no lookup finds it), no pin is
    // left, and no region names it (a family with a region is not empty, so not dead): nothing else reaches it, and its lock is free.
    drop(unsafe { Box::from_raw(addr as *mut [FamCell; 1]) });
    CELLS.fetch_sub(1, Ordering::Relaxed);
}

impl Epoch for KEpoch {
    fn read<R>(&self, f: impl FnOnce() -> R) -> R {
        let was = crate::irq::save_and_disable();
        let r = {
            let _read = klock::kdomain::pin();
            f()
        };
        crate::irq::restore(was);
        r
    }

    fn retire(&self, addr: usize) {
        klock::kdomain::retire_raw(addr, drop_cell);
    }

    fn free_now(&self, addr: usize) {
        // SAFETY: the contract of `Epoch::free_now`: no reader can hold the cell.
        unsafe { drop_cell(addr) };
    }
}

/// The store a section of an id of no family is over (instance 0 of `VMO`, never a family's tag): always empty, every operation on it finds
/// nothing. Its tag (generation 1 of slot "0": `1 << index_bits`, see `void_tag`) is one `FamSlots` never hands out.
static VOID: Lock<Option<Vmos>> = klock::Spin::new(klock::Class::Vmo, 0, None);

/// The void's tag in a table of `index_bits` bits of slot: generation 1, no index.
const fn void_tag(index_bits: u32) -> u32 {
    1 << index_bits
}

/// The DMA backstop over every family (PL8, ODV3): one budget every family's store holds (`Vmos::share_dma_budget`), in which a build reserves its
/// pages in one atomic step, so no lock of another family is taken to know what the others hold. Set once at boot (`init`), an `Arc::into_raw`.
static DMA_BUDGET: core::sync::atomic::AtomicPtr<kcore::aspace::DmaBudget> =
    core::sync::atomic::AtomicPtr::new(core::ptr::null_mut());

/// A new reference to the machine's DMA budget (`None` before `init`).
fn dma_budget() -> Option<alloc::sync::Arc<kcore::aspace::DmaBudget>> {
    let p = DMA_BUDGET.load(Ordering::Acquire);
    if p.is_null() {
        return None;
    }
    // SAFETY: `init` stored a pointer from `Arc::into_raw` that is never freed (the budget lives for the machine's life), so it is valid, and the count
    // is raised before the new `Arc` is made from it.
    Some(unsafe {
        alloc::sync::Arc::increment_strong_count(p);
        alloc::sync::Arc::from_raw(p)
    })
}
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
fn store<'a>(
    g: &'a mut klock::Guard<'_, Option<Store>, crate::lockcheck::Machine>,
) -> &'a mut Store {
    g.as_mut().expect("vmofam::init was not called")
}

/// Make the table, the store, the void and the kernel's family (boot, one hart; `kmem::init`, which made the zero frame).
#[allow(clippy::expect_used)] // INVARIANT: boot code: a kernel that cannot hold its first family cannot run
#[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under (the store, made once)
pub fn init(zero: Option<Pfn>, dma_cap: u64, objects: usize) {
    // (the budget is made once for the kernel's life: a second `init` (a store rebuilt; boot code, one hart) sets the cap of the one there, so no budget is
    // leaked and none is left with a stale cap)
    match dma_budget() {
        Some(b) => b.set_cap(dma_cap),
        None => DMA_BUDGET.store(
            alloc::sync::Arc::into_raw(alloc::sync::Arc::new(kcore::aspace::DmaBudget::new(
                dma_cap,
            )))
            .cast_mut(),
            Ordering::Release,
        ),
    }
    ZERO.store(zero.unwrap_or(u64::MAX), Ordering::Relaxed);
    // AB3, T261 (test builds): the generations start near their ends, `ff=vmogen:..` for every family's VMO slots and `ff=vmotag:..` for
    // the families' tags, so the first reuse of a slot is the wrap of its generation (VID2: `os-ktest-2` boots with both, so the whole suite runs with places reused all the time; CNT1)
    if let Some(n) = crate::dtb::ff_value("vmogen") {
        FIRST_VMO_GEN.store(u32::try_from(n).unwrap_or(u32::MAX), Ordering::Relaxed);
    }
    // (KLIM3: the split of a tag between slot and generation follows the objects backstop, so the live ceiling of families does)
    let index_bits = kcore::vmofam::index_bits_for(objects);
    let families = kcore::vmofam::max_families(index_bits);
    let tab = Famtab::new(
        crate::percpu::count(),
        TABLE_CHUNK,
        families.div_ceil(TABLE_CHUNK),
        families,
        index_bits,
    );
    if let Some(n) = crate::dtb::ff_value("vmotag") {
        tab.set_first_generation(u32::try_from(n).unwrap_or(u32::MAX));
    }
    TABLE.store(Box::into_raw(Box::new(tab)), Ordering::Release);
    *VOID.lock() = Some(Vmos::new_family(void_tag(index_bits), 0, None));
    *STORE.lock() = Some(Store {
        private: [
            Private::new(),
            Private::new(),
            Private::new(),
            Private::new(),
        ],
        pending: 0,
        sweeping: false,
        sweep: [0; QUEUES],
    });
    let cell = new_family().expect("the kernel's own VMO family");
    KERNEL.store(cell.0 as usize, Ordering::Release); // (its pin from `new_family` is never given back)
}

/// Give the families' table a cache of free tags for every hart (`smp::size_for`, once the device tree's hart count is known): `init` ran at boot, when the
/// count was 1, and a hart with no cache takes the shared list's lock (`SLOTLIST`) for every tag it takes or gives.
pub fn size_for(harts: usize) {
    let p = TABLE.load(Ordering::Acquire);
    // SAFETY: boot, one hart, before any other hart starts (`smp::size_for`'s contract), so no other reference to the table is in use: `table()`'s
    // borrows end with each call (none is held across a call into here), and `init` made the table from a `Box` that is never freed.
    if let Some(t) = unsafe { p.as_mut() } {
        t.size_for(harts);
    }
}

/// A new family: a tag from the hart's own cache of free slots, a cell (on the heap: its address is its key), its place in the table; pinned once, for the
/// caller. `NoMemory` without room (nothing is kept). No lock is taken but the pool's own, once a batch of tags.
fn new_family() -> Result<CellPtr, Status> {
    let (slot, tag) = table().reserve().ok_or(Status::NoMemory)?;
    let zero = ZERO.load(Ordering::Relaxed);
    // (the cell, the one allocation, is made with no lock held)
    let Some(cell) = make_cell(tag, (zero != u64::MAX).then_some(zero)) else {
        table().abort(slot);
        return Err(Status::NoMemory);
    };
    table().publish(slot, cell.0 as usize);
    CELLS.fetch_add(1, Ordering::Relaxed);
    FAMILIES.fetch_add(1, Ordering::Relaxed);
    Ok(cell)
}

/// A family's cell on the heap, at the address that is its key, with its store and one pin; `None` without memory. A frame of its own: the
/// cell is built in the box, not carried through the caller's (KT13).
#[inline(never)]
fn make_cell(tag: u32, zero: Option<Pfn>) -> Option<CellPtr> {
    let mut b = kcore::fbox::FBox::try_new_with(|| FamCell::new(tag)).ok()?;
    let key = &*b as *const FamCell as u64;
    fill_store(&mut b, key, zero);
    Some(CellPtr(Box::into_raw(b.into_box()) as *const FamCell))
}

/// The family's store, made in its cell (a frame of its own: KT13).
#[inline(never)]
fn fill_store(cell: &mut FamCell, key: u64, zero: Option<Pfn>) {
    *cell.store.get_mut() = Some(Vmos::new_family(cell.tag(), key, zero));
    if let Some(v) = cell.store.get_mut().as_mut() {
        if let Some(b) = dma_budget() {
            v.share_dma_budget(b);
        }
        v.set_first_generation(FIRST_VMO_GEN.load(Ordering::Relaxed));
    }
}

/// Is the family whose section this hart has open one with a frozen image (`debug_stat` 482's question, asked at a remote fence)?
pub fn frozen_family_open() -> bool {
    let cell = CellPtr(crate::percpu::this().mem_open.load(Ordering::Relaxed) as *const FamCell);
    // SAFETY: `mem_open` names the cell of the section open on this hart, which keeps it alive (interrupts off while it is open).
    cell != CellPtr::NONE
        && !unsafe { cell.cell() }
            .image
            .load(Ordering::Relaxed)
            .is_null()
}

/// The generation every family's VMO slots start at (0, except in a test build booted with `ff=vmogen:..`, set once by `init`).
static FIRST_VMO_GEN: AtomicU32 = AtomicU32::new(0);

/// The cell of the family of `id` (by its tag), pinned; `None` if no family has that tag now. No lock: the table is read under an epoch.
fn lookup(id: u64) -> Option<CellPtr> {
    table()
        .lookup::<FamCell, _>(&KEpoch, Vmos::tag_of(id))
        .map(|a| CellPtr(a as *const FamCell))
}

/// Give a pin back; the cell goes through the epoch when it is dead and this was the last (its lock was let go before: the caller's section ended).
fn unpin(cell: CellPtr) {
    table().release::<FamCell, _>(&KEpoch, cell.0 as usize);
}

/// A pin on a family, found by the id of one of its VMOs, held for as long as this lives (OMM2: a walk's fence sleeper holds one from its join to its
/// leave, across its sleep, so the cell its node is linked in is not freed whatever becomes of the VMO). No lock: the table is read under an epoch, the
/// pin is an atomic count (MLK3). Not `Send`: given back on the thread that took it.
pub struct FamPin {
    cell: CellPtr,
    _not_send: core::marker::PhantomData<*const ()>,
}

impl FamPin {
    /// Pin the family of VMO `r`; `None` if no family has its tag now (the VMO went with its family). **No uid check**: the pin is of the family, and
    /// a caller that reads a VMO through it must compare the uid itself. After VID2's wrap the family found may be a later one that has the tag: the fence's `join` reads the walker through `Vmos::walker(VmoRef)`, which compares the uid, so a stale ref finds no walker (`Join::NoWalk`) and links nothing; a sleeper that did link keeps its family in the table until its end collects it, so its tag is not given again meanwhile.
    pub fn of(r: VmoRef) -> Option<FamPin> {
        lookup(r.id).map(|cell| FamPin {
            cell,
            _not_send: core::marker::PhantomData,
        })
    }
}

impl Drop for FamPin {
    fn drop(&mut self) {
        // (the sessions that opened this cell through the pin have ended: each borrowed it, `Session::fam_pinned`)
        unpin(self.cell);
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
    /// The charges a grow-down stack's commits made in this section (`growth_end`): not a fault's charge (KLIM4).
    growth: u32,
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
        self.growth = 0;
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
                    j.charges_on(j.here())
                        .wrapping_sub(self.charges_at)
                        .saturating_sub(u64::from(self.growth)),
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

    /// No gate (`JobsAt::counters`): a move of a charge between jobs touches no frame and no commit.
    fn counters(&mut self) -> &Jobs {
        crate::kmem::ledger()
    }

    fn growth_begin(&mut self) -> u64 {
        self.take();
        let j = crate::kmem::ledger();
        j.charges_on(j.here())
    }

    fn growth_end(&mut self, mark: u64) {
        let j = crate::kmem::ledger();
        self.growth = self.growth.saturating_add(
            u32::try_from(j.charges_on(j.here()).wrapping_sub(mark)).unwrap_or(u32::MAX),
        );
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
    /// The donation graph's hold nodes (STR14): the kernel's table, reached through a zero-sized handle.
    nodes: crate::thread::HoldNodeTable,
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
    /// A call's session: a pager need its sections found goes to the thread's record when the section ends (`need_restart` reads it there);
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
            nodes: crate::thread::HoldNodeTable,
            open: None,
            jobs: Ledger {
                gate: None,
                charges_at: 0,
                growth: 0,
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
        s.open_cell(kernel_cell(), false);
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
            // (kept if a `view_alone` began it)
            self.hold |= crate::kmem::op_hold();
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
        let id = (cell != CellPtr::NONE).then(|| u64::from(unsafe { cell.cell() }.tag()) << 32);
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
        }
        self.open = Some(Open {
            cell,
            guard,
            pinned,
        });
    }

    /// End the open section: the family's totals published (interrupts off, the family's lock held), the locks after it let go, then what the store must know
    /// (no lock: the queues pushed with their flags, the need into the thread's record, the family taken out of the table; a copy sync owed goes with the thread), then the family's lock; then a pin given
    /// back (the cell freed with it if it was the last of a dead family).
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: DMA counts are page counts far below 2^63; the published total moves by this family's change
    fn end(&mut self) {
        let Some(mut open) = self.open.take() else {
            self.end_alone();
            return;
        };
        let me = crate::percpu::this();
        if open.cell == CellPtr::NONE {
            self.end_no_family(open);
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
        cell.publish_image(vmos.frozen_record());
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
            let id = u64::from(cell.tag()) << 32;
            let noted = crate::percpu::owed(|_, o| o.note(id, owed));
            debug_assert!(noted, "room was made for the family as its section opened");
        }
        let wants = [
            vmos.has_dying() && !cell.hdr.queued(Q_DRAIN),
            vmos.has_notices() && !cell.hdr.queued(Q_NOTICE),
            vmos.has_reclaim() && !cell.hdr.queued(Q_RECLAIM),
            vmos.has_swap() && !cell.hdr.queued(Q_SWAP),
        ];
        let empty = vmos.is_empty()
            && cell.fence_first.load(Ordering::Relaxed) == 0
            && !cell.hdr.is_dead()
            && open.cell.0 as usize != KERNEL.load(Ordering::Relaxed);
        let to_slot = if self.call { need } else { None };
        if !self.call && need.is_some() {
            self.need = need;
        }
        // (the family that went is pinned by the table's removal as well, so its cell outlives its own lock's release: a pin for the session's own,
        // if it had one, and that one, each given back)
        let told = if wants.contains(&true) || empty || to_slot.is_some() {
            tell_store(open.cell, wants, empty, to_slot)
        } else {
            Told::NOTHING
        };
        drop(open.guard);
        // (OMM4: the work the section left for the memory worker, queued once the family's lock is let go: the drain of its dying VMOs, the dirty notices it
        // owes. A queue allocates nothing and is legal here, with the caller's locks held: the worker's wake is then owed to the next point with none)
        if told.drain {
            crate::deferred::queue_drain();
        }
        if told.notice {
            crate::deferred::queue_notices();
        }
        if open.pinned {
            unpin(open.cell);
        }
        if told.gone {
            unpin(open.cell);
        }
    }

    /// The end of the section of no family: its need kept (NR6: a fault or a copy in a hole of the range a REPLACE reserves runs there and posts its need, the
    /// REPLACE's end, in that store: it goes where a family's need goes, into the session's own, or the thread's record for a call), then the end of the work outside
    /// a family. A frame of its own (KT13).
    #[inline(never)]
    fn end_no_family(&mut self, mut open: Open) {
        // (the need first: a store holding one is not empty)
        let need = open.guard.as_mut().and_then(|v| v.take_need());
        debug_assert!(
            open.guard.as_ref().is_none_or(|v| v.is_empty()),
            "nothing is made in the store of no family"
        );
        if let Some(need) = need {
            if self.call {
                put_need(need);
            } else {
                self.need = Some(need);
            }
        }
        self.end_alone();
        let me = crate::percpu::this();
        me.mem_open.store(0, Ordering::Relaxed);
        me.mem_fault.store(false, Ordering::Relaxed);
        drop(open.guard);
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
        cell.dma.store(t.dma, Ordering::Release);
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

/// What [`tell_store`] did that the section's end acts on after the family's lock: the family has gone (its cell is pinned once more for the end of the
/// section, which gives that pin back after the family's lock is let go); it was put on the drain queue, or a place of a dead family was counted for the
/// drain's scrub (the memory worker's `DRAIN_WORK` is queued); it was put on the notice queue (`NOTICE_WORK`).
#[derive(Clone, Copy)]
struct Told {
    gone: bool,
    drain: bool,
    notice: bool,
}

impl Told {
    const NOTHING: Told = Told {
        gone: false,
        drain: false,
        notice: false,
    };
}

/// What a section's end tells the rest of the system, with **no lock**: the queues the family is to be put on (a lock-free push, once: its flag), the
/// pager need for the thread's own slot, and whether the family has gone (it is taken out of the table; its tag names no family until the slot is used again). A frame of
/// its own (KT13).
///
/// A family that is still on a queue when it goes stays alive there (the queue's place is a pin), and the consumer that pops it opens its section
/// (the store is in the cell until the cell is freed) and gives the pin back.
#[inline(never)]
fn tell_store(at: CellPtr, wants: [bool; QUEUES], empty: bool, to_slot: Option<PagerNeed>) -> Told {
    // SAFETY: the caller's open section's cell: pinned, or kept by a live region, or the kernel's.
    let cell = unsafe { at.cell() };
    let mut told = Told::NOTHING;
    for (q, &want) in wants.iter().enumerate() {
        // (the hint raised after the push, the consumer's lowering and look again: a push is never left with the hint down, `famtab::lower_and_look`)
        if want {
            if let Some(queue) = QUEUE.get(q) {
                if queue.push_hinted(cell, q, hint(q)) {
                    told.drain |= q == Q_DRAIN;
                    told.notice |= q == Q_NOTICE;
                }
            }
        }
    }
    if let Some(n) = to_slot {
        // (a call's session ends in the thread that made the call: the need is that thread's)
        put_need(n);
    }
    if empty {
        // the family has gone: its tag names no family until its slot is made again, perhaps with the same tag after the generations wrap (VID2, CNT1)
        table().remove_family(cell);
        FAMILIES.fetch_sub(1, Ordering::Relaxed);
        let places = (Q_NOTICE..=Q_SWAP).filter(|&q| cell.hdr.queued(q)).count();
        if places != 0 {
            // (its places on the queues are given back by the next drain steps: counted, then the drain's hint raised and its work queued)
            note_dead(&DEAD_PLACES, places, hint(Q_DRAIN));
            told.drain = true;
        }
        told.gone = true;
    }
    told
}

/// The notice queue's hint (OMM4: the queue's own, for its consumer's lower-and-look; nothing else reads it: the memory worker's `NOTICE_WORK` is the signal).
static NOTICE_HINT: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// The kernel's one cell: where a hint that a queue holds a family is kept (`kcore::aspace::DRAIN_PENDING` and the others).
fn hint(q: usize) -> &'static core::sync::atomic::AtomicBool {
    match q {
        Q_DRAIN => &kcore::aspace::DRAIN_PENDING,
        Q_NOTICE => &NOTICE_HINT,
        Q_RECLAIM => &kcore::reclaim::RECLAIM_PENDING,
        _ => &kcore::swap::SWAP_PENDING,
    }
}

/// The kernel's own family's cell.
fn kernel_cell() -> CellPtr {
    CellPtr(KERNEL.load(Ordering::Acquire) as *const FamCell)
}

/// The next family of queue `q` (`VMOSTORE`: the consumers take it alone to serve one at a time), its queue pin handed to the caller; `None` with the
/// queue's hint lowered when none is queued. A hint is lowered and the queue looked at again, so a family pushed meanwhile is not left with the hint down.
fn pop_queue(q: usize, st: &mut Store) -> Option<CellPtr> {
    if let Some(c) = pop_one(q, st) {
        return Some(c);
    }
    if let Some(queue) = QUEUE.get(q) {
        lower_and_look(hint(q), queue);
    }
    None
}

/// The places of families that went while on the notice, reclaim or swap queue (their cells are dead and wait there): counted by `tell_store`, taken over by the
/// next drain step's scrub.
/// A scrub has work the call tails did not do (a deferred count, a sweep under way): the idle loop finishes it (`scrub_idle`).
static SCRUB_DUE: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// Is a scrub of the dead places waiting for an idle hart?
pub fn scrub_due() -> bool {
    SCRUB_DUE.load(Ordering::Acquire)
}

/// An idle hart's scrub: a unit of the drain ([`drain_unit`]) whose sweep goes ahead whatever the count of dead places. True when more is left.
pub fn scrub_idle() -> bool {
    drain_unit(true, false) == DrainUnit::Ran
}

static DEAD_PLACES: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
/// The most cells one drain step's scrub looks at: the work under `VMOSTORE` with interrupts off is bounded; a sweep goes on over the next steps (the hint stays up).
const SCRUB_BUDGET: usize = 128;
/// Lists up to this long (all three together) are swept as soon as a place is dead; longer ones when the dead places counted are at least an eighth of them,
/// so a sweep, which looks at every cell once, costs at most eight cells per dead place (amortised: not quadratic under create and close churn) and at most
/// an eighth of a long list's cells are dead ones waiting. (A sweep that does come, a pass under memory pressure, pops them first.)
const SCRUB_SMALL: usize = 64;

/// Look at up to `SCRUB_BUDGET` cells of the lists under sweep (a frame of its own: KT13).
#[inline(never)]
fn sweep_lists(st: &mut Store) {
    let mut budget = SCRUB_BUDGET;
    for q in Q_NOTICE..=Q_SWAP {
        let (Some(private), Some(left)) = (st.private.get_mut(q), st.sweep.get_mut(q)) else {
            continue;
        };
        // (a pass that popped cells meanwhile left fewer than the sweep counted)
        *left = (*left).min(private.len());
        while budget > 0 && *left > 0 {
            // SAFETY: as above.
            let n = unsafe {
                private.rotate_dead::<FamCell>(q, budget.min(*left), |a| {
                    unpin(CellPtr(a as *const FamCell));
                })
            };
            if n == 0 {
                *left = 0;
                break;
            }
            budget = budget.saturating_sub(n);
            *left = left.saturating_sub(n);
        }
    }
}

/// One step of the scrub of the dead places (`VMOSTORE` held), `d` new places taken over: gives back the places dead families hold on the notice, reclaim and swap
/// queues. Each list is taken whole, then up to `SCRUB_BUDGET` cells are looked at (`Private::rotate_dead`): a dead one is taken out and its pin goes (the cell
/// is freed through the epoch when it was the last), a live one goes to the back with its flag as it was, so one that dies right after still finds itself queued
/// and counts. Returns whether the sweep is not done.
fn scrub_step(st: &mut Store, d: usize, force: bool) -> bool {
    st.pending = st.pending.saturating_add(d);
    if st.pending == 0 && !st.sweeping {
        SCRUB_DUE.store(false, Ordering::Release);
        return false;
    }
    let mut total = 0usize;
    for q in Q_NOTICE..=Q_SWAP {
        let (Some(queue), Some(private)) = (QUEUE.get(q), st.private.get_mut(q)) else {
            continue;
        };
        // SAFETY: only `tell_store` pushes, each cell as queue `q` of a `FamCell`.
        unsafe { private.take_all::<FamCell>(queue, q) };
        total = total.saturating_add(private.len());
    }
    if !st.sweeping {
        if !force && total > SCRUB_SMALL && st.pending.saturating_mul(8) < total {
            // (deferred: the idle loop's sweep comes, `scrub_idle`, whatever the count)
            SCRUB_DUE.store(true, Ordering::Release);
            return false;
        }
        st.sweeping = true;
        // (the places counted from here on are the next sweep's: a family that dies after the sweep passed its cell is not forgotten)
        st.pending = 0;
        for q in Q_NOTICE..=Q_SWAP {
            let n = st.private.get(q).map_or(0, Private::len);
            if let Some(w) = st.sweep.get_mut(q) {
                *w = n;
            }
        }
    }
    sweep_lists(st);
    if st.sweep.iter().all(|&n| n == 0) {
        st.sweeping = false;
        SCRUB_DUE.store(st.pending != 0, Ordering::Release);
        return false;
    }
    SCRUB_DUE.store(true, Ordering::Release);
    true
}

/// The next family of queue `q`, with no hint touched (`pop_queue`, `drain_unit`).
fn pop_one(q: usize, st: &mut Store) -> Option<CellPtr> {
    // SAFETY: only `tell_store` pushes, each cell as queue `q` of a `FamCell`.
    let a = unsafe { st.private.get_mut(q)?.pop::<FamCell>(QUEUE.get(q)?, q) }?;
    Some(CellPtr(a as *const FamCell))
}

impl Drop for Session {
    fn drop(&mut self) {
        self.end();
    }
}

/// The next VMO uid (CNT1, OD415): never 0, never reused. A hart takes a block of `kcore::vmofam::UID_BLOCK` from this counter at a time.
static VMO_UIDS: AtomicU64 = AtomicU64::new(1);

impl Session {
    /// Does the open section's family hold a VMO `r.id` whose uid is `r.uid` (CNT1)? The void holds none.
    fn holds(&self, r: VmoRef) -> bool {
        self.open
            .as_ref()
            .and_then(|o| o.guard.as_ref())
            .is_some_and(|v| v.uid(r.id) == Some(r.uid))
    }
}

impl MemAccess<DirectMap> for Session {
    fn now_ns(&self) -> u64 {
        crate::timer::now_ns()
    }
    fn hold_nodes(&mut self) -> &mut dyn kcore::hold::HoldNodes {
        &mut self.nodes
    }

    fn fam_keyed(&mut self, r: VmoRef, key: u64) -> Sec<'_, DirectMap> {
        let id = r.id;
        let same = self.open.as_ref().is_some_and(|o| {
            if key != 0 {
                o.cell.0 as u64 == key
            } else {
                o.cell != CellPtr::NONE
                    // SAFETY: the open section's cell is alive (see `end`).
                    && {
                        // SAFETY: the open section's cell is alive (see `end`).
                        let c = unsafe { o.cell.cell() };
                        // (VID2: a dead cell's tag may name a later family now, so a section held open on a dead cell is not that family's)
                        c.tag() == Vmos::tag_of(id) && !c.hdr.is_dead()
                    }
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
        // (CNT1: the id names this VMO only if the uid is the one it was made with; a slot reused by another VMO, or a VMO gone, answers as the void does.
        // The same open section is checked too: a call that held the family open across a release and a new VMO in its slot sees the new one's uid)
        if !self.open.as_ref().is_some_and(|o| o.cell == CellPtr::NONE) && !self.holds(r) {
            self.end();
            self.open_cell(CellPtr::NONE, false);
        }
        self.sec()
    }

    fn family_of(&mut self, r: VmoRef) -> Sec<'_, DirectMap> {
        // (no uid check: the id is a family's tag, a thread's, or a VMO's being built, `MemAccess::family_of`)
        let same = self.open.as_ref().is_some_and(|o| {
            o.cell != CellPtr::NONE
                // SAFETY: the open section's cell is alive (see `end`).
                && {
                    // SAFETY: the open section's cell is alive (see `end`).
                    let c = unsafe { o.cell.cell() };
                    // (VID2: as in `fam_keyed`, a dead cell's tag may name a later family)
                    c.tag() == Vmos::tag_of(r.id) && !c.hdr.is_dead()
                }
        });
        if !same {
            self.end();
            match lookup(r.id) {
                Some(c) => self.open_cell(c, true),
                None => self.open_cell(CellPtr::NONE, false),
            }
        }
        self.sec()
    }

    fn uids(&mut self, n: u64) -> Result<u64, Status> {
        crate::percpu::take_uids(&VMO_UIDS, n)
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

    fn frozen_image(&mut self, key: u64) -> Option<&[Pfn]> {
        let cell = CellPtr(key as usize as *const FamCell);
        if cell == CellPtr::NONE {
            return None;
        }
        // SAFETY: a region's key names its family's cell, and the caller holds the region's address space: the region's reference on its VMO
        // keeps the family alive.
        let cell = unsafe { cell.cell() };
        // SAFETY: null, or the store's image (`publish_image`), which is not changed and stays while its root VMO does; the caller's region has a
        // view of it, so holds a reference on that VMO or on a child of it (`kcore::aspace::FrozenImage`). The borrow is the session's, which the
        // fault ends before it lets the address space go.
        let image = unsafe { cell.image.load(Ordering::Acquire).as_ref() }?;
        Some(image.frames())
    }

    /// Interrupts off and the hart's view claimed, no gate: what an open family's section holds. Given back by `drop_tail`, as the rest.
    fn view_alone(&mut self) -> &mut Mm<DirectMap> {
        if self.claimed.is_none() {
            self.hold = crate::kmem::op_hold();
            self.claim();
        }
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
        self.pop_section(Q_NOTICE)
    }

    fn reclaimable(&mut self) -> Option<Sec<'_, DirectMap>> {
        self.pop_section(Q_RECLAIM)
    }

    fn swappable(&mut self) -> Option<Sec<'_, DirectMap>> {
        self.pop_section(Q_SWAP)
    }
}

impl Session {
    /// The section of the family `pin` holds (OMM2): opened on the pinned cell, with no pin of the session's own (the borrow keeps the pin alive while
    /// the section is open). The same section goes on if it is that family's already.
    pub fn fam_pinned(&mut self, pin: &FamPin) -> Sec<'_, DirectMap> {
        if !self.open.as_ref().is_some_and(|o| o.cell == pin.cell) {
            self.end();
            self.open_cell(pin.cell, false);
        }
        self.sec()
    }

    /// The open section's family's store and its list of fence sleepers (OMM2), for `f` (the void's is an empty list, put back empty). The list is over a
    /// copy of the head in the cell, stored back when `f` returns, all in this hold of the family's lock.
    #[allow(clippy::expect_used)] // INVARIANT: the caller opened a section (`fam`, `fam_pinned`): a store is open
    pub fn fence_sleepers<R>(
        &mut self,
        f: impl FnOnce(&mut Vmos, &mut klock::waitlist::WaitList<'_, kcore::fence::FenceSleeper>) -> R,
    ) -> R {
        let open = self.open.as_mut().expect("an open section");
        let cell = (open.cell != CellPtr::NONE).then(|| {
            // SAFETY: the open section's cell: pinned, or kept by a live region, or the kernel's (see `end`).
            unsafe { open.cell.cell() }
        });
        let vmos = open.guard.as_mut().expect("a family's store");
        // (the list links at the front only, `WaitList::link_front`: its last word is not kept, and what the list writes there is dropped)
        let mut head = kcore::pager::WaitHead {
            first: cell.map_or(0, |c| c.fence_first.load(Ordering::Relaxed)),
            last: 0,
        };
        let r = {
            // SAFETY: the head is this family's list of fence sleepers (a copy of the cell's words, written back below), and the family's lock is held
            // (the open section's guard) for as long as the list lives; no other list is made over these words while it is held. Every node linked
            // through it is a `FenceSleeper` on the stack of a thread in `user::fence::wait_free`, which never lets its frame go while the node may be
            // linked: it unlinks it under this lock, or sees it unlinked by an end (`is_woken`, `Acquire` after the end's `Release`, its last touch) first.
            let mut l = unsafe { klock::waitlist::WaitList::new(&mut head) };
            f(vmos, &mut l)
        };
        match cell {
            Some(c) => c.fence_first.store(head.first, Ordering::Relaxed),
            // (nothing is linked in the void: a join there finds no walker, an end nothing to collect)
            None => debug_assert!(head.is_empty(), "a fence sleeper linked in the void"),
        }
        r
    }

    /// The section of the next family of queue `q` (`notices`, `reclaimable`, `swappable`): the consumers' take of `VMOSTORE` is the pop alone, and the
    /// family's section is opened after it is let go. The pop hands over the queue's pin, which the section gives back at its end; a family still due when
    /// its section ends is queued again (at the back: the sweep goes round them).
    fn pop_section(&mut self, q: usize) -> Option<Sec<'_, DirectMap>> {
        self.end();
        let next = {
            let mut g = STORE.lock();
            pop_queue(q, store(&mut g))
        };
        let c = next?;
        self.open_cell(c, true);
        Some(self.sec())
    }
}

/// Families popped off the drains list by a unit of the drain ([`drain_unit`]) whose step is under way: the kind's `inflight` (ODV1 1.4). Raised under the store's
/// lock at the pop and lowered after the section's end (which puts the family back on the list if it has more), so a unit that finds the list empty and this
/// zero knows that no VMO is dying anywhere.
static DRAINS_IN_FLIGHT: AtomicU64 = AtomicU64::new(0);

/// What one unit of the drain found.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DrainUnit {
    /// A family's step ran (or the scrub of the dead places did, or a family was pushed meanwhile): there may be more.
    Ran,
    /// The list is empty and units are running on other harts (`inflight > 0`): their families come back on the list at their ends if they have more.
    Busy,
    /// Nothing is dying anywhere and nothing is in flight.
    Empty,
}

/// Units of the drain begun (a family popped and stepped), for the suite (`debug_stat` 377, OMM4).
static DRAIN_UNITS: AtomicU64 = AtomicU64::new(0);

/// One **unit** of the drain (OMM4, ODV1 1.4: the plan's one helpable work): pop one dying family under one short hold of `VMOSTORE` (the pop is the claim),
/// then give back up to `RANGE_STEP` pages of its dying VMOs (`Vmos::drain_dying`) in its section, **with interrupts off and no switch point** from the pop to
/// the end (so a unit is never preempted: a helper never waits for a preempted worker, and the worker never for a helper); the section's end puts the family
/// back on the list if it has more. With the list empty, the scrub of the dead places takes a step (`force`: an idle hart's, which is not deferred). Run by
/// the memory worker (`deferred::DRAIN_WORK`), by a call refused for room ([`help_drain`]) and by an idle hart's scrub (`scrub_idle`). A unit's end is a
/// completion of the memory kind when it leaves no unit in flight (a helper sleeping for the units of other harts wakes).
pub fn drain_unit(force: bool, worker: bool) -> DrainUnit {
    let was = crate::irq::save_and_disable();
    let r = drain_unit_off(force, worker);
    crate::irq::restore(was);
    r
}

/// [`drain_unit`] with interrupts off (`worker`: the memory worker's own run, which goes on to the end of the list itself). A frame of its own (KT13).
#[inline(never)]
fn drain_unit_off(force: bool, worker: bool) -> DrainUnit {
    let next = {
        let mut g = STORE.lock();
        let st = store(&mut g);
        match pop_one(Q_DRAIN, st) {
            Some(c) => {
                DRAINS_IN_FLIGHT.fetch_add(1, Ordering::AcqRel);
                Some(c)
            }
            None => {
                // (a step under way on another hart puts its family back on the queue at its end if it has more, and only then leaves the count)
                if DRAINS_IN_FLIGHT.load(Ordering::Acquire) != 0 {
                    return DrainUnit::Busy;
                }
                // (the hint lowered, then the drain queue and the count of dead places looked at: a push or a death meanwhile raises it again, or is seen
                // here, `famtab::idle_look`. The families that went while they were on a queue give their places back: a sweep that never comes, with no
                // memory pressure, must not keep their cells)
                let Some(drain_queue) = QUEUE.get(Q_DRAIN) else {
                    return DrainUnit::Empty;
                };
                let d = idle_look(&kcore::aspace::DRAIN_PENDING, drain_queue, &DEAD_PLACES);
                DEAD_PLACES.fetch_sub(d, Ordering::SeqCst);
                let more = scrub_step(st, d, force);
                if more {
                    let _ = kcore::aspace::DRAIN_PENDING.swap(true, Ordering::SeqCst);
                }
                if more || !drain_queue.is_empty() {
                    return DrainUnit::Ran;
                }
                None
            }
        }
    };
    let Some(c) = next else {
        return DrainUnit::Empty;
    };
    DRAIN_UNITS.fetch_add(1, Ordering::Relaxed);
    let done0 = kcore::aspace::DRAINS_DONE.load(Ordering::SeqCst);
    {
        let mut s = Session::local();
        s.open_cell(c, true);
        let f = s.sec();
        let _ = f.vmos.drain_dying(f.mm, f.jobs, kcore::aspace::RANGE_STEP);
    } // (the section's end puts the family back on the list if it has more, and queues the drain's work again)
    let finished = kcore::aspace::DRAINS_DONE.load(Ordering::SeqCst) != done0;
    let last = DRAINS_IN_FLIGHT.fetch_sub(1, Ordering::AcqRel) == 1;
    if last && !worker {
        // (the last unit in flight, a helper's or an idle hart's: the worker takes one more look, which lowers the hint when nothing is left, so a helper that stopped
        // at its goal, or a worker that found the list empty while this unit ran, leaves no hint up with nothing behind it. The worker's own run goes on to the
        // end of the list itself)
        crate::deferred::queue_drain();
    }
    if last || finished {
        // (the helpers asleep for the units of other harts wake: none is left in flight, or a dying VMO is done and a goal may be met)
        crate::deferred::MEMORY.note_completion();
    }
    DrainUnit::Ran
}

/// The units the drain has begun (`debug_stat` 377).
pub fn drain_units() -> u64 {
    DRAIN_UNITS.load(Ordering::Relaxed)
}

/// A call (or a page fault) refused for want of room (QUOTA or NO_MEMORY) while a drain is pending **helps it** (OMM4, amendment (e) exception 2, ODV1 1.4's
/// contract): its goal is the count of dying VMOs queued so far (`kcore::aspace::DRAINS_QUEUED`); it runs units itself, a point between two (`calls::slice_point`:
/// a preemption point, on a page fault's path a switch point, X7), while the list is not empty; with the list empty and units in flight on other harts (each
/// with interrupts off, so short), it sleeps on the memory kind's completion until none is or a dying VMO is done; it stops when as many dying VMOs have been
/// drained as were queued at its refusal (`DRAINS_DONE`: the ones queued after it are not its to wait for), when nothing is dying, or when `stop` says so (the
/// caller was killed). No refusal and no spin. Its takes (`VMOSTORE`'s pops) are counted on the memory worker's census path. Whether it did anything (the
/// call or the fault is then tried again once). Call with no lock held, interrupts on or off.
pub fn help_drain(stop: fn() -> bool) -> bool {
    use kcore::aspace::{DRAINS_DONE, DRAINS_QUEUED, DRAIN_PENDING};
    if cfg!(feature = "fault-omm4-no-help") || !DRAIN_PENDING.load(Ordering::Acquire) {
        return false;
    }
    let goal = DRAINS_QUEUED.load(Ordering::SeqCst);
    let was = crate::census::enter_off(crate::census::path::MEMORY_WORKER);
    let mut helped = false;
    while DRAINS_DONE.load(Ordering::SeqCst) < goal && !stop() {
        match drain_unit(false, false) {
            DrainUnit::Ran => {
                helped = true;
                crate::user::slice_point();
            }
            DrainUnit::Busy => {
                helped = true;
                // (the completion count read before the look at `inflight`: a unit that ends after the look moves it, and the wait returns at once)
                let seen = crate::deferred::MEMORY.completions();
                if DRAINS_IN_FLIGHT.load(Ordering::Acquire) != 0 {
                    crate::deferred::MEMORY.wait_completion_until(seen, u64::MAX);
                }
            }
            DrainUnit::Empty => break,
        }
    }
    crate::census::set_path_off(was);
    helped
}

/// Drain until nothing is dying anywhere (the kernel's own tests: the leak checks at the end of the run, which wait for every page to come back). Units run
/// here, with a preemption point between two; on the census path of the memory worker.
pub fn drain_all_now() {
    let was = crate::census::enter_off(crate::census::path::MEMORY_WORKER);
    loop {
        match drain_unit(false, false) {
            DrainUnit::Ran => crate::irq::window(),
            DrainUnit::Busy => {
                let seen = crate::deferred::MEMORY.completions();
                if DRAINS_IN_FLIGHT.load(Ordering::Acquire) != 0 {
                    crate::deferred::MEMORY.wait_completion_until(seen, u64::MAX);
                }
            }
            DrainUnit::Empty => break,
        }
    }
    crate::census::set_path_off(was);
}

/// Take the pager need the calling thread's call left (another thread's is never taken: it is that thread's to wait for). The need is in the thread's own
/// record (`cowsync::Owed`, MLK3): no lock and no table.
pub fn take_need() -> Option<PagerNeed> {
    let n = crate::percpu::owed(|_, o| o.take_need());
    if n.is_some() {
        NEEDS_HELD.fetch_sub(1, Ordering::AcqRel);
    }
    n
}

/// Put the calling thread's need in its record (the call waits for the page: the trap's `need_restart` reads it).
pub fn put_need(need: PagerNeed) {
    if !crate::percpu::owed(|_, o| o.put_need(need)) {
        NEEDS_HELD.fetch_add(1, Ordering::AcqRel);
    }
}

/// A thread that ends (`thread::exit`) with a need it never took: the count of needs held goes down with it.
pub fn need_dropped() {
    NEEDS_HELD.fetch_sub(1, Ordering::AcqRel);
}

/// Does the calling thread hold a pager need? Its own record only (NR1: a section's refusal that is the page it copied from, not a stale table).
pub fn need_pending_mine() -> bool {
    crate::percpu::owed(|_, o| o.has_need())
}

/// Does any thread hold a pager need? One load, after every call (a thread's own take decides whether it is its own).
pub fn need_pending() -> bool {
    NEEDS_HELD.load(Ordering::Acquire) != 0
}

/// Sum what every family published, with every other hart stopped (the audit), no pin and no read section.
fn sum() -> VmoTotals {
    let mut t = VmoTotals::default();
    // SAFETY: the frame ledger's audit stopped every other hart (`quiesce`): no family is made or goes meanwhile.
    unsafe {
        table().each_still::<FamCell>(|cell| {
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
        });
    }
    t
}

/// The frame ledger's audit (J6): `f` runs with `VMOSTORE` held (no consumer pops a family meanwhile), takes the locks after it that it needs
/// (the ledger's gate shut, `KPT`, `FRAME`), and calls the reader it is given **with `FRAME` held and every other hart stopped** (`quiesce`, so no family is made
/// or freed meanwhile): what every family published, summed, and the frames in transit between two families. Every section publishes with interrupts off, so none is
/// half-published while the reader runs.
pub fn audit<R>(f: impl FnOnce(&dyn Fn() -> (VmoTotals, i64)) -> R) -> R {
    let _g = STORE.lock();
    f(&|| (sum(), TRANSIT.load(Ordering::Acquire)))
}

/// VMOs alive, over every family, as last published (`debug_stat` 204, the leak checks of the tests). No lock: each family pinned in turn.
pub fn vmo_count() -> u64 {
    let mut n = 0u64;
    table().each::<FamCell, _>(&KEpoch, |a| {
        // SAFETY: pinned by `each`.
        n = n.saturating_add(
            unsafe { CellPtr(a as *const FamCell).cell() }
                .live
                .load(Ordering::Acquire),
        );
    });
    n
}

/// Families alive.
pub fn family_count() -> usize {
    FAMILIES.load(Ordering::Relaxed) as usize
}

/// Family cells on the heap (`debug_stat` 250).
pub fn cell_count() -> u64 {
    CELLS.load(Ordering::Relaxed)
}

/// Waits for a family's lock since boot, over every family (`debug_stat` 247).
pub fn family_spins() -> u64 {
    FAMILY_SPINS.load(Ordering::Relaxed)
}

/// Waits for the lock of the family of VMO `r` since it was made (`None`: no family has its tag). A statistic: no uid check.
pub fn spins_of(r: VmoRef) -> Option<u64> {
    let c = lookup(r.id)?;
    // SAFETY: pinned by `lookup`.
    let n = unsafe { c.cell() }.spins.load(Ordering::Relaxed);
    unpin(c);
    Some(n)
}

/// The takes of the lock of the family of VMO `r` since it was made (`debug_stat` 480; `None`: no family has its tag). A statistic: no uid check.
pub fn takes_of(r: VmoRef) -> Option<u64> {
    let c = lookup(r.id)?;
    // SAFETY: pinned by `lookup`.
    let n = unsafe { c.cell() }.takes.load(Ordering::Relaxed);
    unpin(c);
    Some(n)
}

/// Count, from now and by path, the takes of the lock of the family of VMO `r` (`debug_stat` 478; one family at a time). `false`: no family has its tag.
pub fn watch_family(r: VmoRef) -> bool {
    let Some(c) = lookup(r.id) else {
        return false;
    };
    // SAFETY: pinned by `lookup`.
    let on = watch::set(unsafe { c.cell() }.tag());
    unpin(c);
    on
}

/// The takes of the watched family on path `path` (`debug_stat` 479; all ones past the last path).
pub fn watched_takes(path: u64) -> u64 {
    watch::takes(path)
}

/// For each family in turn, under its lock alone (no entry of the ledger's gate, no `FRAME`): `f` of its store (a debug count; a family made or gone meanwhile may
/// be missed or seen once, never twice).
pub fn each_family(mut f: impl FnMut(&Vmos)) {
    table().each::<FamCell, _>(&KEpoch, |a| {
        // SAFETY: pinned by `each`. (the lock itself, not `FamCell::lock`: a debug walk is not a wait the acceptance test counts)
        let g = unsafe { CellPtr(a as *const FamCell).cell() }.store.lock();
        if let Some(v) = g.as_ref() {
            f(v);
        }
    });
}

/// A swap area was attached (T324): every family's resident anonymous pages are candidates of the swap-out sweep now, so each family is marked due and put
/// on the swap queue (a family made or gone meanwhile may be missed or seen once: a family made later marks itself when it makes a frame). One family's lock at
/// a time, no entry of the ledger's gate, no `FRAME`.
pub fn swap_mark_all_due() {
    table().each::<FamCell, _>(&KEpoch, |a| {
        let c = CellPtr(a as *const FamCell);
        // SAFETY: pinned by `each`.
        let cell = unsafe { c.cell() };
        let mut g = cell.store.lock();
        if let Some(v) = g.as_mut() {
            v.mark_swap_due();
            if v.has_swap() && !cell.hdr.queued(Q_SWAP) {
                // (the family is not empty, so it is not retired by this, and it is put on no queue of the memory worker's)
                let _ = tell_store(c, [false, false, false, true], false, None);
            }
        }
    });
}

/// `vmo_with_bytes`'s writes, 256 KiB at a time. A frame of its own (KT13).
#[inline(never)]
fn write_in_pieces(
    k: &mut Sec<'_, DirectMap>,
    id: VmoRef,
    bytes: &[u8],
) -> Result<(), kcore::aspace::VmoError> {
    let mut at = 0u64;
    for piece in bytes.chunks(256 << 10) {
        k.vmos.write(k.mm, k.jobs, id.id, at, piece)?;
        at = at.saturating_add(piece.len() as u64);
    }
    Ok(())
}

/// A new VMO of a family of its own holding `bytes`, charged to `job` whole (the kernel's images and tables it hands to programs). QUOTA: the
/// job is at a limit; NO_MEMORY: no memory. A frame of its own (KT13).
#[inline(never)]
pub fn vmo_with_bytes(bytes: &[u8], job: kcore::job::JobId) -> Result<VmoRef, Status> {
    let status = |e: kcore::aspace::VmoError| match e {
        kcore::aspace::VmoError::Quota => Status::Quota,
        _ => Status::NoMemory,
    };
    let mut mem = Session::call();
    let uid = mem.uids(1)?;
    let mut k = mem.fresh()?;
    k.vmos.reserve_one()?; // (KT9: the slot's room before anything changes)
    let pages = (bytes.len() as u64).div_ceil(4096).max(1);
    // (STR18, U2: the content size of a VMO the kernel makes is the length of its bytes: the boot image's is the image's length)
    let id = k
        .vmos
        .create_born(
            k.jobs,
            (pages, bytes.len() as u64, crate::timer::now_ns()),
            (job, false),
            uid,
        )
        .map_err(status)?;
    // (in pieces of 256 KiB: a write lists the pages it makes, one entry a page, and the boot image of a debug build is over 4096 pages, a run past the
    // stated order (OD227 point 7); the VMO is reachable by nobody yet)
    if let Err(e) = write_in_pieces(&mut k, id, bytes) {
        let _ = k.vmos.release(k.mm, k.jobs, id.id);
        return Err(status(e));
    }
    Ok(id)
}

/// Seal VMO `id`, which the kernel has just made and filled and no handle names yet, against every change for the rest of its life: what a loader
/// that maps it instead of copying it stands on (DL4). It becomes its family's frozen image (DL10): a fault on it takes no family lock.
#[inline(never)]
pub fn seal_for_good(id: VmoRef) -> Result<(), Status> {
    use abi::vmo_seals::{GROW, SEAL, SHRINK, WRITE};
    let mut mem = Session::call();
    let f = mem.fam(id);
    f.vmos
        .seal(id.id, SEAL | WRITE | SHRINK | GROW)
        .map_err(|_| Status::BadState)?;
    // (DL10: the bytes are fixed now, and every program maps them: their faults take no family lock)
    match f.vmos.freeze_image(f.mm, id.id) {
        Ok(()) => Ok(()),
        Err(kcore::aspace::VmoError::NoMemory) => Err(Status::NoMemory),
        Err(_) => Err(Status::BadState),
    }
}

/// Let a reference on VMO `id` go (an object's, when its last handle went; a VMO made for a call that failed after). A frame of its own (KT13).
#[inline(never)]
pub fn release_vmo(id: VmoRef) {
    let mut mem = Session::call();
    let f = mem.fam(id);
    let _ = f.vmos.release(f.mm, f.jobs, id.id);
}

/// Let the reference of a VMO or File object with `flags` (`ipc::vmo_obj`, `ipc::file_obj`: disjoint bits) go, **in the section that ends what the object counted** (STR7, STR20): a File's share of the file's `outside`,
/// `exec_out` and `write_out` falls before the call that closed it returns, and the maker's object (SERVER) leaves the file without one. A frame of its own (KT13).
#[inline(never)]
pub fn release_vmo_object(id: VmoRef, flags: u8, obj: Option<kcore::object::ObjId>) {
    let mut mem = Session::call();
    let f = mem.fam(id);
    if flags & ipc::vmo_obj::SERVER != 0 {
        f.vmos.file_unclaim(id.id, obj);
    }
    if flags & ipc::file_obj::COUNTED != 0 {
        f.vmos.file_out_drop(
            id.id,
            Hold {
                exec: flags & ipc::file_obj::EXEC != 0,
                write: flags & ipc::file_obj::WRITE != 0,
            },
        );
    }
    let _ = f.vmos.release(f.mm, f.jobs, id.id);
}

/// A holder outside the file's maker that held no reference of its own on the VMO ends (a read request made from a view, STR7). A frame of its own (KT13).
#[inline(never)]
pub fn end_hold(id: VmoRef, hold: Hold) {
    let mut mem = Session::call();
    mem.fam(id).vmos.file_out_drop(id.id, hold);
}

/// Let the reference of a stream go, with its share of the file's counts if it was made from a view (STR7: the same section). A frame of its own (KT13).
#[inline(never)]
pub fn release_vmo_held(id: VmoRef, hold: Option<Hold>) {
    let mut mem = Session::call();
    let f = mem.fam(id);
    if let Some(h) = hold {
        f.vmos.file_out_drop(id.id, h);
    }
    let _ = f.vmos.release(f.mm, f.jobs, id.id);
}
