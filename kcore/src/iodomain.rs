//! Device domains (IOMMU3; IOMMU-SPEC sections 3 to 7, OD148 step b): the store as pure code over the formats of `iommucore`. A domain is
//! one device's I/O address space: its second-stage page table, its I/O address allocator, its mapping records, its fault ring, its MSI page
//! table (empty here: IOMMU7 grants vectors) and its job.
//!
//! **The split (ODV4).** The store is three parts. The **unit** ([`IoUnit`], under the IOMMU's lock `IOMMU`, one per IOMMU): the device
//! directory, the command queue, the soft-context ids, the slots' free list, the index from device id to domain, the leaked records and the
//! fault console's window. A **cell per domain** ([`DomainCell`]: a generation read with no lock, and the domain under its own lock, `IODOM`),
//! found through a directory of chunks ([`DomDir`]; the kernel's is `klock::iodir`). The **shared words** ([`IoShared`], no lock): the
//! commands pushed as the unit last published them (`PUSHED`, which a fence's look reads before the IOMMU's head: [`IoShared::fence_look`],
//! `iommucore::cmdq::seen`), the counters `debug_stat` reads, the counts that say a destruction is unfinished, and the set of dying slots.
//! [`Io`] is the store as a step sees it: each of its methods is one hold of a domain's `IODOM`, with `IOMMU` taken inside it ([`UnitAt`])
//! only to submit commands or for the unit's own state, or one hold of `IOMMU` alone; nothing is held when it returns, and no step reaches two
//! domains. [`IoDomains`] owns the three with no lock (the host tests' single critical section).
//!
//! **The phases.** Every operation is split where the kernel changes locks (IOMMU-SPEC 11.2), and the boundaries are what the
//! concurrency tests explore. Nothing here takes a kernel lock: each step takes its domain's and the unit's through [`DomLock`] and [`UnitAt`], and the
//! steps under `VMO` and the ledger's gate are the caller's (`Vmos::retain_for_io`, `Vmos::release`, and the charge helpers at the end of this
//! file). A fence is never waited for here: an operation that needs one queues it and returns a [`Ticket`]; the caller looks at it with no lock
//! held ([`IoShared::fence_look`]; the host tests also poll under the unit, [`IoDomains::poll`]) and then completes ([`IoDomains::complete`], [`IoDomains::destroy_complete`]) or, when the
//! bound passes or the queue fails, abandons ([`IoDomains::abandon`], [`IoDomains::destroy_abandon`]), which leaks what the fence
//! guarded, counted (IO8).
//!
//! * `create`: the unit reserves the device (P10, [`Io::create_reserve`]), the caller charges the job (`charge_create`), and the store writes a
//!   `translate` context with an empty MSI page table, queues the directory invalidation and a fence ([`Io::create_finish`]).
//! * `map`: the caller takes the VMO's hold and frame list (`retain_for_io`, under `VMO`), charges the job (`charge_map`, inside the ledger's gate)
//!   and allocates the mapping's [`Record`] with no lock held; [`IoDomains::map`] reserves a range, links the record and writes the
//!   leaves (the table frames were prepaid), and queues the invalidation and a fence. A failure after a leaf was written is rolled back
//!   as an unmap.
//! * `unmap`: [`IoDomains::unmap`] clears the leaves, makes the range pending and queues the invalidation and a fence; after the fence,
//!   [`IoDomains::complete`] frees the range and hands the record back ([`Released`]), and only then does the caller drop the hold
//!   (`Vmos::release`) and settle the record (table frames freed, job credited). Removal uses only what the record owns: it allocates
//!   nothing (6.5).
//! * `destroy`: quarantine context, directory invalidation, the domain's whole soft context invalidated, fence; after it, every table
//!   frame, every hold and the soft-context id come back ([`Detached`]). Between the fence and the freeing is where IOMMU7 retires the
//!   domain's interrupt identities.
//! * `fault` and `fault_read`: the fault ring of 16 records and a dropped count per domain, allocated with it (7.4).
//!
//! **Records and lists.** A mapping is a record of its own ([`Record`], allocated by the caller before the store is entered and charged
//! as [`MAPPING_BYTES`]). The records are linked into the domain intrusively: by I/O address in a treap whose links are the records'
//! own boxes, and through their `next` link into the pending and leaked lists, so linking, unlinking and walking allocate nothing.
//!
//! **Table frames.** A table frame that an unmap or a destruction empties is not freed while the IOMMU may still walk it: it is
//! threaded onto a chain through its own first word (a page-aligned link, whose valid bit is clear, so a stale walk through it faults)
//! and freed only by the caller after the fence ([`Released::settle`], [`Detached::finish`]).

use crate::aspace::VmoRef;
use crate::fbox::FBox;
use crate::frame::Pfn;
use crate::job::{charged_bytes, IoResource, JobError, JobId, Jobs, Resource};
use crate::sync::{AtomicU32, AtomicU64, Ordering};
use alloc::boxed::Box;
use alloc::vec::Vec;
use iommucore::cmdq::{CmdQueue, Command};
use iommucore::ddt::{device_id_bits, Ddt, DeviceContext, TableRoot};
use iommucore::faultq::FaultRecord;
use iommucore::iopt::{Access, Iopt, PtMode};
use iommucore::iova::{AllocError, Iova, Spare};
use iommucore::msi::{Mrif, MsiPte, MsiTable, MsiWindow, MRIF_BYTES};
use iommucore::regs::{self, Cqcsr};
use iommucore::{PhysMem64, Regs, TableFrames, PAGE_SHIFT, PAGE_SIZE};

/// The first I/O address of every domain's window (IOMMU-SPEC 3.3): 2^40, above every physical address of the machine. (Constants of
/// the ABI when IOMMU6 adds the calls.)
pub const IO_BASE: u64 = 1 << 40;
/// The pages of the window: 2^28, 1 TiB, every address from `IO_BASE` to 2^41 - 1 (the top half of Sv39x4: hardware, IOL6, OD410 (5)). What
/// a domain holds of it follows use: the allocator makes a chunk of 2^15 pages (128 MiB) only when a run goes into it
/// (`iommucore::iova`), and the call that needs one is charged it.
pub const IO_WINDOW_PAGES: u64 = 1 << 28;
/// The interrupt window at the bottom of the window: page `k` is vector `k` (IOMMU-SPEC 3.3, 8.2). Never a DMA mapping.
pub const IO_VECTOR_PAGES: u64 = 2048;
/// The DMA part of the window.
pub const IO_DMA_PAGES: u64 = IO_WINDOW_PAGES - IO_VECTOR_PAGES;
/// Interrupt files to a frame (512 bytes each, IOMMU-SPEC 5.3), and the file frames a domain may hold.
pub const FILES_PER_FRAME: u64 = PAGE_SIZE / MRIF_BYTES;
const FILE_FRAMES: usize = (IO_VECTOR_PAGES / FILES_PER_FRAME) as usize;
/// The words of a bitmap with a bit per vector of a domain (`Domain::granted`, `Domain::vleaked`).
const VECTOR_WORDS: usize = (IO_VECTOR_PAGES / 64) as usize;
/// The MSI page table's frames (IOMMU-SPEC 8.2, IOL5): 2048 entries of 16 bytes, one order-3 block aligned to its 32 KiB (the flat table's rule: entry `k` at the
/// table's base plus 16 `k`, the base in `msiptp.PPN`).
pub const MSI_FRAMES: u64 = IO_VECTOR_PAGES * 16 / PAGE_SIZE;
/// The `log2` of the interrupt window's pages (the MSI address mask's bits).
const IO_VECTOR_LOG2: u32 = IO_VECTOR_PAGES.trailing_zeros();
/// The vectors a hold of `IODOM` disables or revokes at most in a destruction's first step (`Io::disable_step`, IOL5).
pub const DISABLE_SLICE: u32 = 64;
/// The kernel bytes a granted vector's interrupt file is charged (IOMMU-SPEC 5.3: "512 bytes, eight to a frame").
pub const VECTOR_FILE_BYTES: u64 = MRIF_BYTES;
/// The only identity the kernel ever enables in a vector's file, and so the data word of the vector's MSI-X entry (IOMMU-SPEC 8.2).
pub const VECTOR_DATA: u16 = 1;
/// Fault records a domain's ring keeps (IOMMU-SPEC 7.4).
pub const FAULT_RING: usize = 16;
/// Console lines for faults, per second, for the whole system (IOMMU-SPEC 7.2).
pub const FAULT_LINES_PER_SECOND: u32 = 16;
/// A second-stage root: four frames, 16 KiB, aligned to its size.
pub const ROOT_FRAMES: u64 = 4;
/// Ranges of at most this many pages are invalidated page by page; a longer one by its domain's whole soft context (one command, so a
/// removal always fits the queue).
const INVAL_PAGES: usize = 4;
/// Every hold of `IOMMU` does at most this many pages of work (IOMMU-SPEC amendment 2026-11-26 part 1, OD168): a map writes, an unmap
/// clears and a destroyed domain's completion frees this many leaves or tables at a time, the lock released between steps.
pub const RANGE_STEP: u64 = crate::aspace::RANGE_STEP as u64;
/// The ticket of an unmap whose invalidation and fence the negative-control kernel skips (`fault-iommu-skip-inval`): done at once.
#[cfg(feature = "fault-iommu-skip-inval")]
const SKIPPED: u64 = u64::MAX - 1;
/// The ticket of commands that could not be queued (the queue had no room and the IOMMU did not drain it): never done.
const NO_TICKET: u64 = u64::MAX;
/// The soft-context id of the shared empty table of quarantined devices.
const QUARANTINE_GSCID: u16 = 0;

/// The frames of a domain's tables, from the kernel's allocator (`FRAME`, inside `IOMMU`). `TableFrames::alloc` gives one zeroed frame
/// (its charge was prepaid by the caller, `charge_map`); a second-stage root is four contiguous zeroed frames aligned to 16 KiB.
pub trait IoFrames: TableFrames {
    fn alloc_root(&mut self) -> Option<u64>;
    fn free_root(&mut self, pa: u64);
    /// A domain's MSI page table: `MSI_FRAMES` contiguous zeroed frames aligned to their size (an order-3 block, 32 KiB).
    fn alloc_msi(&mut self) -> Option<u64>;
    /// Give back a block `alloc_msi` made.
    fn free_msi(&mut self, pa: u64);
}

/// A domain: (generation << 32) | (slot + 1). A destroyed domain's id never names a later one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DomainId(u64);

impl DomainId {
    /// The id as a word (what the kernel's domain object stores).
    pub const fn raw(self) -> u64 {
        self.0
    }
    /// An id from a word `raw` gave (any other word names no domain: every lookup checks the slot and its generation).
    pub const fn from_raw(raw: u64) -> DomainId {
        DomainId(raw)
    }
}

/// The command-queue position of a fence: done once the IOMMU's head has passed it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ticket(u64);

impl Ticket {
    pub fn seq(self) -> u64 {
        self.0
    }
}

/// What a poll of a fence found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fence {
    Done,
    /// Not yet: poll again (the kernel, until `IOMMU_FENCE_BOUND`).
    Waiting,
    /// The commands found the queue full and were not queued: queue them again with the operation's `requeue_*` (which allocates
    /// nothing) and keep waiting, within the same bound. A full queue is not a failure (6.4): only the bound or a queue error is.
    Unqueued,
    /// The command queue reported an error: the fence will never complete (6.4).
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IoError {
    /// A device id the directory does not cover; an unmap that does not name exactly a live mapping.
    InvalidArgs,
    /// A live domain exists for the device (create); the domain was destroyed (map, unmap, fault read).
    BadState,
    /// Memory: the store's room, table frames, an I/O range, a soft-context id.
    NoMemory,
    /// The fence has not completed: the step after it may not run yet.
    NotDone,
}

/// The state of a device id in the directory (IOMMU-SPEC 3.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceState {
    Unclaimed,
    Attached,
    Quarantined,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Attached,
    /// `destroy` has begun (IOL5: in holds): maps, grants and moves are refused; once `quarantined` the device is quarantined and the fence outstanding, and unmaps are refused too.
    Detaching,
}

// ---------------------------------------------------------------------------------------------------------------------------
// table-frame chains

/// Table frames waiting for a fence, threaded through their own first word.
#[derive(Debug, Default)]
struct Chain {
    head: u64,
    n: u64,
}

impl Chain {
    fn push<M: PhysMem64>(&mut self, mem: &M, pa: u64) {
        // (pa is page-aligned, so the link has the valid bit clear: a walk that still reaches this frame faults)
        mem.write(pa, self.head);
        self.head = pa;
        self.n = self.n.saturating_add(1);
    }

    /// Free every frame of the chain; how many.
    fn free_all<M: PhysMem64, F: TableFrames>(&mut self, mem: &M, frames: &mut F) -> u64 {
        let n = self.n;
        while self.head != 0 {
            let next = mem.read(self.head);
            frames.free(self.head);
            self.head = next;
        }
        self.n = 0;
        n
    }
}

/// Table frames for a removal: frees go onto a chain, and nothing is ever allocated (6.5).
struct NoAlloc<'a, M: PhysMem64> {
    mem: &'a M,
    chain: &'a mut Chain,
}

impl<M: PhysMem64> TableFrames for NoAlloc<'_, M> {
    fn alloc(&mut self) -> Option<u64> {
        None
    }
    fn free(&mut self, pa: u64) {
        self.chain.push(self.mem, pa);
    }
}

/// Table frames for a map: allocations from the caller's frames (counted, prepaid), frees (of tables the map itself emptied on a
/// roll-back) onto the record's chain.
struct Deferring<'a, M: PhysMem64, F: TableFrames> {
    mem: &'a M,
    frames: &'a mut F,
    chain: &'a mut Chain,
    allocs: u64,
}

impl<M: PhysMem64, F: TableFrames> TableFrames for Deferring<'_, M, F> {
    fn alloc(&mut self) -> Option<u64> {
        let pa = self.frames.alloc()?;
        self.allocs = self.allocs.saturating_add(1);
        Some(pa)
    }
    fn free(&mut self, pa: u64) {
        self.chain.push(self.mem, pa);
    }
}

// ---------------------------------------------------------------------------------------------------------------------------
// mapping records

type Link = Option<FBox<Mapping>>;

/// One mapping (IOMMU-SPEC 4.3): its I/O range, its VMO window and access, its hold (the VMO id: the hold is a reference the record
/// owns), its fence ticket, the table frames its removal detached, and its links.
pub struct Mapping {
    page: u64,
    pages: u64,
    /// Leaves an unmap (or a roll-back) has cleared so far: a record in the pending list with fewer than `pages` cleared is being
    /// unmapped in steps (OD168, OD170), and has no fence yet.
    cleared: u64,
    vmo: VmoRef,
    vmo_page: u64,
    access: Access,
    ticket: u64,
    prio: u64,
    chain: Chain,
    left: Link,
    right: Link,
    next: Link,
}

// (by hand, not derived: the derived `fmt` builds arrays of every field's name and value, over KT13's 1 KiB frame in an unoptimised build)
impl core::fmt::Debug for Mapping {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let mut d = f.debug_struct("Mapping");
        debug_mapping_0(self, &mut d);
        debug_mapping_1(self, &mut d);
        d.finish()
    }
}

/// Fields of `Mapping`'s `Debug`, a few per frame (KT13).
#[inline(never)]
fn debug_mapping_0(s: &Mapping, d: &mut core::fmt::DebugStruct<'_, '_>) {
    d.field("page", &s.page);
    d.field("pages", &s.pages);
    d.field("cleared", &s.cleared);
    d.field("vmo", &s.vmo);
    d.field("vmo_page", &s.vmo_page);
    d.field("access", &s.access);
}

/// Fields of `Mapping`'s `Debug`, a few per frame (KT13).
#[inline(never)]
fn debug_mapping_1(s: &Mapping, d: &mut core::fmt::DebugStruct<'_, '_>) {
    d.field("ticket", &s.ticket);
    d.field("prio", &s.prio);
    d.field("chain", &s.chain);
    d.field("left", &s.left);
    d.field("right", &s.right);
    d.field("next", &s.next);
}

/// The kernel bytes one mapping record is charged (IOMMU-SPEC 5.3): its box at the allocator's size for it (`job::charged_bytes`, T254).
pub const MAPPING_BYTES: u64 = crate::job::charged_bytes(core::mem::size_of::<Mapping>() as u64);

/// A mapping record not yet in a domain (made by the caller with no lock held, IOMMU-SPEC 11.2).
#[derive(Debug)]
pub struct Record(FBox<Mapping>);

impl Record {
    /// A record for `pages` pages of `vmo` from its page `vmo_page`, with `access`; `None` when the allocation fails (the map's
    /// NO_MEMORY, with nothing else changed).
    pub fn new(vmo: VmoRef, vmo_page: u64, pages: u64, access: Access) -> Option<Record> {
        FBox::try_new(Mapping {
            page: 0,
            pages,
            cleared: 0,
            vmo,
            vmo_page,
            access,
            ticket: NO_TICKET,
            prio: 0,
            chain: Chain::default(),
            left: None,
            right: None,
            next: None,
        })
        .ok()
        .map(Record)
    }
    pub fn vmo(&self) -> VmoRef {
        self.0.vmo
    }
    pub fn pages(&self) -> u64 {
        self.0.pages
    }
}

/// The next priority for the treap (splitmix64 over the store's secret state): random and unknown to callers, so the shape is
/// balanced in expectation whatever addresses are kept (the recursion of `split`, `merge` and `insert` is bounded by the depth).
fn next_prio(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

/// Split `t` into the nodes below `page` and the rest.
fn split(t: Link, page: u64) -> (Link, Link) {
    match t {
        None => (None, None),
        Some(mut n) => {
            if n.page < page {
                let (a, b) = split(n.right.take(), page);
                n.right = a;
                (Some(n), b)
            } else {
                let (a, b) = split(n.left.take(), page);
                n.left = b;
                (a, Some(n))
            }
        }
    }
}

/// Join two treaps, every node of `a` below every node of `b`.
fn merge(a: Link, b: Link) -> Link {
    match (a, b) {
        (None, x) | (x, None) => x,
        (Some(mut a), Some(mut b)) => {
            if a.prio > b.prio {
                a.right = merge(a.right.take(), Some(b));
                Some(a)
            } else {
                b.left = merge(Some(a), b.left.take());
                Some(b)
            }
        }
    }
}

fn insert(t: &mut Link, mut n: FBox<Mapping>) {
    match t {
        Some(cur) if cur.prio >= n.prio => {
            if n.page < cur.page {
                insert(&mut cur.left, n);
            } else {
                insert(&mut cur.right, n);
            }
        }
        _ => {
            let (a, b) = split(t.take(), n.page);
            n.left = a;
            n.right = b;
            *t = Some(n);
        }
    }
}

fn find(t: &Link, page: u64) -> Option<&Mapping> {
    let mut cur = t.as_deref();
    while let Some(n) = cur {
        if page == n.page {
            return Some(n);
        }
        cur = if page < n.page {
            n.left.as_deref()
        } else {
            n.right.as_deref()
        };
    }
    None
}

fn remove(t: &mut Link, page: u64) -> Link {
    let mut cur = t;
    while cur.as_ref().is_some_and(|n| n.page != page) {
        let n = cur.as_mut()?;
        cur = if page < n.page {
            &mut n.left
        } else {
            &mut n.right
        };
    }
    let mut n = cur.take()?;
    *cur = merge(n.left.take(), n.right.take());
    Some(n)
}

/// Move every node of the treap `t` onto the list `out` (through `next`), allocating nothing and without recursion: a node with a left
/// child is rotated right; one without is moved.
fn flatten(mut t: Link, out: &mut Link) -> u64 {
    let mut count = 0u64;
    while let Some(mut n) = t.take() {
        if let Some(mut l) = n.left.take() {
            n.left = l.right.take();
            l.right = Some(n);
            t = Some(l);
        } else {
            t = n.right.take();
            n.next = out.take();
            *out = Some(n);
            count = count.saturating_add(1);
        }
    }
    count
}

fn push(list: &mut Link, mut n: FBox<Mapping>) {
    n.next = list.take();
    *list = Some(n);
}

fn pop(list: &mut Link) -> Link {
    let mut n = list.take()?;
    *list = n.next.take();
    Some(n)
}

/// Unlink the first record of `list` that `pred` accepts.
fn unlink(list: &mut Link, pred: impl Fn(&Mapping) -> bool) -> Link {
    let mut cur = list;
    while cur.as_ref().is_some_and(|n| !pred(n)) {
        cur = &mut cur.as_mut()?.next;
    }
    let mut n = cur.take()?;
    *cur = n.next.take();
    Some(n)
}

/// Is there a record in `list` that `pred` accepts?
fn find_list(list: &Link, pred: impl Fn(&Mapping) -> bool) -> bool {
    let mut cur = list;
    while let Some(n) = cur {
        if pred(n) {
            return true;
        }
        cur = &n.next;
    }
    false
}

/// Find the first record of `list` that `pred` accepts.
fn find_list_mut(list: &mut Link, pred: impl Fn(&Mapping) -> bool) -> Option<&mut Mapping> {
    // (found by position first: a borrow returned from inside the walk would outlive the loop's own)
    let mut at = 0usize;
    let mut cur = &*list;
    loop {
        let n = cur.as_deref()?;
        if pred(n) {
            break;
        }
        at = at.saturating_add(1);
        cur = &n.next;
    }
    let mut n = list.as_deref_mut()?;
    for _ in 0..at {
        n = n.next.as_deref_mut()?;
    }
    Some(n)
}

/// Drop a list one record at a time (a long list must not be dropped by recursion).
fn drop_list(list: &mut Link) {
    while let Some(n) = pop(list) {
        drop(n);
    }
}

// ---------------------------------------------------------------------------------------------------------------------------
// domains

const NO_FAULT: FaultRecord = FaultRecord::decode([0; 4]);

struct Domain {
    device: u32,
    job: JobId,
    state: State,
    gscid: u16,
    /// Taken by the destruction.
    iopt: Option<Iopt>,
    msi: MsiTable,
    iova: Iova,
    /// Live mappings, by I/O address.
    live: Link,
    mappings: u64,
    /// Mappings whose leaves are being cleared or are cleared and whose fence is outstanding, how many, and the table frames their
    /// removals detached (so an abandoned destruction counts its leak without a walk).
    pending: Link,
    pending_n: u64,
    pending_tables: u64,
    /// Mappings whose fence was abandoned: never freed (IO8), and their pages (counted in `io_pages` too: a leaked range stays taken).
    leaked: Link,
    leaked_pages: u64,
    /// The caller's name for the domain (the kernel's object), handed back with a fault (`FaultOutcome::tag`).
    tag: [u64; 2],
    /// Its destruction is one a call began and finishes itself (`iodomain_destroy`: ODV1): the device worker's drain leaves it alone, so a call that returns
    /// has released the mappings it was asked to.
    claimed: bool,
    /// The destruction's last hold of step 1 is done (`destroy_quarantine`: the device's context is quarantined, the fence queued or to be queued again). Until then a
    /// `Detaching` domain is in the middle of its destroyer's holds and is nobody else's to finish (IOL5).
    quarantined: bool,
    /// The stray bits of the files of the vectors `Detached::vectors_step` has cleared.
    stray_total: u64,
    /// Table frames in the page table (the root not counted).
    tables: u64,
    /// Pages of the live and pending mappings (charged to the job as I/O-mapped pages).
    io_pages: u64,
    /// A fence of this domain was abandoned: its job keeps the use the domain held, for the charges that stay.
    leaks: bool,
    /// `FAULT_RING` records, allocated with the domain (a boxed slice, not an inline array: the domain is built on the stack before it is boxed, and
    /// with the ring inline it was a KiB, KT13).
    ring: alloc::boxed::Box<[FaultRecord]>,
    ring_head: usize,
    ring_len: usize,
    dropped: u32,
    /// The records ever added to the ring, dropped ones included (ODV2, P11): each add's number, handed to the object's signal with the raise, and a read's
    /// `seen`, which a clear of the signal must not pass.
    added: u64,
    destroy_ticket: u64,
    /// The vector table (IOMMU7, IOMMU-SPEC 8.3): one slot per MSI page-table entry, sized at creation.
    vectors: Vec<VSlot>,
    /// The set bits of `granted`, and of them the vectors being revoked.
    granted_n: u32,
    revoking_n: u32,
    /// The frames of the vectors' interrupt files: file `k` is at `files[k / 8] + (k % 8) * 512` (0: no frame yet).
    /// (a boxed slice allocated with the domain, like the fault ring: KT13.) After the `FILE_FRAMES` entries come two bitmaps of a bit per vector, kept with the
    /// slot's state under `IODOM` (`vset`, the one place a slot's state changes): the granted vectors (granting, live, moving or revoking) and the leaked ones (IO8). A
    /// walk of a domain's vectors iterates the set bits, not the table (IOL5).
    files: alloc::boxed::Box<[u64]>,
    /// The state of the generator of the treap's priorities (ODV4: the domain's own, seeded from the unit's at creation; secret, so no caller can choose
    /// addresses that unbalance it).
    prio_state: u64,
    /// Records stored in the ring while the domain was not attached (ODV4, P19: always 0; the concurrency model's oracle, `Io::fault_audit`).
    stored_detached: u64,
    /// The store's list of leaked domains.
    next: Option<FBox<Domain>>,
}

/// The state of one vector index of a domain (the store's half: its MSI entry and its file; the route is the kernel's, under `OBJ`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VState {
    Free,
    /// The grant wrote the entry; its fence (this ticket) is outstanding.
    Granting(u64),
    /// A valid MRIF entry names the vector's file and its notice target, and its fence is done.
    Live,
    /// The notice target was rewritten; the fence (this ticket) is outstanding.
    Moving(u64),
    /// The entry was made invalid; the fence (this ticket) is outstanding. The file is freed after it.
    Revoking(u64),
    /// A fence of the vector was abandoned (IO8): the index, its file and its identities are never reused.
    Leaked,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct VSlot {
    state: VState,
}

/// What a domain's vector index is, for the kernel and the tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VectorState {
    Free,
    Granting,
    Live,
    Moving,
    Revoking,
    Leaked,
}

/// The kernel bytes a domain is charged at creation (IOMMU-SPEC 5.3): its body with the fault ring, the root table, the MSI page table
/// and the I/O address allocator's table, first chunk and first group; each block of the heap at the allocator's size for it (`job::charged_bytes`, T254).
pub const DOMAIN_BYTES: u64 = charged_bytes(core::mem::size_of::<Domain>() as u64)
    + charged_bytes((FAULT_RING * core::mem::size_of::<FaultRecord>()) as u64)
    + charged_bytes(((FILE_FRAMES + 2 * VECTOR_WORDS) * 8) as u64)
    + ROOT_FRAMES * PAGE_SIZE
    + MSI_FRAMES * PAGE_SIZE
    + charged_bytes(Iova::table_bytes(IO_WINDOW_PAGES).0 as u64)
    + charged_bytes(Iova::table_bytes(IO_WINDOW_PAGES).1 as u64)
    + IOVA_CHUNK_BYTES
    + IOVA_GROUP_BYTES
    + charged_bytes(IO_VECTOR_PAGES * core::mem::size_of::<VSlot>() as u64);

/// The kernel bytes of one chunk of a domain's I/O address allocator (two 4 KiB bitmaps) and of one group of 64 chunk records. A domain's
/// creation makes the first of each (the interrupt window is in the first chunk: `DOMAIN_BYTES` has them); a map that has to go above the
/// chunks made is charged the others (`charge_chunks`), and `Detached::finish` credits them with the domain's.
pub const IOVA_CHUNK_BYTES: u64 = charged_bytes(iommucore::iova::CHUNK_BYTES as u64);
pub const IOVA_GROUP_BYTES: u64 = charged_bytes(iommucore::iova::GROUP_BYTES as u64);

/// The frames of a domain's charge (T255, OD216): its second-stage root (`ROOT_FRAMES`) and its MSI page table, charged with
/// `Jobs::charge_io_frames` (kernel bytes and the machine's commit), the rest of `DOMAIN_BYTES` as kernel bytes alone (`DOMAIN_RECORD_BYTES`).
pub const DOMAIN_FRAMES: u64 = ROOT_FRAMES + MSI_FRAMES;
/// `DOMAIN_BYTES` less its frames: the heap the domain's records hold.
pub const DOMAIN_RECORD_BYTES: u64 = DOMAIN_BYTES - DOMAIN_FRAMES * PAGE_SIZE;

/// The interrupt file of vector `index` of `dom` (its frame must have been taken).
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: index < 2048, so the offset is below a frame
fn file_of(dom: &Domain, index: u16) -> Option<u64> {
    let frame = *dom
        .file_frames()
        .get(usize::from(index) / FILES_PER_FRAME as usize)?;
    (frame != 0).then(|| frame + (u64::from(index) % FILES_PER_FRAME) * MRIF_BYTES)
}

/// The eight bits of the vectors whose files share a frame with vector `index`'s, in `bits` (a bitmap of `Domain`'s): a byte test.
#[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: index < 2048, so the word is below VECTOR_WORDS and the shift below 64
fn group_bits(bits: &[u64], index: u16) -> u64 {
    (bits[usize::from(index) / 64] >> ((usize::from(index) % 64) / 8 * 8)) & 0xff
}

/// The interrupt-file frames `dom` holds.
fn file_frames(dom: &Domain) -> u64 {
    dom.file_frames().iter().filter(|&&f| f != 0).count() as u64
}

/// Free the frame of vector `index`'s file if no index of its eight is granted any more (free, every one: a leaked one keeps it): two byte tests (IOL5).
fn free_file_frame<F: TableFrames>(dom: &mut Domain, index: u16, frames: &mut F) {
    let group = usize::from(index)
        .checked_div(FILES_PER_FRAME as usize)
        .unwrap_or(0);
    let empty = group_bits(dom.granted(), index) == 0 && group_bits(dom.vleaked(), index) == 0;
    if let Some(f) = dom
        .file_frames_mut()
        .get_mut(group)
        .filter(|f| **f != 0 && empty)
    {
        frames.free(*f);
        *f = 0;
    }
}

/// The vector slots a walk of a domain has looked at, on this thread, since it began (feature `count-visits`, host tests): a destruction looks at its granted
/// vectors and no others (IOL5). Per thread, not per process: the tests of one binary run in parallel threads, and another test's destruction must not count in
/// this one's window.
#[cfg(feature = "count-visits")]
mod visits {
    extern crate std;
    std::thread_local! {
        pub static SLOT_VISITS: core::cell::Cell<u64> = const { core::cell::Cell::new(0) };
    }
}

/// See [`visits::SLOT_VISITS`].
#[cfg(feature = "count-visits")]
pub fn slot_visits() -> u64 {
    visits::SLOT_VISITS.with(core::cell::Cell::get)
}

#[inline(always)]
fn slot_visit() {
    #[cfg(feature = "count-visits")]
    visits::SLOT_VISITS.with(|c| c.set(c.get().wrapping_add(1)));
}

/// The next set bit of `bits` at or after `from` (a vector index), `None` past the end: a word at a time.
#[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: from / 64 < VECTOR_WORDS in the loop, and the shift is below 64
fn next_set(bits: &[u64], from: u32) -> Option<u32> {
    let mut w = (from / 64) as usize;
    if w >= VECTOR_WORDS {
        return None;
    }
    let mut word = bits[w] & (u64::MAX << (from % 64));
    loop {
        if word != 0 {
            return Some(w as u32 * 64 + word.trailing_zeros());
        }
        w += 1;
        if w >= VECTOR_WORDS {
            return None;
        }
        word = bits[w];
    }
}

impl Domain {
    /// The frames of the vectors' interrupt files (the first `FILE_FRAMES` words of `files`).
    fn file_frames(&self) -> &[u64] {
        self.files.get(..FILE_FRAMES).unwrap_or(&[])
    }

    fn file_frames_mut(&mut self) -> &mut [u64] {
        self.files.get_mut(..FILE_FRAMES).unwrap_or(&mut [])
    }

    /// The bitmap of the granted vectors (granting, live, moving or revoking).
    fn granted(&self) -> &[u64] {
        self.files
            .get(FILE_FRAMES..FILE_FRAMES + VECTOR_WORDS)
            .unwrap_or(&[])
    }

    /// The bitmap of the leaked vectors.
    fn vleaked(&self) -> &[u64] {
        self.files.get(FILE_FRAMES + VECTOR_WORDS..).unwrap_or(&[])
    }

    /// Word `w` of the granted vectors' bitmap (or of the leaked ones') made `f` of itself.
    fn bit_word(&mut self, w: usize, leaked: bool, f: impl Fn(u64) -> u64) {
        let at =
            FILE_FRAMES
                .saturating_add(w)
                .saturating_add(if leaked { VECTOR_WORDS } else { 0 });
        if let Some(x) = self.files.get_mut(at) {
            *x = f(*x);
        }
    }

    /// Change vector `index`'s state, with the bitmaps and counts (the one place a slot's state changes, under `IODOM`: IOL5). False if there is no such slot.
    #[allow(clippy::arithmetic_side_effects)]
    // INVARIANT: the counts follow the bits: a vector leaves a count it joined (`was`, `from`), so none is taken below zero; the slot exists, so the word is in the bitmap
    fn vset(&mut self, index: u16, to: VState) -> bool {
        let Some(v) = self.vectors.get_mut(usize::from(index)) else {
            return false;
        };
        let from = core::mem::replace(&mut v.state, to);
        let (w, bit) = (usize::from(index) / 64, 1u64 << (index % 64));
        let was = !matches!(from, VState::Free | VState::Leaked);
        let is = !matches!(to, VState::Free | VState::Leaked);
        if was && !is {
            self.bit_word(w, false, |x| x & !bit);
            self.granted_n -= 1;
        } else if is && !was {
            self.bit_word(w, false, |x| x | bit);
            self.granted_n += 1;
        }
        match (
            matches!(from, VState::Revoking(_)),
            matches!(to, VState::Revoking(_)),
        ) {
            (true, false) => self.revoking_n -= 1,
            (false, true) => self.revoking_n += 1,
            _ => {}
        }
        match (from == VState::Leaked, to == VState::Leaked) {
            (true, false) => self.bit_word(w, true, |x| x & !bit),
            (false, true) => self.bit_word(w, true, |x| x | bit),
            _ => {}
        }
        true
    }

    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: the counts are of the list's records and their chained frames
    fn push_pending(&mut self, rec: FBox<Mapping>) {
        self.pending_n += 1;
        self.pending_tables += rec.chain.n;
        push(&mut self.pending, rec);
    }

    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: as push_pending: the record was counted when it joined
    fn unlink_pending(&mut self, pred: impl Fn(&Mapping) -> bool) -> Link {
        let rec = unlink(&mut self.pending, pred)?;
        self.pending_n -= 1;
        self.pending_tables -= rec.chain.n;
        Some(rec)
    }

    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: ring_head < FAULT_RING and ring_len <= FAULT_RING, so the index is reduced modulo FAULT_RING
    fn store_fault(&mut self, rec: FaultRecord) {
        if self.state != State::Attached {
            self.stored_detached = self.stored_detached.saturating_add(1);
        }
        self.added = self.added.saturating_add(1);
        if self.ring_len == FAULT_RING {
            self.dropped = self.dropped.saturating_add(1);
            return;
        }
        self.ring[(self.ring_head + self.ring_len) % FAULT_RING] = rec;
        self.ring_len += 1;
    }

    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: as store_fault; ring_len >= 1 in the arm that subtracts
    fn read_fault(&mut self) -> Option<FaultRead> {
        if self.ring_len == 0 {
            return None;
        }
        let record = self.ring[self.ring_head];
        self.ring_head = (self.ring_head + 1) % FAULT_RING;
        self.ring_len -= 1;
        let dropped = core::mem::take(&mut self.dropped);
        Some(FaultRead {
            record,
            dropped,
            more: self.ring_len > 0,
            seen: self.added,
        })
    }
}

/// What the store has counted (IOMMU-SPEC 7.3).
#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub struct IoStats {
    /// Faults handed to `fault`.
    pub faults: u64,
    /// Faults past the console's rate, not printed.
    pub faults_unprinted: u64,
    /// The last fault: device id, address, cause.
    pub last_fault: Option<(u32, u64, u16)>,
    /// Commands queued.
    pub commands: u64,
    /// Fences abandoned (a timeout or a failed queue).
    pub fence_timeouts: u64,
    /// Times the command queue had no room and the commands were not queued (the waiter queues them again).
    pub queue_stuck: u64,
    /// Directory pages a failed `create` unlinked, waiting for their fence before they are freed.
    pub dir_pages_waiting: u64,
    /// Mapping records leaked with their holds, the pages they mapped, and table frames leaked (roots and MSI tables included).
    pub holds_leaked: u64,
    pub pages_leaked: u64,
    pub tables_leaked: u64,
    /// Live domains (attached or detaching).
    pub domains: u64,
    /// Domain slots made (a destroyed domain's slot is reused by a later domain, under a new generation).
    pub slots: u64,
    /// Pages of live and pending mappings (leaked ones are counted apart, in `pages_leaked`).
    pub io_pages: u64,
    /// Vector indices granted (reserved, live, moving or revoking) in live domains (IOMMU7).
    pub vectors: u64,
    /// Vector indices whose fence was abandoned (IO8), with their files (a frame that holds one is counted in `tables_leaked` when its
    /// first file leaks).
    pub vectors_leaked: u64,
    /// Stray bits taken from vectors' interrupt files at revoke and release (8.4: a data word other than the granted one).
    pub strays: u64,
}

// (by hand, not derived: the derived `fmt` builds arrays of every field's name and value, over KT13's 1 KiB frame in an unoptimised build)
impl core::fmt::Debug for IoStats {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let mut d = f.debug_struct("IoStats");
        debug_iostats_0(self, &mut d);
        debug_iostats_1(self, &mut d);
        debug_iostats_2(self, &mut d);
        d.finish()
    }
}

/// Fields of `IoStats`'s `Debug`, a few per frame (KT13).
#[inline(never)]
fn debug_iostats_0(s: &IoStats, d: &mut core::fmt::DebugStruct<'_, '_>) {
    d.field("faults", &s.faults);
    d.field("faults_unprinted", &s.faults_unprinted);
    d.field("last_fault", &s.last_fault);
    d.field("commands", &s.commands);
    d.field("fence_timeouts", &s.fence_timeouts);
    d.field("queue_stuck", &s.queue_stuck);
}

/// Fields of `IoStats`'s `Debug`, a few per frame (KT13).
#[inline(never)]
fn debug_iostats_1(s: &IoStats, d: &mut core::fmt::DebugStruct<'_, '_>) {
    d.field("dir_pages_waiting", &s.dir_pages_waiting);
    d.field("holds_leaked", &s.holds_leaked);
    d.field("pages_leaked", &s.pages_leaked);
    d.field("tables_leaked", &s.tables_leaked);
    d.field("domains", &s.domains);
    d.field("slots", &s.slots);
}

/// Fields of `IoStats`'s `Debug`, a few per frame (KT13).
#[inline(never)]
fn debug_iostats_2(s: &IoStats, d: &mut core::fmt::DebugStruct<'_, '_>) {
    d.field("io_pages", &s.io_pages);
    d.field("vectors", &s.vectors);
    d.field("vectors_leaked", &s.vectors_leaked);
    d.field("strays", &s.strays);
}

/// A fault handed to the store: which domain stored it, and whether the console line is due.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FaultOutcome {
    /// The domain whose ring took the record (raise DEVICE_FAULT on it), if the device is attached.
    pub domain: Option<DomainId>,
    /// Print the line (within the rate).
    pub print: bool,
    /// The domain's tag (`IoDomains::set_tag`: the kernel's object), if a ring took the record.
    pub tag: Option<[u64; 2]>,
    /// The number of this record in the domain's ring (`added` after it: the records ever added), handed to the object's signal with the raise (P11).
    pub seq: u64,
}

/// The oldest unread fault of a domain, the faults dropped since the previous read, and whether more are waiting (DEVICE_FAULT stays).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FaultRead {
    pub record: FaultRecord,
    pub dropped: u32,
    pub more: bool,
    /// The records ever added to the ring as of this read (the ring's look and this number are one take of `IOMMU`): a clear of DEVICE_FAULT after the read
    /// is refused when a raise with a larger number came meanwhile (P11).
    pub seen: u64,
}

/// A successful map: the I/O address, the fence to wait for, and the table frames it took (to settle the prepayment).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mapped {
    pub iova: u64,
    pub ticket: Ticket,
    pub tables: u64,
}

/// A map that failed.
#[derive(Debug)]
pub enum MapFailed {
    /// Nothing was written: the record comes back, the caller drops the hold and refunds the charge.
    Refused(IoError, Record),
    /// The lowest free run goes into chunks of the domain's I/O address allocator that are not made, and the spare had too few (none
    /// was given, at the first try): nothing changed, the record comes back. The caller makes a spare (`chunk_need` of the
    /// record's pages), outside every lock and charged to the domain's job (`charge_chunks`),
    /// and begins again with `map_begin_with`.
    NeedChunks(Record),
    /// Leaves were written and are cleared again: the roll-back is an unmap (4.3), to be waited for and completed like one; `tables`
    /// settles the prepayment; `error` is the map's (NO_MEMORY for a table frame, BAD_STATE for a destruction that began meanwhile).
    RolledBack {
        pending: Pending,
        tables: u64,
        error: IoError,
    },
    /// The domain's destruction completed while the map was in steps (OD168 point c): its fence covered every leaf the map wrote and
    /// its tables went with the domain. The record comes back at once, to be settled (its hold dropped) like a completed unmap's; the
    /// map is BAD_STATE.
    Dropped { released: Released, tables: u64 },
    /// As `Dropped`, but a destruction's fence was abandoned since the map began: the record was leaked with its hold (IO8). The map
    /// is BAD_STATE; the caller settles `tables` and keeps the record's charges.
    Leaked { tables: u64 },
}

/// A map in steps (OD168): its range is reserved and its record is the map's alone until the last step publishes it.
#[derive(Debug)]
#[must_use = "a map in progress owns its record and hold: step it to the end"]
pub struct MapCursor {
    domain: DomainId,
    job: JobId,
    rec: FBox<Mapping>,
    /// Leaves written so far (the record's `cleared` counts the leaves a roll-back has cleared again).
    written: u64,
    /// Table frames the map allocated.
    allocs: u64,
    /// The map is failing with this error, and its steps clear what it wrote.
    back: Option<IoError>,
    /// The store's count of abandoned destructions when the map began.
    abandons: u64,
}

impl MapCursor {
    /// The VMO pages whose frames the next step writes: (first VMO page, count, at most `RANGE_STEP`); `None` when the next step
    /// writes nothing (the last step published the record, or the map is rolling back).
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: written <= pages; vmo_page + pages was checked by the VMO's hold
    pub fn next_frames(&self) -> Option<(u64, u64)> {
        if self.back.is_some() || self.written >= self.rec.pages {
            return None;
        }
        Some((
            self.rec.vmo_page + self.written,
            (self.rec.pages - self.written).min(RANGE_STEP),
        ))
    }

    /// The frames of `pfns` (all of the map's, by VMO page) that the next step writes (`next_frames`); empty when it writes none.
    fn chunk_of<'a>(&self, pfns: &'a [Pfn]) -> &'a [Pfn] {
        match self.next_frames() {
            Some((first, n)) => {
                let at =
                    usize::try_from(first.saturating_sub(self.rec.vmo_page)).unwrap_or(usize::MAX);
                pfns.get(at..at.saturating_add(usize::try_from(n).unwrap_or(usize::MAX)))
                    .unwrap_or(&[])
            }
            None => &[],
        }
    }
    pub fn domain(&self) -> DomainId {
        self.domain
    }
    pub fn vmo(&self) -> VmoRef {
        self.rec.vmo
    }
    pub fn pages(&self) -> u64 {
        self.rec.pages
    }
    /// The I/O address the map will have.
    pub fn io_address(&self) -> u64 {
        self.rec.page << PAGE_SHIFT
    }
}

/// One step of a map.
#[derive(Debug)]
pub enum MapStep {
    /// Take `IOMMU` again (after reading the next frames: `MapCursor::next_frames`).
    More(MapCursor),
    /// The map is published; wait for its fence.
    Done(Mapped),
    Failed(MapFailed),
}

/// An unmap in steps (OD168): its record is in the domain's pending list, its range pending, and its leaves are being cleared.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use = "an unmap in progress is stepped to the end"]
pub struct Unmapping {
    domain: DomainId,
    page: u64,
}

/// One step of an unmap.
#[derive(Debug)]
pub enum UnmapStep {
    /// Take `IOMMU` again.
    More(Unmapping),
    /// Every leaf is clear and the invalidation and fence are queued: wait, then `complete`.
    Queued(Pending),
    /// The domain's destruction took the record (OD170): the unmap is OK, and the destruction releases the record after its own fence.
    Taken,
}

/// An unmap (or a map's roll-back) waiting for its fence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pending {
    domain: DomainId,
    page: u64,
    ticket: Ticket,
}

impl Pending {
    pub fn ticket(&self) -> Ticket {
        self.ticket
    }
    /// The domain and the I/O address of the range.
    pub fn range(&self) -> (DomainId, u64) {
        (self.domain, self.page << PAGE_SHIFT)
    }
}

/// A destruction waiting for its fence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Destroying {
    domain: DomainId,
    ticket: Ticket,
}

impl Destroying {
    pub fn ticket(&self) -> Ticket {
        self.ticket
    }
    pub fn domain(&self) -> DomainId {
        self.domain
    }
}

/// A mapping whose fence has completed, out of the store: the caller drops the hold (`Vmos::release` of [`Released::vmo`], under `VMO`)
/// and settles the record ([`Released::settle`]).
#[derive(Debug)]
#[must_use = "a released mapping owns a hold on its VMO and charges: drop the hold and settle it"]
pub struct Released {
    rec: FBox<Mapping>,
    job: JobId,
}

impl Released {
    /// The VMO whose hold the record owns.
    pub fn vmo(&self) -> VmoRef {
        self.rec.vmo
    }
    pub fn pages(&self) -> u64 {
        self.rec.pages
    }
    /// The first VMO page the record maps.
    pub fn vmo_page(&self) -> u64 {
        self.rec.vmo_page
    }
    /// Free the table frames the removal detached, credit the job (the I/O-mapped pages, the record's kernel bytes and the tables'), and
    /// free the record. Allocates nothing.
    pub fn settle<M: PhysMem64, F: TableFrames>(mut self, mem: &M, frames: &mut F, jobs: &Jobs) {
        let tables = self.rec.chain.free_all(mem, frames);
        jobs.credit_io(self.job, IoResource::MappedPages, self.rec.pages);
        jobs.credit(self.job, Resource::KernelBytes, MAPPING_BYTES);
        jobs.credit_io_frames(self.job, tables);
    }
}

/// A destroyed domain, out of the store after its fence (nothing can walk its tables any more, so it is worked on with no lock): its
/// mappings ([`Detached::next_record`], each settled as a [`Released`]), its tables a step at a time ([`Detached::step`]), then its
/// root, MSI page table and charge ([`Detached::finish`]). Every call does a bounded amount of work (OD168).
#[must_use = "a detached domain owns its mappings' holds, its frames and its charge: take every record, then finish it"]
pub struct Detached {
    dom: FBox<Domain>,
    cursor: u64,
    freed: u64,
    tables_done: bool,
}

impl Detached {
    /// The next of the domain's mappings (live, pending or being unmapped at the destruction), whose hold the caller drops and which it
    /// settles. Amortized constant work: the index is taken apart by rotations, never by recursion.
    pub fn next_record(&mut self) -> Option<Released> {
        let job = self.dom.job;
        if let Some(rec) = pop(&mut self.dom.pending) {
            return Some(Released { rec, job });
        }
        let mut root = self.dom.live.take()?;
        // rotate right until the root has no left child, then the root is the smallest record: pop it
        while let Some(mut l) = root.left.take() {
            root.left = l.right.take();
            l.right = Some(root);
            root = l;
        }
        self.dom.live = root.right.take();
        Some(Released { rec: root, job })
    }

    pub fn job(&self) -> JobId {
        self.dom.job
    }

    /// The records stored in the domain's ring while it was not attached (always 0: P19's oracle in the concurrency model, `iodomain_cells`).
    #[doc(hidden)]
    pub fn fault_audit(&self) -> u64 {
        self.dom.stored_detached
    }

    /// The name the domain's object was given (`IoDomains::set_tag`): `[0; 2]` for none.
    pub fn tag(&self) -> [u64; 2] {
        self.dom.tag
    }

    /// Free at most `RANGE_STEP` of the domain's table frames; true when they are all freed. Allocates nothing.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: freed counts frames of one table
    pub fn step<M: PhysMem64, F: TableFrames>(&mut self, mem: &M, frames: &mut F) -> bool {
        if self.tables_done {
            return true;
        }
        let Some(iopt) = self.dom.iopt.as_ref() else {
            self.tables_done = true;
            return true;
        };
        let (k, done) = iopt.destroy_step(mem, frames, &mut self.cursor, RANGE_STEP);
        self.freed += k;
        self.tables_done = done;
        done
    }

    /// Clear the next `DISABLE_SLICE` granted vectors (their stray bits counted, their slots freed); true when none is left (IOL5: a destruction of 2048 vectors in
    /// slices, with an interrupt window between two). The files' frames are freed by `finish`.
    pub fn vectors_step<M: PhysMem64>(&mut self, mem: &M) -> bool {
        let mut at = 0u32;
        let mut n = 0u32;
        while n < DISABLE_SLICE {
            let Some(k) = next_set(self.dom.granted(), at) else {
                return true;
            };
            slot_visit();
            at = k.saturating_add(1);
            let Ok(k) = u16::try_from(k) else { return true };
            self.dom.stray_total = self
                .dom
                .stray_total
                .saturating_add(stray_bits(&self.dom, mem, k));
            self.dom.vset(k, VState::Free);
            n = n.saturating_add(1);
        }
        next_set(self.dom.granted(), at).is_none()
    }

    /// Free up to `max` of the allocator's chunks (`Iova::free_chunks`): the destroyer calls it with no lock held, between interrupt windows, until it says
    /// it is done, so that `finish` frees none in its section.
    pub fn iova_step(&mut self, max: u32) -> bool {
        self.dom.iova.free_chunks(max)
    }

    /// Free what is left of the page table (call `step` first to keep each call bounded), the root and the MSI page table, credit the
    /// job the domain's kernel bytes and its tables', and drop the domain's use of its job, unless a fence of the domain was abandoned
    /// (the leaked charges stay, and so does the use that keeps the job record: J2). Call after every record was taken. Allocates
    /// nothing. Returns the stray bits of the vectors' files.
    pub fn finish<M: PhysMem64, F: IoFrames>(self, mem: &M, frames: &mut F, jobs: &Jobs) -> u64 {
        self.finish_counted(mem, frames, jobs).0
    }

    /// [`Detached::finish`], which also says how many interrupt-file frames it freed: they are the kernel's own charge (`Own::Io`, T255,
    /// OD216), which the caller that charged them credits (`ksys::iodomain`); a leaked vector's group keeps its frame and its charge.
    pub fn finish_counted<M: PhysMem64, F: IoFrames>(
        mut self,
        mem: &M,
        frames: &mut F,
        jobs: &Jobs,
    ) -> (u64, u64) {
        debug_assert!(
            self.dom.pending.is_none() && self.dom.live.is_none(),
            "Detached::finish before every record was taken (their holds would be lost)"
        );
        while !self.step(mem, frames) {}
        debug_assert_eq!(
            self.freed, self.dom.tables,
            "every table frame of the domain was freed"
        );
        if let Some(iopt) = self.dom.iopt.take() {
            frames.free_root(iopt.root());
        }
        frames.free_msi(self.dom.msi.root());
        let files_before = file_frames(&self.dom);
        let strays =
            self.dom
                .stray_total
                .saturating_add(finish_vectors(&mut self.dom, mem, frames));
        let files_freed = files_before.saturating_sub(file_frames(&self.dom));
        let job = self.dom.job;
        // (the chunks and groups the maps made beyond the first of each, which `charge_chunks` charged)
        let (chunks, groups) = self.dom.iova.made();
        let more = IOVA_CHUNK_BYTES
            .saturating_mul(u64::from(chunks.saturating_sub(1)))
            .saturating_add(IOVA_GROUP_BYTES.saturating_mul(u64::from(groups.saturating_sub(1))));
        jobs.credit(
            job,
            Resource::KernelBytes,
            DOMAIN_RECORD_BYTES.saturating_add(more),
        );
        jobs.credit_io_frames(job, DOMAIN_FRAMES.saturating_add(self.freed));
        if !self.dom.leaks {
            jobs.release(job);
        }
        (strays, files_freed)
    }
}

/// The vectors' files of a domain that goes (`Detached::finish`; the fence covered every entry, and the kernel ended the vectors' routes before
/// the release: IO10): the stray bits counted (returned), the frames freed; a frame that holds a leaked vector's file stays leaked (IO8). A frame
/// of its own (KT13).
#[inline(never)]
fn finish_vectors<M: PhysMem64, F: IoFrames>(dom: &mut Domain, mem: &M, frames: &mut F) -> u64 {
    let mut strays = 0u64;
    let mut at = 0u32;
    while let Some(k) = next_set(dom.granted(), at) {
        slot_visit();
        at = k.saturating_add(1);
        let Ok(k) = u16::try_from(k) else { break };
        strays = strays.saturating_add(stray_bits(dom, mem, k));
        dom.vset(k, VState::Free);
    }
    for k in (0..IO_VECTOR_PAGES as u16).step_by(FILES_PER_FRAME as usize) {
        free_file_frame(dom, k, frames);
    }
    strays
}

/// The stray bits in vector `k`'s interrupt file (`finish_vectors`): 0 when it has no file. A frame of its own (KT13).
#[inline(never)]
fn stray_bits<M: PhysMem64>(dom: &Domain, mem: &M, k: u16) -> u64 {
    file_of(dom, k)
        .and_then(|f| Mrif::new(f).ok())
        .and_then(|f| f.stray(mem, VECTOR_DATA).ok())
        .map_or(0, |w| w.iter().map(|x| u64::from(x.count_ones())).sum())
}

/// A map step's writes (`IoDomains::map_step`, the map not failing): the leaves of the next `RANGE_STEP` pages, whose frames are `pfns`. `Ok`:
/// more to do (or the map is now failing, and rolls back from the next step). `Err`: the last leaf is written and the record is published in the
/// domain: (its first page, its pages, the domain's GSCID, the table frames the map allocated). A frame of its own (KT13).
#[allow(clippy::arithmetic_side_effects)]
// INVARIANT: page + i stays inside the reserved range; written <= pages; tables counts frames in the table
#[inline(never)]
fn map_leaves<M: PhysMem64, F: TableFrames>(
    dom: &mut Domain,
    mem: &M,
    frames: &mut F,
    mut cur: MapCursor,
    pfns: &[Pfn],
) -> Result<MapCursor, (u64, u64, u16, u64)> {
    let Some(iopt) = dom.iopt.as_mut() else {
        return Ok(cur); // (not reached: `map_step` checked it)
    };
    let n = cur.rec.pages;
    let page = cur.rec.page;
    let access = cur.rec.access;
    let want = (n - cur.written).min(RANGE_STEP);
    if pfns.len() as u64 != want {
        debug_assert!(false, "a map step is given the frames next_frames names");
        cur.back = Some(IoError::InvalidArgs);
        return Ok(cur);
    }
    let before = cur.rec.chain.n;
    let allocs = write_leaves(iopt, mem, frames, &mut cur, pfns, (page, access));
    cur.allocs += allocs;
    dom.tables = dom.tables + allocs - (cur.rec.chain.n - before);
    if cur.back.is_some() || cur.written < n {
        return Ok(cur); // (a roll-back starts at the next hold)
    }
    // published: from here an unmap or the destruction can name it
    dom.mappings += 1;
    dom.io_pages += n;
    let tables = cur.allocs;
    insert(&mut dom.live, cur.rec);
    Err((page, n, dom.gscid, tables))
}

/// The leaves of `map_leaves`: one per frame of `pfns`, from the cursor's next page, with `access`, until one cannot be (no memory for a table:
/// the map is failing). The table frames allocated. A frame of its own (KT13).
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: as `map_leaves`
#[inline(never)]
fn write_leaves<M: PhysMem64, F: TableFrames>(
    iopt: &mut Iopt,
    mem: &M,
    frames: &mut F,
    cur: &mut MapCursor,
    pfns: &[Pfn],
    (page, access): (u64, Access),
) -> u64 {
    let mut df = Deferring {
        mem,
        frames,
        chain: &mut cur.rec.chain,
        allocs: 0,
    };
    for pfn in pfns {
        let at = (page + cur.written) << PAGE_SHIFT;
        if iopt
            .map(mem, &mut df, at, pfn << PAGE_SHIFT, access)
            .is_err()
        {
            cur.back = Some(IoError::NoMemory);
            break;
        }
        cur.written += 1;
    }
    df.allocs
}

/// A map step's roll-back (`IoDomains::map_step`, the map failing): clear what was written, a step at a time (the record's `cleared` counts the
/// leaves undone). `Ok`: more to clear. `Err`: every leaf is cleared and the range is pending (with the domain's GSCID). A frame of its own (KT13).
#[allow(clippy::arithmetic_side_effects)]
// INVARIANT: page + i stays inside the reserved range; cleared <= written <= pages; tables counts frames in the table
#[inline(never)]
fn unmap_leaves<M: PhysMem64>(
    dom: &mut Domain,
    mem: &M,
    mut cur: MapCursor,
) -> Result<MapCursor, (MapCursor, u16)> {
    let Some(iopt) = dom.iopt.as_mut() else {
        return Ok(cur); // (not reached: `map_step` checked it)
    };
    let (page, n) = (cur.rec.page, cur.rec.pages);
    let mut cleared = cur.rec.cleared;
    let undo = (cur.written - cleared).min(RANGE_STEP);
    let before = cur.rec.chain.n;
    let mut na = NoAlloc {
        mem,
        chain: &mut cur.rec.chain,
    };
    for _ in 0..undo {
        iopt.unmap(mem, &mut na, (page + cleared) << PAGE_SHIFT);
        cleared += 1;
    }
    cur.rec.cleared = cleared;
    dom.tables -= cur.rec.chain.n - before;
    if cur.rec.cleared < cur.written {
        return Ok(cur);
    }
    // every leaf is cleared: the range pending
    if dom.iova.release(page, n).is_err() {
        debug_assert!(false, "a range a map reserved is live");
    }
    dom.io_pages += n;
    Err((cur, dom.gscid))
}

/// `Io::disable_step`'s clear of the enable bit of the granted vectors of `dom` from `*cursor` on (10.6 step 2): the next `DISABLE_SLICE` set bits of `granted`
/// (a revoking one's enable bit is clear already). The cursor moves past them; whether a granted vector is left at or after it.
#[inline(never)]
fn disable_vectors<M: PhysMem64>(dom: &Domain, mem: &M, cursor: &mut u32) -> bool {
    let mut n = 0u32;
    while n < DISABLE_SLICE {
        let Some(k) = next_set(dom.granted(), *cursor) else {
            *cursor = IO_VECTOR_PAGES as u32;
            return false;
        };
        slot_visit();
        n = n.saturating_add(1);
        *cursor = k.saturating_add(1);
        let Ok(k) = u16::try_from(k) else { continue };
        if matches!(
            dom.vectors.get(usize::from(k)).map(|v| v.state),
            Some(VState::Granting(_) | VState::Live | VState::Moving(_))
        ) {
            if let Some(f) = file_of(dom, k).and_then(|f| Mrif::new(f).ok()) {
                let _ = f.disable(mem, VECTOR_DATA);
            }
        }
    }
    next_set(dom.granted(), *cursor).is_some()
}

/// One hold of an unmap of the pending record at `page` (`IoDomains::unmap_step`): clear its next `RANGE_STEP` leaves. `None`: no such record
/// (not reached); `Some(None)`: more to clear; `Some(Some(..))`: every leaf is clear, and the invalidation it needs (page-wise, or of the whole soft
/// context if a table frame was freed: OD169). A frame of its own (KT13).
#[allow(clippy::arithmetic_side_effects)]
// INVARIANT: cleared <= pages; page + cleared is inside the mapping's range; the table counts are frames moved from the table to the chain
#[inline(never)]
fn unmap_rec_step<M: PhysMem64>(
    dom: &mut Domain,
    mem: &M,
    page: u64,
) -> Option<Option<([Command; INVAL_PAGES], usize)>> {
    let Domain {
        pending,
        iopt,
        tables,
        pending_tables,
        gscid,
        ..
    } = dom;
    let rec = find_list_mut(pending, |m| {
        m.page == page && m.ticket == NO_TICKET && m.cleared < m.pages
    })?;
    let mut cleared = rec.cleared;
    let k = (rec.pages - cleared).min(RANGE_STEP);
    let before = rec.chain.n;
    if let Some(iopt) = iopt.as_mut() {
        let mut na = NoAlloc {
            mem,
            chain: &mut rec.chain,
        };
        for _ in 0..k {
            iopt.unmap(mem, &mut na, (page + cleared) << PAGE_SHIFT);
            cleared += 1;
        }
    }
    rec.cleared = cleared;
    let chained = rec.chain.n - before;
    *tables -= chained;
    *pending_tables += chained;
    if cleared < rec.pages {
        return Some(None);
    }
    Some(Some(inval_for(*gscid, rec)))
}

/// A domain's granted vectors (granting, live, moving or revoking) and, of them, the ones being revoked: two counts, kept with the slots (`Domain::vset`).
fn vector_counts(dom: &Domain) -> (u64, u64) {
    (u64::from(dom.granted_n), u64::from(dom.revoking_n))
}

/// The commands that invalidate what an unmap (or a map's roll-back) of `rec` changed: page by page for a short range that emptied no
/// table; otherwise the whole soft context. An address-specific `IOTINVAL.GVMA` need not drop the IOMMU's cached non-leaf entries
/// (page-walk caches), so a table frame the unmap detached is covered only by the whole-context form, which drops them all.
fn inval_for(gscid: u16, rec: &Mapping) -> ([Command; INVAL_PAGES], usize) {
    if rec.chain.n > 0 {
        return ([Command::iotinval_gvma(gscid, None); INVAL_PAGES], 1);
    }
    inval_range(gscid, rec.page, rec.pages)
}

/// A domain's lists made with it: its vector slots, its fault ring and its interrupt files' frames.
type DomainLists = (
    Vec<VSlot>,
    alloc::boxed::Box<[FaultRecord]>,
    alloc::boxed::Box<[u64]>,
);

/// A new domain's parts (`domain_parts`): its I/O address allocator, its page table, its MSI page table, its lists, and the frames of the two tables.
type DomainParts = (Iova, Iopt, MsiTable, DomainLists, u64, u64);

/// A new domain's vector slots (all free) and its fault ring (empty records), in room reserved exactly: `None` when there is no memory.
fn domain_lists() -> Option<DomainLists> {
    let mut vectors = Vec::new();
    vectors.try_reserve_exact(IO_VECTOR_PAGES as usize).ok()?;
    vectors.resize(
        IO_VECTOR_PAGES as usize,
        VSlot {
            state: VState::Free,
        },
    );
    let mut ring = Vec::new();
    ring.try_reserve_exact(FAULT_RING).ok()?;
    ring.resize(FAULT_RING, NO_FAULT);
    let mut files = Vec::new();
    files
        .try_reserve_exact(FILE_FRAMES + 2 * VECTOR_WORDS)
        .ok()?;
    files.resize(FILE_FRAMES + 2 * VECTOR_WORDS, 0u64);
    Some((vectors, ring.into_boxed_slice(), files.into_boxed_slice()))
}

/// A new domain's parts: its I/O address allocator (the vector window taken), its tables (a root and an MSI page table) on fresh frames, its vector
/// slots and its fault ring; with the two frames, which the caller gives back if a later step fails (`IoDomains::build_domain`; a frame of its own:
/// KT13).
fn domain_parts<M: PhysMem64, F: IoFrames>(
    mem: &M,
    frames: &mut F,
) -> Result<DomainParts, IoError> {
    let Some(iova) = domain_iova() else {
        return Err(IoError::NoMemory);
    };
    let Some((iopt, msi, root, msi_pa)) = domain_tables(mem, frames) else {
        return Err(IoError::NoMemory);
    };
    let Some(lists) = domain_lists() else {
        frames.free_msi(msi_pa);
        frames.free_root(root);
        return Err(IoError::NoMemory);
    };
    Ok((iova, iopt, msi, lists, root, msi_pa))
}

/// A new domain's I/O address allocator, with the vector window taken (`domain_parts`): the table, and the first chunk and group the window
/// goes in (made here, with no lock: `DOMAIN_BYTES` has them). `None`: no memory. A frame of its own (KT13).
#[inline(never)]
fn domain_iova() -> Option<Iova> {
    let mut iova = Iova::new(IO_BASE >> PAGE_SHIFT, IO_WINDOW_PAGES).ok()?;
    let (chunks, groups) = iova.spare_need(IO_VECTOR_PAGES);
    let mut spare = Spare::empty();
    spare.fill(chunks, groups).ok()?;
    if iova.alloc_with(IO_VECTOR_PAGES, &mut spare) != Ok(IO_BASE >> PAGE_SHIFT) {
        return None; // (not reached: a fresh allocator's lowest fit is the window's start, and the spare was sized for it)
    }
    Some(iova)
}

/// A new domain's two tables (`domain_parts`): a root and an MSI page table on fresh frames, with the frames. `None`: no memory (nothing is
/// kept). A frame of its own (KT13).
#[inline(never)]
fn domain_tables<M: PhysMem64, F: IoFrames>(
    mem: &M,
    frames: &mut F,
) -> Option<(Iopt, MsiTable, u64, u64)> {
    let window = MsiWindow::new(IO_BASE, IO_VECTOR_LOG2).ok()?;
    let root = frames.alloc_root()?;
    let Some(msi_pa) = frames.alloc_msi() else {
        frames.free_root(root);
        return None;
    };
    let (Ok(iopt), Ok(msi)) = (
        Iopt::new(mem, root, PtMode::Sv39x4),
        MsiTable::new(mem, msi_pa, window),
    ) else {
        frames.free_msi(msi_pa);
        frames.free_root(root);
        return None;
    };
    Some((iopt, msi, root, msi_pa))
}

/// The commands that invalidate `pages` pages from `page` in soft context `gscid`: page by page for a short range, the whole soft
/// context for a long one.
#[allow(clippy::indexing_slicing, clippy::arithmetic_side_effects)] // INVARIANT: i < pages <= INVAL_PAGES in the loop; page + i is inside the window
fn inval_range(gscid: u16, page: u64, pages: u64) -> ([Command; INVAL_PAGES], usize) {
    let mut cmds = [Command::iotinval_gvma(gscid, None); INVAL_PAGES];
    if pages > INVAL_PAGES as u64 {
        return (cmds, 1);
    }
    for i in 0..pages {
        cmds[i as usize] = Command::iotinval_gvma(gscid, Some((page + i) << PAGE_SHIFT));
    }
    (cmds, pages as usize)
}

// ---------------------------------------------------------------------------------------------------------------------------
// the split of the store (ODV4): the unit under `IOMMU`, a cell per domain under `IODOM`, and what both share with no lock

/// The most domain slots a store has (the kernel's: 1,024 chunks of 64; a device id of the PCI host is below 2^16, and a domain is one device's).
pub const MAX_SLOTS: u32 = 65_536;
/// The cells of a chunk of the slot directory (`klock::iodir`): a chunk is published whole, under `IOMMU`, and never freed.
pub const CHUNK: u32 = 64;

/// A device reserved by `iodomain_create`'s first hold (P10): finished with [`Io::create_finish`] or given back with [`Io::create_undo`].
#[derive(Debug)]
#[must_use = "a reservation holds the device, a slot and a soft-context id: finish it or give it back"]
pub struct Reserved {
    device: u32,
    slot: u32,
    id: DomainId,
    gscid: u16,
    seed: u64,
}

/// What one `IODOM` lock protects (ODV4): the domain of a slot, or none. Opaque outside this module: only [`Io`]'s steps reach the domain.
pub struct DomSlot(Option<FBox<Domain>>);

impl DomSlot {
    /// An empty slot.
    pub const fn empty() -> DomSlot {
        DomSlot(None)
    }
}

impl Default for DomSlot {
    fn default() -> Self {
        DomSlot::empty()
    }
}

/// A slot's lock (`IODOM`, one instance per slot: the kernel's is `klock::Spin` of class `Iodom`, instance the slot's index; the host's a
/// `RefCell` or a model checker's mutex). The store takes it through this, and never two at once.
pub trait DomLock {
    type Guard<'a>: core::ops::DerefMut<Target = DomSlot>
    where
        Self: 'a;
    fn lock(&self) -> Self::Guard<'_>;
}

/// One slot of the directory: its generation, read with no lock (a `DomainId` names its cell and is checked against it before the lock and
/// again under it), and the domain under the slot's own lock. The generation changes only under that lock, when a domain leaves the slot.
pub struct DomainCell<L> {
    gen: AtomicU32,
    dom: L,
}

impl<L> DomainCell<L> {
    pub fn new(dom: L) -> DomainCell<L> {
        DomainCell {
            gen: AtomicU32::new(0),
            dom,
        }
    }
}

/// The slots' directory (the kernel's is `klock::iodir`: chunks of [`CHUNK`] cells found through a top array of pointers, each stored with
/// `Release` once and never freed): a slot's cell is found with no lock.
pub trait DomDir {
    type L: DomLock;
    /// Slot `s`'s cell, if its chunk is published.
    fn cell(&self, s: u32) -> Option<&DomainCell<Self::L>>;
    /// Make sure slot `s`'s chunk is published (under `IOMMU`, by `iodomain_create`'s first hold): false without memory.
    fn publish(&self, s: u32) -> bool;
}

/// The host's directory (the façade [`IoDomains`], the host tests): chunks made on first use, each cell's lock a `RefCell` (one thread of control:
/// a second take of a slot panics, so a step that reached two domains is caught).
pub struct HostDir {
    chunks: Vec<core::cell::OnceCell<HostChunk>>,
}

/// A chunk of the host's directory.
type HostChunk = Box<[DomainCell<HostLock>]>;

/// The host's `IODOM`: a `RefCell` (one thread of control), with the host's order oracle told of each take (`kcore::order`: a domain's lock taken while
/// `IOMMU` or `FRAME` is marked held panics, as the kernel's checker would).
pub struct HostLock(core::cell::RefCell<DomSlot>);

/// A hold of a host cell.
pub struct HostGuard<'a> {
    g: core::cell::RefMut<'a, DomSlot>,
    _h: crate::order::Hold,
}

impl core::ops::Deref for HostGuard<'_> {
    type Target = DomSlot;
    fn deref(&self) -> &DomSlot {
        &self.g
    }
}

impl core::ops::DerefMut for HostGuard<'_> {
    fn deref_mut(&mut self) -> &mut DomSlot {
        &mut self.g
    }
}

impl HostDir {
    /// A directory of `slots` slots (rounded up to a chunk), none made.
    pub fn new(slots: u32) -> Option<HostDir> {
        let n = usize::try_from(slots.div_ceil(CHUNK)).ok()?;
        let mut chunks = Vec::new();
        chunks.try_reserve_exact(n).ok()?;
        chunks.resize_with(n, core::cell::OnceCell::new);
        Some(HostDir { chunks })
    }
}

impl DomLock for HostLock {
    type Guard<'a> = HostGuard<'a>;
    fn lock(&self) -> Self::Guard<'_> {
        crate::order::check_take(crate::order::After::Iodom);
        HostGuard {
            g: self.0.borrow_mut(),
            _h: crate::order::hold(crate::order::After::Iodom),
        }
    }
}

impl DomDir for HostDir {
    type L = HostLock;
    fn cell(&self, s: u32) -> Option<&DomainCell<Self::L>> {
        let c = self.chunks.get(usize::try_from(s / CHUNK).ok()?)?.get()?;
        c.get(usize::try_from(s % CHUNK).ok()?)
    }
    fn publish(&self, s: u32) -> bool {
        let Some(c) = usize::try_from(s / CHUNK)
            .ok()
            .and_then(|i| self.chunks.get(i))
        else {
            return false;
        };
        if c.get().is_some() {
            return true;
        }
        // (fallible, as the kernel's chunk is: a failed allocation is the create's NO_MEMORY)
        let mut v = Vec::new();
        if v.try_reserve_exact(CHUNK as usize).is_err() {
            return false;
        }
        v.extend(
            (0..CHUNK)
                .map(|_| DomainCell::new(HostLock(core::cell::RefCell::new(DomSlot::empty())))),
        );
        let _ = c.set(v.into_boxed_slice());
        true
    }
}

/// A word on a cache line of its own.
#[repr(align(64))]
struct Line(AtomicU64);

/// What the unit and the domains share with no lock (ODV4): the count of commands pushed as the unit last published it (`PUSHED`), the most retired any
/// waiter has seen, the counters `debug_stat` reads (each step adds to them, so a read takes no lock), the counts that say a destruction is unfinished, and
/// the set of slots whose destruction the device worker is to finish.
pub struct IoShared {
    entries: u32,
    /// `PUSHED`: the commands pushed, stored with `Release` (only when it changed) by the unit's holder before it lets `IOMMU` go after a submit, so after the
    /// `cqt` write. A waiter loads it first (`Acquire`), then reads `cqh` ([`IoShared::fence_look`]). On a cache line of its own: every look loads it, and
    /// the counters beside it are written by every map and unmap.
    pushed: Line,
    /// The most commands retired a waiter's look has seen (only grows): a step that checks a fence after the waiter saw it done needs no `IOMMU`
    /// ([`Io::done`]); it is never above what the IOMMU retired.
    seen: AtomicU64,
    abandons: AtomicU64,
    releasing: AtomicU64,
    revoking: AtomicU64,
    detaching: AtomicU64,
    commands: AtomicU64,
    fence_timeouts: AtomicU64,
    holds_leaked: AtomicU64,
    pages_leaked: AtomicU64,
    tables_leaked: AtomicU64,
    domains: AtomicU64,
    slots: AtomicU64,
    io_pages: AtomicU64,
    vectors: AtomicU64,
    vectors_leaked: AtomicU64,
    strays: AtomicU64,
    /// The slots whose destruction began under another lock (a handle close, a teardown) and that the device worker finishes (`next_detaching`).
    dying: crate::deferred::PendingSet,
}

fn add(a: &AtomicU64, n: u64) {
    if n != 0 {
        a.fetch_add(n, Ordering::SeqCst);
    }
}

fn sub(a: &AtomicU64, n: u64) {
    if n != 0 {
        // (a count never goes below nothing: a saturating subtraction by compare-and-swap)
        let mut v = a.load(Ordering::SeqCst);
        while let Err(now) =
            a.compare_exchange_weak(v, v.saturating_sub(n), Ordering::SeqCst, Ordering::SeqCst)
        {
            v = now;
        }
    }
}

fn get(a: &AtomicU64) -> u64 {
    a.load(Ordering::SeqCst)
}

impl IoShared {
    /// The shared words of a unit whose command queue has `entries` slots, with room for `slots` domain slots.
    pub fn new(entries: u32, slots: u32) -> IoShared {
        // (sized for the unit's slots: `IoUnit::new` is given the same number, at most `MAX_SLOTS`)
        let slots = slots.min(MAX_SLOTS);
        IoShared {
            entries,
            pushed: Line(AtomicU64::new(0)),
            seen: AtomicU64::new(0),
            abandons: AtomicU64::new(0),
            releasing: AtomicU64::new(0),
            revoking: AtomicU64::new(0),
            detaching: AtomicU64::new(0),
            commands: AtomicU64::new(0),
            fence_timeouts: AtomicU64::new(0),
            holds_leaked: AtomicU64::new(0),
            pages_leaked: AtomicU64::new(0),
            tables_leaked: AtomicU64::new(0),
            domains: AtomicU64::new(0),
            slots: AtomicU64::new(0),
            io_pages: AtomicU64::new(0),
            vectors: AtomicU64::new(0),
            vectors_leaked: AtomicU64::new(0),
            strays: AtomicU64::new(0),
            dying: crate::deferred::PendingSet::new(slots as usize),
        }
    }

    /// A look at fence `t` with **no lock** (ODV4, IOMMU-SPEC 6.4): `PUSHED` loaded, then `head` (the caller reads `cqh` after a `fence r, i`), turned into the
    /// commands retired (`iommucore::cmdq::seen`: never more than the IOMMU retired); done when that reaches the ticket. Not done: `cqcsr` is read and a queue
    /// error is `Failed`; a head outside the ring is `Failed`. An unqueued ticket is `Unqueued` (queue it again under `IOMMU`).
    pub fn fence_look(
        &self,
        t: Ticket,
        head: impl FnOnce() -> u32,
        cqcsr: impl FnOnce() -> u32,
    ) -> Fence {
        if t.0 == NO_TICKET {
            return Fence::Unqueued;
        }
        #[cfg(feature = "fault-iommu-skip-inval")]
        if t.0 == SKIPPED {
            return Fence::Done;
        }
        let Some(s) =
            iommucore::cmdq::seen(|| self.pushed.0.load(Ordering::Acquire), head, self.entries)
        else {
            return Fence::Failed;
        };
        if s >= t.0 {
            self.seen.fetch_max(s, Ordering::SeqCst);
            return Fence::Done;
        }
        if Cqcsr(cqcsr()).failed() {
            Fence::Failed
        } else {
            Fence::Waiting
        }
    }

    /// `PUSHED` as published now (a stamp of the queue's progress, with `cqh`: a full queue is tried again only once it moved).
    pub fn pushed(&self) -> u64 {
        self.pushed.0.load(Ordering::Acquire)
    }

    /// The counters (`debug_stat` 147, 156, 158 to 161), read with no lock; the unit's own (faults, the queue's stalls, the directory pages waiting) are 0
    /// here ([`IoUnit::stats_into`] adds them).
    pub fn stats(&self) -> IoStats {
        IoStats {
            commands: get(&self.commands),
            fence_timeouts: get(&self.fence_timeouts),
            holds_leaked: get(&self.holds_leaked),
            pages_leaked: get(&self.pages_leaked),
            tables_leaked: get(&self.tables_leaked),
            domains: get(&self.domains),
            slots: get(&self.slots),
            io_pages: get(&self.io_pages),
            vectors: get(&self.vectors),
            vectors_leaked: get(&self.vectors_leaked),
            strays: get(&self.strays),
            ..IoStats::default()
        }
    }

    /// Is a destruction begun and not ended: a domain still detaching (its fence not yet waited for, or waited for by another thread), a release under way with
    /// no lock held, or a vector revoke whose fence nobody has completed? A caller that began one waits until this is false before it returns (IOMMU-SPEC 6.3,
    /// 4.5). No lock: three counters.
    pub fn unfinished(&self) -> bool {
        get(&self.releasing) > 0 || get(&self.revoking) > 0 || get(&self.detaching) > 0
    }

    /// The release of a `Detached` from `destroy_complete` has ended (its `finish` ran).
    pub fn destroy_released(&self) {
        sub(&self.releasing, 1);
    }

    /// Stray bits a release found in interrupt files (`Detached::finish`), added to the count (`IoStats::strays`).
    pub fn count_strays(&self, n: u64) {
        add(&self.strays, n);
    }
}

/// Where a device id stands in the unit's index (P10: a create reserves the device in its first hold).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DevSt {
    /// A create's first hold reserved it; the domain is not attached yet (no fault reaches it).
    Reserved,
    Attached,
    /// Its destruction began (`destroying_on`).
    Detaching,
}

#[derive(Debug, Clone, Copy)]
struct DevEntry {
    device: u32,
    id: DomainId,
    st: DevSt,
}

/// The unit (ODV4: the state `IOMMU` protects, one instance per IOMMU): the device directory, the command queue, the quarantine's context, the soft-context ids,
/// the slots' free list, the index from device id to domain, the leaked records and domains, the fault console's window and the generator that seeds each new
/// domain's own. `IOMMU` is taken to submit commands, to write the directory, to allocate a soft-context id or a slot, for a fault record, and by an administrative
/// read; never per poll of a fence and never per page.
pub struct IoUnit {
    ddt: Ddt,
    cmdq: CmdQueue,
    quarantine: TableRoot,
    gscids: Vec<u64>,
    /// Free slots (a slot whose generations are spent is never freed), and how many slots were made.
    free: Vec<u32>,
    made: u32,
    max_slots: u32,
    /// Device id to domain, sorted by device id (room reserved at create, an administrative call).
    by_device: Vec<DevEntry>,
    /// Records leaked by abandoned fences of domains that are gone: a list of lists, the heads linked through `left`.
    leaked: Link,
    leaked_domains: Option<FBox<Domain>>,
    window_start: u64,
    window_lines: u32,
    /// The state of the generator each new domain's own treap generator is seeded from (secret, so no caller can choose addresses that unbalance a treap).
    prio_state: u64,
    /// Directory pages a failed `create` unlinked, freed once `dir_dead_ticket`'s fence (after a whole-directory invalidation) is done.
    dir_dead: Chain,
    dir_dead_ticket: Ticket,
    /// `PUSHED` as this unit last stored it.
    published: u64,
    faults: u64,
    faults_unprinted: u64,
    last_fault: Option<(u32, u64, u16)>,
    queue_stuck: u64,
}

/// The unit's lock and its registers as a step of [`Io`] reaches them: `IOMMU` (and the register page) taken at the first [`UnitAt::get`], let go by
/// [`UnitAt::let_go`], which first publishes `PUSHED` ([`IoUnit::publish`]) if a submit moved it. The kernel's takes the lock; the host's are owned.
pub trait UnitAt<R: Regs> {
    fn get(&mut self) -> (&mut IoUnit, &mut R);
    fn let_go(&mut self);
}

/// A unit with no lock (the façade's and the tests'): owned for the call, `PUSHED` published at each let-go as the kernel's is.
pub struct Owned<'u, R: Regs> {
    pub unit: &'u mut IoUnit,
    pub regs: &'u mut R,
    pub sh: &'u IoShared,
}

impl<R: Regs> UnitAt<R> for Owned<'_, R> {
    fn get(&mut self) -> (&mut IoUnit, &mut R) {
        (&mut *self.unit, &mut *self.regs)
    }
    fn let_go(&mut self) {
        self.unit.publish(self.sh);
    }
}

/// Registers for a step that submits nothing (the façade's steps that have no registers: a submit through them is a bug, and writes nowhere).
pub struct NoRegs;

impl Regs for NoRegs {
    fn read32(&mut self, _offset: usize) -> u32 {
        debug_assert!(false, "a store step with no registers read one");
        0
    }
    fn write32(&mut self, _offset: usize, _value: u32) {
        debug_assert!(false, "a store step with no registers wrote one");
    }
    fn read64(&mut self, _offset: usize) -> u64 {
        debug_assert!(false, "a store step with no registers read one");
        0
    }
    fn write64(&mut self, _offset: usize, _value: u64) {
        debug_assert!(false, "a store step with no registers wrote one");
    }
}

impl IoUnit {
    /// The unit over the directory `ddt` (already written to `ddtp`) and the command queue `cmdq` (already enabled), with `quarantine` the kernel's empty
    /// second-stage table that quarantined devices translate through (soft-context id 0), and room for `max_slots` domains. `None` without memory.
    ///
    /// `seed` seeds the generator each new domain's treap generator is seeded from: the kernel passes entropy.
    #[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under
    pub fn new(
        ddt: Ddt,
        cmdq: CmdQueue,
        quarantine: &Iopt,
        seed: u64,
        max_slots: u32,
    ) -> Option<IoUnit> {
        let quarantine = quarantine.context_root(u32::from(QUARANTINE_GSCID))?;
        let mut gscids = Vec::new();
        gscids.try_reserve_exact(1024).ok()?;
        gscids.resize(1024, 0u64);
        if let Some(w) = gscids.first_mut() {
            *w = 1 << QUARANTINE_GSCID;
        }
        Some(IoUnit {
            ddt,
            cmdq,
            quarantine,
            gscids,
            free: Vec::new(),
            made: 0,
            max_slots: max_slots.min(MAX_SLOTS),
            by_device: Vec::new(),
            leaked: None,
            leaked_domains: None,
            window_start: 0,
            window_lines: 0,
            prio_state: seed,
            dir_dead: Chain::default(),
            dir_dead_ticket: Ticket(NO_TICKET),
            published: 0,
            faults: 0,
            faults_unprinted: 0,
            last_fault: None,
            queue_stuck: 0,
        })
    }

    /// The command queue's size (for [`IoShared::new`]).
    pub fn entries(&self) -> u32 {
        self.cmdq.entries()
    }

    /// Store `PUSHED` if a submit moved it since the last store (the holder's, before it lets `IOMMU` go: the stores are ordered by the lock, so the word only
    /// grows).
    pub fn publish(&mut self, sh: &IoShared) {
        let t = self.cmdq.ticket();
        if t != self.published {
            self.published = t;
            sh.pushed.0.store(t, Ordering::Release);
        }
    }

    /// The unit's own counters added to `s` (faults, the queue's stalls, the directory pages waiting).
    pub fn stats_into(&self, s: &mut IoStats) {
        s.faults = self.faults;
        s.faults_unprinted = self.faults_unprinted;
        s.last_fault = self.last_fault;
        s.queue_stuck = self.queue_stuck;
        s.dir_pages_waiting = self.dir_dead.n;
    }

    #[allow(clippy::arithmetic_side_effects, clippy::cast_possible_truncation)] // INVARIANT: w < 1024 and b < 64, so w * 64 + b < 65536
    fn alloc_gscid(&mut self) -> Option<u16> {
        for (w, word) in self.gscids.iter_mut().enumerate() {
            if *word != u64::MAX {
                let b = (!*word).trailing_zeros();
                *word |= 1 << b;
                return u16::try_from(w * 64 + b as usize).ok();
            }
        }
        None
    }

    fn free_gscid(&mut self, id: u16) {
        if let Some(w) = self.gscids.get_mut(usize::from(id / 64)) {
            *w &= !(1u64 << (id % 64));
        }
    }

    fn entry(&self, device_id: u32) -> Result<usize, usize> {
        self.by_device
            .binary_search_by_key(&device_id, |e| e.device)
    }

    fn set_st(&mut self, device_id: u32, id: DomainId, st: DevSt) {
        if let Ok(i) = self.entry(device_id) {
            if let Some(e) = self.by_device.get_mut(i).filter(|e| e.id == id) {
                e.st = st;
            }
        }
    }

    fn forget(&mut self, device_id: u32, id: DomainId) {
        if let Ok(i) = self.entry(device_id) {
            if self.by_device.get(i).is_some_and(|e| e.id == id) {
                self.by_device.remove(i);
            }
        }
    }

    /// The live domain of a device (reserved by a create, attached or detaching).
    pub fn domain_of(&self, device_id: u32) -> Option<DomainId> {
        self.by_device
            .get(self.entry(device_id).ok()?)
            .map(|e| e.id)
    }

    /// Is the live domain of `device_id` one whose destruction has begun (so a new domain of the device waits for it, ODV1)?
    pub fn destroying_on(&self, device_id: u32) -> bool {
        self.entry(device_id)
            .ok()
            .and_then(|i| self.by_device.get(i))
            .is_some_and(|e| e.st == DevSt::Detaching)
    }

    /// Give slot `s` back (its domain went: the generation moved on), unless its generations are spent (`gen` the slot's new one).
    fn free_slot(&mut self, s: u32, gen: u32) {
        if gen < u32::MAX {
            // (the room was reserved when the slot was made: no allocation)
            self.free.push(s);
        }
    }

    // ---- the command queue ----------------------------------------------------------------------------------------------

    /// Read the IOMMU's head; false if it is out of range (an IOMMU that misbehaves).
    fn refresh<R: Regs>(&mut self, regs: &mut R) -> bool {
        let head = regs.read32(regs::CQH);
        self.cmdq.completed(head).is_ok()
    }

    /// Has the IOMMU passed `t`, as last read under the lock?
    fn done(&self, t: Ticket) -> bool {
        #[cfg(feature = "fault-iommu-skip-inval")]
        if t.0 == SKIPPED {
            return true;
        }
        t.0 != NO_TICKET && self.cmdq.is_done(t.0)
    }

    /// Queue `cmds` and a fence (with PR and PW) and tell the IOMMU; the fence's ticket. A queue without room for all of them (after reading the head
    /// again) takes none, and the ticket says so (`Fence::Unqueued`): the waiter queues them again.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: outstanding < entries (one slot is always free), so the room is not negative; cmds has at most INVAL_PAGES + 2 commands
    fn submit<M: PhysMem64, R: Regs>(
        &mut self,
        mem: &M,
        regs: &mut R,
        cmds: &[Command],
        sh: &IoShared,
    ) -> Ticket {
        let Some(fence) = Command::iofence_c(None) else {
            return Ticket(NO_TICKET);
        };
        self.refresh(regs);
        let room = u64::from(self.cmdq.entries()) - 1 - self.cmdq.outstanding();
        if room < cmds.len() as u64 + 1 {
            self.queue_stuck = self.queue_stuck.saturating_add(1);
            return Ticket(NO_TICKET);
        }
        let mut tail = self.cmdq.tail();
        for c in cmds.iter().chain(core::iter::once(&fence)) {
            if let Ok(t) = self.cmdq.push(mem, *c) {
                tail = t;
            }
        }
        regs.write32(regs::CQT, tail);
        add(&sh.commands, cmds.len() as u64 + 1);
        Ticket(self.cmdq.ticket())
    }

    /// Queue the kernel's own commands (the boot invalidation, the self-test's) and a fence through the unit's queue, the only writer of the command queue: the
    /// fence's ticket, for a look ([`IoShared::fence_look`], `Fence::Unqueued` when the queue had no room). Publish `PUSHED` before the lock goes.
    pub fn queue<M: PhysMem64, R: Regs>(
        &mut self,
        mem: &M,
        regs: &mut R,
        cmds: &[Command],
        sh: &IoShared,
    ) -> Ticket {
        self.submit(mem, regs, cmds, sh)
    }

    /// The device directory, for the kernel's self-test (a context for a device id beyond every id a device has: no domain names it) and its frame count.
    pub fn directory(&mut self) -> &mut Ddt {
        &mut self.ddt
    }

    /// Poll a fence under the lock (exact: the head read now). The kernel's waits look with no lock ([`IoShared::fence_look`]); the host tests poll here.
    pub fn poll<R: Regs>(&mut self, regs: &mut R, t: Ticket) -> Fence {
        if t.0 == NO_TICKET {
            return Fence::Unqueued;
        }
        #[cfg(feature = "fault-iommu-skip-inval")]
        if t.0 == SKIPPED {
            return Fence::Done;
        }
        if !self.refresh(regs) {
            return Fence::Failed;
        }
        if self.cmdq.is_done(t.0) {
            return Fence::Done;
        }
        if Cqcsr(regs.read32(regs::CQCSR)).failed() {
            Fence::Failed
        } else {
            Fence::Waiting
        }
    }

    /// The state of `device_id` in the directory.
    pub fn device_state<M: PhysMem64>(&self, mem: &M, device_id: u32) -> DeviceState {
        match self.ddt.get(mem, device_id) {
            Some(w) if w[0] & 1 != 0 && w[0] & (1 << 4) != 0 => DeviceState::Quarantined,
            Some(w) if w[0] & 1 != 0 => DeviceState::Attached,
            _ => DeviceState::Unclaimed,
        }
    }

    /// Queue the invalidation of the whole directory and a fence for the dead directory pages (a later fence covers earlier pages too: fences complete in
    /// order). Allocates nothing; a full queue leaves the ticket unqueued for the next create to retry.
    fn queue_dir_dead<M: PhysMem64, R: Regs>(&mut self, mem: &M, regs: &mut R, sh: &IoShared) {
        self.dir_dead_ticket = self.submit(mem, regs, &[Command::iodir_inval_ddt(None)], sh);
    }

    /// Free the dead directory pages once their fence is done (or queue it, if it found the queue full).
    fn free_dir_dead<M: PhysMem64, R: Regs, F: TableFrames>(
        &mut self,
        mem: &M,
        regs: &mut R,
        frames: &mut F,
        sh: &IoShared,
    ) {
        if self.dir_dead.n == 0 {
            return;
        }
        if self.dir_dead_ticket.0 == NO_TICKET {
            self.queue_dir_dead(mem, regs, sh);
            return;
        }
        self.refresh(regs);
        if self.done(self.dir_dead_ticket) {
            self.dir_dead.free_all(mem, frames);
        }
    }

    /// Keep a list of leaked records for good (a list of lists, linked through the heads' `left`: constant work).
    fn leak_list(&mut self, mut head: FBox<Mapping>) {
        head.left = self.leaked.take();
        self.leaked = Some(head);
    }

    /// A record from the fault queue (7.1), the unit's half (one hold of `IOMMU`): counted; the domain of its device if one is attached (a quarantined, reserved
    /// or detaching device's faults reach no ring); and whether the console line is due, at most `FAULT_LINES_PER_SECOND` per second of the `time` counter
    /// (`now`, `freq` ticks a second). The record is stored by [`Io::fault_store`] under the domain's own lock after this hold ends (P19).
    pub fn fault_lookup(
        &mut self,
        rec: &FaultRecord,
        now: u64,
        freq: u64,
    ) -> (Option<DomainId>, bool) {
        self.faults = self.faults.saturating_add(1);
        self.last_fault = Some((rec.device_id, rec.iotval, rec.cause));
        let domain = self
            .entry(rec.device_id)
            .ok()
            .and_then(|i| self.by_device.get(i))
            .filter(|e| e.st == DevSt::Attached)
            .map(|e| e.id);
        if now.saturating_sub(self.window_start) >= freq || now < self.window_start {
            self.window_start = now;
            self.window_lines = 0;
        }
        let print = self.window_lines < FAULT_LINES_PER_SECOND;
        if print {
            self.window_lines = self.window_lines.saturating_add(1);
        } else {
            self.faults_unprinted = self.faults_unprinted.saturating_add(1);
        }
        (domain, print)
    }

    /// `destroy`'s write of the device's context to the quarantine state (a frame of its own: KT13).
    #[inline(never)]
    fn quarantine_device<M: PhysMem64>(&mut self, mem: &M, device: u32) {
        let quarantine = self.quarantine;
        let mut chain = Chain::default();
        let mut na = NoAlloc {
            mem,
            chain: &mut chain,
        };
        // (the device's directory pages exist: writing a valid context over a valid one allocates and frees nothing)
        if self
            .ddt
            .set(mem, &mut na, device, &DeviceContext::deny(quarantine))
            .is_err()
        {
            self.ddt.clear(mem, &mut na, device);
        }
        debug_assert_eq!(chain.n, 0, "a quarantine write freed no directory page");
    }

    /// `create`'s first hold (P10): the device's id checked and **reserved** in the index (a second create for it is refused here), a slot (its chunk published
    /// if need be), a soft-context id and the new domain's treap seed. On a failure nothing is kept.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: made < max_slots <= 2^16 when a slot is made
    fn reserve<D: DomDir, M: PhysMem64, R: Regs, F: TableFrames>(
        &mut self,
        dir: &D,
        sh: &IoShared,
        (mem, regs, frames): (&M, &mut R, &mut F),
        device_id: u32,
    ) -> Result<(u32, DomainId, u16, u64), IoError> {
        if device_id
            .checked_shr(device_id_bits(self.ddt.levels(), self.ddt.format()))
            .unwrap_or(0)
            != 0
        {
            return Err(IoError::InvalidArgs);
        }
        let Err(at) = self.entry(device_id) else {
            return Err(IoError::BadState);
        };
        self.free_dir_dead(mem, regs, frames, sh);
        self.by_device
            .try_reserve(1)
            .map_err(|_| IoError::NoMemory)?;
        let s = match self.free.pop() {
            Some(s) => s,
            None => {
                if self.made >= self.max_slots {
                    return Err(IoError::NoMemory);
                }
                let s = self.made;
                // (room for every slot's free entry, the new one included, so a later free allocates nothing: IOMMU-SPEC 6.5)
                let want = (self.made as usize)
                    .saturating_add(1)
                    .saturating_sub(self.free.len());
                if self.free.try_reserve(want).is_err() || !dir.publish(s) {
                    return Err(IoError::NoMemory);
                }
                self.made += 1;
                sh.slots.store(u64::from(self.made), Ordering::SeqCst);
                s
            }
        };
        let Some(gscid) = self.alloc_gscid() else {
            self.free.push(s);
            return Err(IoError::NoMemory);
        };
        let gen = dir.cell(s).map_or(0, |c| c.gen.load(Ordering::Acquire));
        let id = DomainId((u64::from(gen) << 32) | (u64::from(s) + 1));
        self.by_device.insert(
            at,
            DevEntry {
                device: device_id,
                id,
                st: DevSt::Reserved,
            },
        );
        Ok((s, id, gscid, next_prio(&mut self.prio_state)))
    }

    /// Undo `reserve` (a create that failed before its domain was attached): the reservation, the slot and the soft-context id, in one hold.
    fn unreserve(&mut self, device_id: u32, id: DomainId, s: u32, gscid: u16) {
        self.forget(device_id, id);
        self.free.push(s);
        self.free_gscid(gscid);
    }
}

impl Drop for IoUnit {
    fn drop(&mut self) {
        // (only the host tests drop a unit; long lists are dropped one record at a time, never by recursion)
        while let Some(mut head) = self.leaked.take() {
            self.leaked = head.left.take();
            let mut l = Some(head);
            drop_list(&mut l);
        }
        while let Some(mut d) = self.leaked_domains.take() {
            self.leaked_domains = d.next.take();
        }
    }
}

impl Drop for Domain {
    fn drop(&mut self) {
        // (a long list is dropped one record at a time, never by recursion: a domain dropped with its records, the host tests' or a leaked one)
        drop_list(&mut self.pending);
        drop_list(&mut self.leaked);
        let mut l = None;
        flatten(self.live.take(), &mut l);
        drop_list(&mut l);
    }
}

/// The store as a step sees it (ODV4): the slots' directory and the shared words (no lock), and the unit's lock as `unit` reaches it. Each method is **one hold
/// of its domain's `IODOM`** (with `IOMMU` taken inside it only to submit or for the unit's own state), or one hold of `IOMMU` alone for a unit step; nothing
/// is held when a method returns, and a method never takes two domains' locks.
pub struct Io<'a, D: DomDir, R: Regs> {
    pub dir: &'a D,
    pub sh: &'a IoShared,
    pub unit: &'a mut dyn UnitAt<R>,
}

/// What a step under a domain's lock reaches besides the domain: the unit (taken at the first reach) and the shared words.
struct Ctx<'c, R: Regs> {
    unit: &'c mut dyn UnitAt<R>,
    sh: &'c IoShared,
}

impl<R: Regs> Ctx<'_, R> {
    fn submit<M: PhysMem64>(&mut self, mem: &M, cmds: &[Command]) -> Ticket {
        let (u, r) = self.unit.get();
        u.submit(mem, r, cmds, self.sh)
    }

    /// Has the IOMMU passed `t`? A waiter that saw it done with no lock has left the count behind it, so this takes no `IOMMU` then; otherwise the unit's
    /// own reading (exact as of its last read under the lock).
    fn done(&mut self, t: Ticket) -> bool {
        #[cfg(feature = "fault-iommu-skip-inval")]
        if t.0 == SKIPPED {
            return true;
        }
        if t.0 == NO_TICKET {
            return false;
        }
        get(&self.sh.seen) >= t.0 || self.unit.get().0.done(t)
    }
}

impl<'a, D: DomDir, R: Regs> Io<'a, D, R> {
    /// Domain `d`'s cell, if its slot's generation is still `d`'s (no lock).
    fn cell(&self, d: DomainId) -> Option<(u32, &'a DomainCell<D::L>)> {
        let s = u32::try_from((d.0 & 0xffff_ffff).checked_sub(1)?).ok()?;
        let c = self.dir.cell(s)?;
        (u64::from(c.gen.load(Ordering::Acquire)) == d.0 >> 32).then_some((s, c))
    }

    /// One hold of `IODOM(d)`: `f` on the domain if it is still `d`'s, with the unit reachable inside; the unit is let go before the domain's lock. `Err(a)`
    /// when the domain is gone.
    fn with<A, T>(
        &mut self,
        d: DomainId,
        a: A,
        f: impl FnOnce(&mut Domain, &mut Ctx<'_, R>, A) -> T,
    ) -> Result<T, A> {
        let Some((_, cell)) = self.cell(d) else {
            return Err(a);
        };
        let mut g = cell.dom.lock();
        if u64::from(cell.gen.load(Ordering::Relaxed)) != d.0 >> 32 {
            return Err(a);
        }
        let Some(dom) = g.0.as_deref_mut() else {
            return Err(a);
        };
        let mut cx = Ctx {
            unit: &mut *self.unit,
            sh: self.sh,
        };
        let r = f(dom, &mut cx, a);
        self.unit.let_go();
        drop(g);
        Ok(r)
    }

    /// [`Io::with`] for a step that reads.
    fn read<T>(&mut self, d: DomainId, f: impl FnOnce(&Domain) -> T) -> Option<T> {
        self.with(d, (), |dom, _, ()| f(dom)).ok()
    }

    /// One hold of `IOMMU` alone (a step of the unit's).
    fn unit_step<T>(&mut self, f: impl FnOnce(&mut IoUnit, &mut R, &IoShared) -> T) -> T {
        let (u, r) = self.unit.get();
        let t = f(u, r, self.sh);
        self.unit.let_go();
        t
    }

    /// Take the domain out of slot `s` (under its lock, `g`): the slot's next generation never matches the old id. The new generation.
    fn take_out(cell: &DomainCell<D::L>, g: &mut DomSlot) -> Option<(FBox<Domain>, u32)> {
        let dom = g.0.take()?;
        let gen = cell.gen.load(Ordering::Relaxed);
        let next = gen.saturating_add(1);
        cell.gen.store(next, Ordering::Release);
        Some((dom, next))
    }

    pub fn stats(&mut self) -> IoStats {
        let mut s = self.sh.stats();
        self.unit_step(|u, _, _| u.stats_into(&mut s));
        s
    }

    /// A look at fence `t` **under the unit's lock** (exact: the head read now). The waits look with no lock (`IoShared::fence_look`); this is the old look,
    /// kept for the negative control of `ksys`'s lock counts (`fault-fence-look-locked`) and the kernel's self-check.
    pub fn poll(&mut self, t: Ticket) -> Fence {
        self.unit_step(|u, r, _| u.poll(r, t))
    }

    // ---- the unit's index (IOMMU) -------------------------------------------------------------------------------------------

    pub fn domain_of(&mut self, device_id: u32) -> Option<DomainId> {
        self.unit_step(|u, _, _| u.domain_of(device_id))
    }

    pub fn destroying_on(&mut self, device_id: u32) -> bool {
        self.unit_step(|u, _, _| u.destroying_on(device_id))
    }

    pub fn device_state<M: PhysMem64>(&mut self, mem: &M, device_id: u32) -> DeviceState {
        self.unit_step(|u, _, _| u.device_state(mem, device_id))
    }

    // ---- reads (IODOM) ------------------------------------------------------------------------------------------------------

    /// The physical address of domain `d`'s MSI page table (a test reads the entries the IOMMU walks, IOMMU7).
    pub fn msi_root(&mut self, d: DomainId) -> Option<u64> {
        self.read(d, |dom| dom.msi.root())
    }

    /// The domain's job, while it is in the store (see `IoDomains::job_of`).
    pub fn job_of(&mut self, d: DomainId) -> Option<JobId> {
        self.read(d, |dom| dom.job)
    }

    pub fn device_of(&mut self, d: DomainId) -> Option<u32> {
        self.read(d, |dom| dom.device)
    }

    pub fn gscid_of(&mut self, d: DomainId) -> Option<u16> {
        self.read(d, |dom| dom.gscid)
    }

    /// Live mappings, pending ones and leaked ones of a domain.
    pub fn counts(&mut self, d: DomainId) -> Option<(u64, u64, u64)> {
        self.read(d, counts_of)
    }

    /// The domain's table frames (the root not counted, nor the frames detached onto records), and the pages of its live, pending and leaked mappings.
    pub fn usage(&mut self, d: DomainId) -> Option<(u64, u64)> {
        self.read(d, |dom| (dom.tables, dom.io_pages))
    }

    /// The live mapping at `io_address`: (pages, VMO, VMO page, access).
    pub fn mapping_at(
        &mut self,
        d: DomainId,
        io_address: u64,
    ) -> Option<(u64, VmoRef, u64, Access)> {
        self.read(d, |dom| mapping_of(dom, io_address)).flatten()
    }

    /// The name the domain's object was given (`set_tag`), while the domain is in the store.
    pub fn tag_of(&mut self, d: DomainId) -> Option<[u64; 2]> {
        self.read(d, |dom| dom.tag)
    }

    /// Name the domain for its faults (`FaultOutcome::tag`): the kernel stores its object's id. False if the domain is gone.
    pub fn set_tag(&mut self, d: DomainId, tag: [u64; 2]) -> bool {
        self.with(d, (), |dom, _, ()| dom.tag = tag).is_ok()
    }

    /// The records ever added to the domain's ring (0: none, or the domain is gone): the sequence number of the DEVICE_FAULT signal (ODV2, P11).
    pub fn fault_seq(&mut self, d: DomainId) -> u64 {
        self.read(d, |dom| dom.added).unwrap_or(0)
    }

    /// `iodomain_fault_read` (7.4), one hold of `IODOM` (no `IOMMU`): the oldest unread record of the domain's ring, with the faults dropped since the previous
    /// successful read (reset by this one). `Ok(None)` when the ring is empty (SHOULD_WAIT; the count is kept). `BadState` once the domain is gone.
    pub fn fault_read(&mut self, d: DomainId) -> Result<Option<FaultRead>, IoError> {
        self.with(d, (), |dom, _, ()| dom.read_fault())
            .map_err(|()| IoError::BadState)
    }

    /// Name the domain for its faults and read its ring's count (`iodomain_create`: the tag and the signal's number in one hold of `IODOM`, no `IOMMU`). 0 if the
    /// domain is gone.
    pub fn tag_fault_seq(&mut self, d: DomainId, tag: [u64; 2]) -> u64 {
        self.with(d, (), |dom, _, ()| {
            dom.tag = tag;
            dom.added
        })
        .unwrap_or(0)
    }

    /// [`Io::fault_read`] and the records ever added as of it, in the same hold of `IODOM` (P11): `(None, added)` when the ring is empty, `(None, 0)` when the
    /// domain is gone.
    pub fn fault_read_seen(&mut self, d: DomainId) -> (Option<FaultRead>, u64) {
        self.with(d, (), |dom, _, ()| {
            let r = dom.read_fault();
            (r, r.map_or(dom.added, |r| r.seen))
        })
        .unwrap_or((None, 0))
    }

    /// The fault's second hold (P19), `IODOM(d)` after the unit's `fault_lookup`: the record into the domain's ring if the slot is still `d`'s and the domain is
    /// attached; its number (`added`) and the domain's tag. `None`: the domain went or began its destruction between the two holds, and the record is dropped
    /// (the caller counts it, as a record for a device with no live domain is not stored: IOMMU-SPEC 7.4).
    pub fn fault_store(&mut self, d: DomainId, rec: FaultRecord) -> Option<(u64, [u64; 2])> {
        self.with(d, (), |dom, _, ()| {
            // (`fault-fault-store-any-state`, the negative control of `iodomain_cells`: the state is not looked at again under the domain's lock)
            let attached =
                cfg!(feature = "fault-fault-store-any-state") || dom.state == State::Attached;
            attached.then(|| {
                dom.store_fault(rec);
                (dom.added, dom.tag)
            })
        })
        .ok()
        .flatten()
    }

    /// The records stored in domain `d`'s ring while it was not attached (always 0: P19's oracle in the concurrency model), and whether it is attached now.
    #[doc(hidden)]
    pub fn fault_audit(&mut self, d: DomainId) -> Option<(u64, bool)> {
        self.read(d, |dom| (dom.stored_detached, dom.state == State::Attached))
    }

    /// Both holds of a fault (the façade's and the host tests': the kernel's handler drains the record from the queue in the first).
    pub fn fault(&mut self, rec: FaultRecord, now: u64, freq: u64) -> FaultOutcome {
        let (d, print) = self.unit_step(|u, _, _| u.fault_lookup(&rec, now, freq));
        let stored = d.and_then(|d| Some((d, self.fault_store(d, rec)?)));
        FaultOutcome {
            domain: stored.map(|(d, _)| d),
            print,
            tag: stored.map(|(_, (_, t))| t),
            seq: stored.map_or(0, |(_, (s, _))| s),
        }
    }

    // ---- create (IOMMU, then IODOM with IOMMU inside) ------------------------------------------------------------------------

    /// A domain for `device_id`, paid for by `job` (the caller has charged `DOMAIN_BYTES` and holds a use for it: `charge_create`): an empty page table, an empty
    /// MSI page table, the interrupt window reserved in the allocator, a soft-context id; the device's context is written `translate` (from Unclaimed or
    /// Quarantined: one side of every change is a deny state) and the directory invalidation and a fence are queued. On any error nothing is left behind and
    /// the device's state is unchanged.
    ///
    /// Two holds of `IOMMU` (an administrative call, owner answer 8): the first reserves the device, a slot, a soft-context id and the domain's seed (P10); the
    /// domain's frames and records are made with no lock; then `IODOM` of the slot, the domain placed in it, and `IOMMU` inside for the directory's context and
    /// its fence. A failure after the reservation removes it (and frees the slot and the soft-context id) in one hold of the unit.
    pub fn create<M: PhysMem64, F: IoFrames>(
        &mut self,
        mem: &M,
        frames: &mut F,
        device_id: u32,
        job: JobId,
    ) -> Result<(DomainId, Ticket), IoError> {
        let r = self.create_reserve(mem, frames, device_id)?;
        self.create_finish(mem, frames, r, job)
    }

    /// `create`'s first hold of `IOMMU` (P10): the device's id checked and **reserved** in the unit's index (a second create for it is refused here), a slot (its
    /// chunk published if need be), a soft-context id and the domain's seed. The caller charges the job after it (the errors' order: the device's state before
    /// the charge) and then finishes ([`Io::create_finish`]) or gives the reservation back ([`Io::create_undo`]).
    pub fn create_reserve<M: PhysMem64, F: TableFrames>(
        &mut self,
        mem: &M,
        frames: &mut F,
        device_id: u32,
    ) -> Result<Reserved, IoError> {
        let (dir, sh) = (self.dir, self.sh);
        let (u, r) = self.unit.get();
        let x = u.reserve(dir, sh, (mem, r, frames), device_id);
        self.unit.let_go();
        let (slot, id, gscid, seed) = x?;
        Ok(Reserved {
            device: device_id,
            slot,
            id,
            gscid,
            seed,
        })
    }

    /// A reservation given back (the charge failed): one hold of `IOMMU`.
    pub fn create_undo(&mut self, r: Reserved) {
        self.unit_step(|u, _, _| u.unreserve(r.device, r.id, r.slot, r.gscid));
    }

    /// `create` after the reservation: the domain's frames and records made with no lock, then `IODOM` of the slot with `IOMMU` inside it for the directory's
    /// context and its fence (`create_attach`). On a failure the reservation is given back (in one hold of the unit) and nothing is kept.
    pub fn create_finish<M: PhysMem64, F: IoFrames>(
        &mut self,
        mem: &M,
        frames: &mut F,
        r: Reserved,
        job: JobId,
    ) -> Result<(DomainId, Ticket), IoError> {
        let built = match build_domain(mem, frames, (r.device, job, r.gscid, r.seed)) {
            Ok(x) => x,
            Err(e) => {
                self.create_undo(r);
                return Err(e);
            }
        };
        self.create_attach(mem, frames, (r.device, r.slot, r.id, r.gscid), built)
    }

    /// `create`'s second hold: `IODOM` of the reserved slot, the domain placed in it, and `IOMMU` inside for the directory's context and its fence (or, on a
    /// failure, the reservation undone in that one hold of the unit). A frame of its own (KT13).
    #[inline(never)]
    fn create_attach<M: PhysMem64, F: IoFrames>(
        &mut self,
        mem: &M,
        frames: &mut F,
        (device_id, s, id, gscid): (u32, u32, DomainId, u16),
        (dom, ctx_root, root, msi_pa): (FBox<Domain>, TableRoot, u64, u64),
    ) -> Result<(DomainId, Ticket), IoError> {
        let (dir, sh) = (self.dir, self.sh);
        let Some(cell) = dir.cell(s) else {
            // (not reached: the reservation published the slot's chunk)
            drop(dom);
            frames.free_msi(msi_pa);
            frames.free_root(root);
            self.unit_step(|u, _, _| u.unreserve(device_id, id, s, gscid));
            return Err(IoError::NoMemory);
        };
        let (attached, failed) = self.place(
            mem,
            frames,
            cell,
            (device_id, s, id, gscid),
            (dom, ctx_root),
        );
        match attached {
            Ok(ticket) => {
                add(&sh.domains, 1);
                Ok((id, ticket))
            }
            Err(e) => {
                drop(failed);
                frames.free_msi(msi_pa);
                frames.free_root(root);
                Err(e)
            }
        }
    }

    /// `create_attach`'s hold: `IODOM` of slot `s`, the domain placed, `IOMMU` inside it (the directory's context, or the reservation undone). What the attach
    /// gave, and the domain back on a failure. A frame of its own (KT13).
    #[inline(never)]
    #[allow(clippy::type_complexity)]
    fn place<M: PhysMem64, F: IoFrames>(
        &mut self,
        mem: &M,
        frames: &mut F,
        cell: &'a DomainCell<D::L>,
        (device_id, s, id, gscid): (u32, u32, DomainId, u16),
        (dom, ctx_root): (FBox<Domain>, TableRoot),
    ) -> (Result<Ticket, IoError>, Option<FBox<Domain>>) {
        let sh = self.sh;
        let mut g = cell.dom.lock();
        debug_assert!(g.0.is_none(), "a reserved slot is empty");
        g.0 = Some(dom);
        let r = {
            let (u, r) = self.unit.get();
            let a = attach_domain(u, sh, mem, r, frames, device_id, (ctx_root, g.0.as_deref()));
            match a {
                Ok(_) => {
                    u.set_st(device_id, id, DevSt::Attached);
                    (a, None)
                }
                Err(_) => {
                    // (the reservation, the slot and the soft-context id in this one hold of the unit; the slot's generation moves on)
                    let out = Self::take_out(cell, &mut g);
                    u.forget(device_id, id);
                    u.free_slot(s, out.as_ref().map_or(u32::MAX, |x| x.1));
                    u.free_gscid(gscid);
                    (a, out.map(|x| x.0))
                }
            }
        };
        self.unit.let_go();
        drop(g);
        r
    }

    // ---- map ------------------------------------------------------------------------------------------------------------

    /// The first hold of a map (OD168 point a): reserve the lowest free range of the record's length in the domain's window. The range stays reserved (never
    /// handed out) through the steps; the record is not published until the last one. One hold of `IODOM`; allocates nothing. A range that goes into chunks
    /// of the allocator not made yet answers `MapFailed::NeedChunks` (nothing changed): see [`Io::map_begin_with`].
    pub fn map_begin(&mut self, d: DomainId, rec: Record) -> Result<MapCursor, MapFailed> {
        self.map_begin_in(d, rec, &mut Spare::empty())
    }

    /// `map_begin` with the chunks and groups the range may need made ahead (`Iova::spare_need`, made outside every lock by the caller that was told `NeedChunks`): the
    /// hold takes what the range needs from `spare` and allocates nothing. A range that now fits the chunks made (another map's in between) takes none. What was
    /// taken is `spare.used()`; the rest is freed by the caller after the hold. It answers `NeedChunks` again only for a spare smaller than `spare_need`
    /// (`debug_assert`ed: nothing another call does in between makes the run need more chunks than `spare_need` of its length).
    pub fn map_begin_with(
        &mut self,
        d: DomainId,
        rec: Record,
        spare: &mut Spare,
    ) -> Result<MapCursor, MapFailed> {
        self.map_begin_in(d, rec, spare)
    }

    fn map_begin_in(
        &mut self,
        d: DomainId,
        rec: Record,
        spare: &mut Spare,
    ) -> Result<MapCursor, MapFailed> {
        let rec = rec.0;
        if rec.pages == 0 {
            return Err(MapFailed::Refused(IoError::InvalidArgs, Record(rec)));
        }
        let abandons = get(&self.sh.abandons);
        match self.with(d, rec, |dom, _, mut rec| {
            if dom.state != State::Attached || dom.iopt.is_none() {
                return Err(MapFailed::Refused(IoError::BadState, Record(rec)));
            }
            let page = match dom.iova.alloc_with(rec.pages, spare) {
                Ok(page) => page,
                Err(AllocError::NeedChunks) => return Err(MapFailed::NeedChunks(Record(rec))),
                Err(_) => return Err(MapFailed::Refused(IoError::NoMemory, Record(rec))),
            };
            rec.page = page;
            rec.cleared = 0;
            rec.prio = next_prio(&mut dom.prio_state);
            Ok(MapCursor {
                domain: d,
                job: dom.job,
                rec,
                written: 0,
                allocs: 0,
                back: None,
                abandons,
            })
        }) {
            Ok(r) => r,
            Err(rec) => Err(MapFailed::Refused(IoError::BadState, Record(rec))),
        }
    }

    /// One more step of a map, one hold of `IODOM` (OD168 points a and c; `IOMMU` inside only at the last write or the end of a roll-back, to queue the
    /// invalidation and the fence): see `IoDomains::map_step`.
    pub fn map_step<M: PhysMem64, F: TableFrames>(
        &mut self,
        mem: &M,
        frames: &mut F,
        cur: MapCursor,
        pfns: &[Pfn],
    ) -> MapStep {
        let d = cur.domain;
        match self.with(d, cur, |dom, cx, mut cur| {
            if dom.state != State::Attached && cur.back.is_none() {
                cur.back = Some(IoError::BadState);
                cur.rec.cleared = 0;
            }
            if dom.iopt.is_none() {
                // (not reached: a domain in the store keeps its table until its destruction completes)
                cur.back.get_or_insert(IoError::BadState);
                return MapStep::More(cur);
            }
            if cur.back.is_none() {
                map_write(dom, cx, mem, frames, cur, pfns)
            } else {
                map_back(dom, cx, mem, cur)
            }
        }) {
            Ok(s) => s,
            Err(cur) => self.map_gone(cur),
        }
    }

    /// A map step that found its domain gone (`map_step`).
    #[inline(never)]
    fn map_gone(&mut self, cur: MapCursor) -> MapStep {
        let tables = cur.allocs;
        if get(&self.sh.abandons) != cur.abandons {
            // a destruction was abandoned since the map began, perhaps this domain's: its tables may still be walked, so the record keeps its hold for good
            // (counted as leaked, IO8). Only an IOMMU that has stopped completing fences gets here. (The abandon's count moved before the slot's generation:
            // a step that saw the generation change sees it.)
            let rec = cur.rec;
            let sh = self.sh;
            add(&sh.holds_leaked, 1);
            add(&sh.pages_leaked, rec.pages);
            add(&sh.tables_leaked, rec.chain.n);
            self.unit_step(|u, _, _| u.leak_list(rec));
            return MapStep::Failed(MapFailed::Leaked { tables });
        }
        // the destruction completed: its fence covered every leaf this map wrote, and its tables went with it
        MapStep::Failed(MapFailed::Dropped {
            released: Released {
                rec: cur.rec,
                job: cur.job,
            },
            tables,
        })
    }

    // ---- queueing again (a fence that found the queue full: `Fence::Unqueued`) ----------------------------------------------

    /// Queue a create's commands again (`t` is its ticket, updated). `Done` if the domain is gone (nothing is left to wait for).
    pub fn requeue_create<M: PhysMem64>(&mut self, mem: &M, d: DomainId, t: &mut Ticket) -> Fence {
        if t.0 != NO_TICKET {
            return Fence::Waiting;
        }
        self.with(d, t, |dom, cx, t| {
            let cmds = [
                Command::iodir_inval_ddt(Some(dom.device)),
                Command::iotinval_gvma(QUARANTINE_GSCID, None),
            ];
            requeued(cx.submit(mem, &cmds), t)
        })
        .unwrap_or(Fence::Done)
    }

    /// Queue a map's commands again (`m.ticket` updated). `Done` if the mapping is no longer live (an unmap or the domain's destruction has its own fence).
    pub fn requeue_map<M: PhysMem64>(&mut self, mem: &M, d: DomainId, m: &mut Mapped) -> Fence {
        if m.ticket.0 != NO_TICKET {
            return Fence::Waiting;
        }
        self.with(d, m, |dom, cx, m| {
            // (a domain that is being destroyed owes this map nothing, even before its quarantine is queued: the map's leaves were written in an earlier hold, and the
            // destruction's invalidation, a whole-domain one queued after them, is the fence that covers them: `a_map_not_queued_when_its_domain_is_destroyed_…`)
            if dom.state != State::Attached {
                return Fence::Done;
            }
            let Some((page, pages)) =
                find(&dom.live, m.iova >> PAGE_SHIFT).map(|r| (r.page, r.pages))
            else {
                return Fence::Done;
            };
            let (cmds, k) = inval_range(dom.gscid, page, pages);
            requeued(
                cx.submit(mem, cmds.get(..k).unwrap_or(&cmds)),
                &mut m.ticket,
            )
        })
        .unwrap_or(Fence::Done)
    }

    /// Queue an unmap's (or a roll-back's) commands again (`p`'s ticket and its record's updated). `Done` if the record is no longer pending (the domain's
    /// destruction took it: `complete` then gives `Ok(None)`).
    pub fn requeue_unmap<M: PhysMem64>(&mut self, mem: &M, p: &mut Pending) -> Fence {
        if p.ticket.0 != NO_TICKET {
            return Fence::Waiting;
        }
        self.with(p.domain, p, |dom, cx, p| {
            let gscid = dom.gscid;
            let (page, ticket) = (p.page, p.ticket.0);
            let Some(rec) = find_list_mut(&mut dom.pending, |m| {
                m.page == page && m.ticket == ticket && m.cleared == m.pages
            }) else {
                return Fence::Done;
            };
            let (cmds, k) = inval_for(gscid, rec);
            let n = cx.submit(mem, cmds.get(..k).unwrap_or(&cmds));
            if n.0 == NO_TICKET {
                return Fence::Unqueued;
            }
            rec.ticket = n.0;
            p.ticket = n;
            Fence::Waiting
        })
        .unwrap_or(Fence::Done)
    }

    /// Queue a destruction's commands again (`x`'s ticket and the domain's updated). `Done` if there is no such destruction any more.
    pub fn requeue_destroy<M: PhysMem64>(&mut self, mem: &M, x: &mut Destroying) -> Fence {
        if x.ticket.0 != NO_TICKET {
            return Fence::Waiting;
        }
        self.with(x.domain, x, |dom, cx, x| {
            if dom.state != State::Detaching || !dom.quarantined || dom.destroy_ticket != NO_TICKET
            {
                return Fence::Done;
            }
            let cmds = [
                Command::iodir_inval_ddt(Some(dom.device)),
                Command::iotinval_gvma(dom.gscid, None),
            ];
            let n = cx.submit(mem, &cmds);
            if n.0 == NO_TICKET {
                return Fence::Unqueued;
            }
            dom.destroy_ticket = n.0;
            x.ticket = n;
            Fence::Waiting
        })
        .unwrap_or(Fence::Done)
    }

    // ---- unmap ----------------------------------------------------------------------------------------------------------

    /// The first hold of an unmap (6.1 step 1, OD168), one hold of `IODOM`: exactly one live mapping leaves the index (no later call can name it), its range
    /// becomes pending (never handed out until `complete`) and its record joins the pending list, its leaves still to clear. Allocates nothing.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: mappings counts the index's records, and one is removed
    pub fn unmap_begin(
        &mut self,
        d: DomainId,
        io_address: u64,
        pages: u64,
    ) -> Result<Unmapping, IoError> {
        self.with(d, (), |dom, _, ()| {
            if dom.state != State::Attached {
                return Err(IoError::BadState);
            }
            if io_address & (PAGE_SIZE - 1) != 0 {
                return Err(IoError::InvalidArgs);
            }
            let page = io_address >> PAGE_SHIFT;
            if find(&dom.live, page).is_none_or(|m| m.pages != pages) {
                return Err(IoError::InvalidArgs);
            }
            let Some(mut rec) = remove(&mut dom.live, page) else {
                return Err(IoError::InvalidArgs);
            };
            dom.mappings -= 1;
            if dom.iova.release(page, pages).is_err() {
                debug_assert!(false, "a live mapping's range is live in the allocator");
            }
            rec.cleared = 0;
            rec.ticket = NO_TICKET;
            dom.push_pending(rec);
            Ok(Unmapping { domain: d, page })
        })
        .unwrap_or(Err(IoError::BadState))
    }

    /// One more hold of an unmap (`IODOM`, and `IOMMU` inside after the last clear): clear the next `RANGE_STEP` leaves; after the last, queue the invalidation
    /// (page-wise, or of the whole soft context if a table frame was freed: OD169) and a fence (`Queued`). A domain whose destruction has begun takes the record
    /// as it is (`Taken`, OD170). Allocates nothing.
    pub fn unmap_step<M: PhysMem64>(&mut self, mem: &M, u: Unmapping) -> UnmapStep {
        self.with(u.domain, u, |dom, cx, u| {
            // (a destruction in the middle of its holds, not yet quarantined, takes nothing: the unmap goes on, its record is the destruction's to release as any pending one)
            if dom.state == State::Detaching && dom.quarantined {
                return UnmapStep::Taken;
            }
            match unmap_rec_step(dom, mem, u.page) {
                // (not reached: only the destruction takes a pending record before its fence)
                None => UnmapStep::Taken,
                Some(None) => UnmapStep::More(u),
                Some(Some((cmds, n))) => unmap_queue(dom, cx, mem, u, &cmds, n),
            }
        })
        .unwrap_or(UnmapStep::Taken)
    }

    /// 6.1 step 3, once the fence has completed, one hold of `IODOM` (no `IOMMU` when the caller's look saw the fence done): the range becomes free and the
    /// record leaves the domain, to be settled by the caller with no lock held (step 4). `Ok(None)` when the domain's destruction already took the record (its
    /// own fence covered it). `NotDone` before the fence.
    pub fn complete(&mut self, p: &Pending) -> Result<Option<Released>, IoError> {
        self.with(p.domain, (), |dom, cx, ()| {
            if !find_list(&dom.pending, is_pending(p)) {
                return Ok(None);
            }
            if !cx.done(p.ticket) {
                return Err(IoError::NotDone);
            }
            let Some(rec) = dom.unlink_pending(is_pending(p)) else {
                return Ok(None);
            };
            if dom.iova.complete(rec.page, rec.pages).is_err() {
                debug_assert!(false, "a pending record's range is pending");
            }
            dom.io_pages = dom.io_pages.saturating_sub(rec.pages);
            sub(&cx.sh.io_pages, rec.pages);
            Ok(Some(Released { rec, job: dom.job }))
        })
        .unwrap_or(Ok(None))
    }

    /// The fence of `p` will not complete (6.4), one hold of `IODOM`: the record, with its hold and its detached tables, goes to the leaked list and is never
    /// released; its range stays pending for the life of the domain; its charges stay. Counted. False if there was nothing to abandon.
    pub fn abandon(&mut self, p: &Pending) -> bool {
        self.with(p.domain, (), |dom, cx, ()| {
            let Some(rec) = dom.unlink_pending(is_pending(p)) else {
                return false;
            };
            dom.leaks = true;
            let (pages, tables) = (rec.pages, rec.chain.n);
            dom.leaked_pages = dom.leaked_pages.saturating_add(pages);
            push(&mut dom.leaked, rec);
            let s = cx.sh;
            sub(&s.io_pages, pages);
            add(&s.fence_timeouts, 1);
            add(&s.holds_leaked, 1);
            add(&s.pages_leaked, pages);
            add(&s.tables_leaked, tables);
            true
        })
        .unwrap_or(false)
    }

    // ---- destroy --------------------------------------------------------------------------------------------------------

    /// 6.3 step 1, in holds (IOL5: IOMMU-SPEC 10.6 orders the steps, the enable bits cleared before the fence, and does not ask for one hold): [`Io::destroy_begin`]
    /// (the state becomes `Detaching`), [`Io::disable_step`] until no granted vector is left (at most `DISABLE_SLICE` vectors a hold; the lock is let go between
    /// holds), then [`Io::destroy_quarantine`] (the device's context to the quarantine state, the invalidations and a fence; the slot joins the device worker's
    /// set unless `claim`: the call that began it finishes it, `iodomain_destroy`). `None` if the domain is already being destroyed or gone. Allocates nothing.
    pub fn destroy<M: PhysMem64>(
        &mut self,
        mem: &M,
        d: DomainId,
        claim: bool,
    ) -> Option<Destroying> {
        if !self.destroy_begin(d, claim) {
            return None;
        }
        let mut cursor = 0u32;
        while self.disable_step(mem, d, &mut cursor) {}
        self.destroy_quarantine(mem, d)
    }

    /// Step 1's first hold (one hold of `IODOM(d)`, no `IOMMU`): the state becomes `Detaching`, so maps, grants and moves are refused from here on, and `claim` is
    /// recorded. False if the domain is already being destroyed or gone.
    pub fn destroy_begin(&mut self, d: DomainId, claim: bool) -> bool {
        self.with(d, (), |dom, _, ()| {
            if dom.state != State::Attached {
                return false;
            }
            dom.state = State::Detaching;
            dom.claimed |= claim;
            true
        })
        .unwrap_or(false)
    }

    /// Step 1's holds in the middle (one hold of `IODOM(d)`, no `IOMMU`): clear the enable bits of the next `DISABLE_SLICE` granted vectors at or after `*cursor`
    /// (10.6 step 2), and move the cursor past them. Whether a granted vector is left. (A revoking vector's enable bit is clear already, and its revoke cannot end while the domain is not attached.)
    pub fn disable_step<M: PhysMem64>(&mut self, mem: &M, d: DomainId, cursor: &mut u32) -> bool {
        let at = *cursor;
        let mut moved = at;
        let more = self
            .with(d, (), |dom, _, ()| {
                if dom.state != State::Detaching || dom.quarantined {
                    return false;
                }
                disable_vectors(dom, mem, &mut moved)
            })
            .unwrap_or(false);
        *cursor = moved;
        more
    }

    /// Step 1's last hold (one hold of `IODOM(d)` with `IOMMU` inside it once): write the device's context to the quarantine state, queue the directory invalidation,
    /// the invalidation of the domain's whole soft context (its translations and MSI entries) and a fence. `None` if the domain is not in the middle of a
    /// destruction that has no fence yet.
    pub fn destroy_quarantine<M: PhysMem64>(&mut self, mem: &M, d: DomainId) -> Option<Destroying> {
        let s = u32::try_from((d.0 & 0xffff_ffff).checked_sub(1)?).ok()?;
        self.with(d, (), |dom, cx, ()| {
            if dom.state != State::Detaching || dom.quarantined {
                return None;
            }
            let (device, gscid) = (dom.device, dom.gscid);
            let (u, r) = cx.unit.get();
            u.quarantine_device(mem, device);
            u.set_st(device, d, DevSt::Detaching);
            let cmds = [
                Command::iodir_inval_ddt(Some(device)),
                Command::iotinval_gvma(gscid, None),
            ];
            let ticket = u.submit(mem, r, &cmds, cx.sh);
            dom.destroy_ticket = ticket.0;
            dom.quarantined = true;
            add(&cx.sh.detaching, 1);
            if !dom.claimed {
                // (a bit already set is a stale one of an earlier domain of the slot: harmless, `next_detaching` looks under the lock)
                let _ = cx.sh.dying.set(s as usize);
            }
            Some(Destroying { domain: d, ticket })
        })
        .ok()
        .flatten()
    }

    /// The destruction of `d` is the caller's to finish (`iodomain_destroy`, which waits for the fence and releases the records itself): the device worker's
    /// [`Io::next_detaching`] does not offer it. False if the domain is gone.
    pub fn claim(&mut self, d: DomainId) -> bool {
        self.with(d, (), |dom, _, ()| dom.claimed = true).is_ok()
    }

    /// Would `destroy_complete(x)` take the domain now (its fence done, and the destruction still the domain's)? The kernel ends the domain's vector routes
    /// first (IOMMU7, 10.6 step 4), in the same section.
    pub fn destroy_done(&mut self, x: &Destroying) -> bool {
        self.with(x.domain, (), |dom, cx, ()| {
            dom.state == State::Detaching && dom.destroy_ticket == x.ticket.0 && cx.done(x.ticket)
        })
        .unwrap_or(false)
    }

    /// 6.3 steps 2 to 4, once the fence has completed: the domain leaves its slot (one hold of `IODOM`, the slot's generation moved on) with every table frame
    /// and its mappings (live, pending ones whose waiters have not completed them, and ones being unmapped in steps: this fence covers them all), and `IOMMU`
    /// once inside it to free the soft-context id and the slot and to remove the device from the index. Mappings whose own fence was abandoned stay leaked.
    /// Constant work: the tables and the records are released by the caller from the [`Detached`] with no lock held, a step at a time (OD168). `NotDone` before
    /// the fence; `Ok(None)` if there is nothing (another caller completed or abandoned it). Allocates nothing. With the domain's tag.
    pub fn destroy_complete(&mut self, x: &Destroying) -> Result<Option<Detached>, IoError> {
        self.destroy_take(x).map(|t| t.map(|(det, _)| det))
    }

    /// [`Io::destroy_complete`], with the domain's tag (the kernel raises TERMINATED on the object it names).
    pub fn destroy_take(
        &mut self,
        x: &Destroying,
    ) -> Result<Option<(Detached, [u64; 2])>, IoError> {
        let Some((s, cell)) = self.cell(x.domain) else {
            return Ok(None);
        };
        let mut g = cell.dom.lock();
        let ok = u64::from(cell.gen.load(Ordering::Relaxed)) == x.domain.0 >> 32
            && g.0.as_deref().is_some_and(|dom| {
                dom.state == State::Detaching && dom.destroy_ticket == x.ticket.0
            });
        if !ok {
            return Ok(None);
        }
        let done = {
            let mut cx = Ctx {
                unit: &mut *self.unit,
                sh: self.sh,
            };
            cx.done(x.ticket)
        };
        if !done {
            self.unit.let_go();
            return Err(IoError::NotDone);
        }
        let Some((mut dom, gen)) = Self::take_out(cell, &mut g) else {
            self.unit.let_go();
            return Ok(None);
        };
        let leaked = dom.leaked.take();
        {
            let (u, _) = self.unit.get();
            if let Some(head) = leaked {
                u.leak_list(head);
            }
            u.free_gscid(dom.gscid);
            u.free_slot(s, gen);
            u.forget(dom.device, x.domain);
        }
        self.unit.let_go();
        drop(g);
        Ok(Some(detach(dom, self.sh)))
    }

    /// The destruction's fence will not complete (6.4): everything it would have released is leaked and counted: the domain's tables, root and MSI page table,
    /// its mappings with their holds, its soft-context id (never reused) and its charges. The device id is free for a new domain (whose own context write and
    /// fence follow). A map in steps on the domain leaks its record too (`MapFailed::Leaked`). False if there was nothing to abandon. Constant work: one hold of
    /// `IODOM`, `IOMMU` inside it.
    pub fn destroy_abandon(&mut self, x: &Destroying) -> bool {
        let Some((s, cell)) = self.cell(x.domain) else {
            return false;
        };
        let mut g = cell.dom.lock();
        let ok = u64::from(cell.gen.load(Ordering::Relaxed)) == x.domain.0 >> 32
            && g.0.as_deref().is_some_and(|dom| {
                dom.state == State::Detaching && dom.destroy_ticket == x.ticket.0
            });
        if !ok {
            return false;
        }
        let sh = self.sh;
        // (the count of abandons moves before the slot's generation: a map step that finds the generation changed and reads the count sees it, `map_gone`)
        sh.abandons.fetch_add(1, Ordering::SeqCst);
        let Some((mut dom, gen)) = Self::take_out(cell, &mut g) else {
            return false;
        };
        abandon_counts(&mut dom, sh);
        {
            let (u, _) = self.unit.get();
            u.free_slot(s, gen);
            u.forget(dom.device, x.domain);
            dom.next = u.leaked_domains.take();
            u.leaked_domains = Some(dom);
        }
        self.unit.let_go();
        drop(g);
        true
    }

    /// A domain whose destruction a handle close or a teardown began and not completed (the device worker finishes these with no lock held: ODV1), taken from the
    /// set of such slots (no scan); a destruction a call claimed is that call's and is skipped.
    pub fn next_detaching(&mut self) -> Option<Destroying> {
        let sh = self.sh;
        // (nothing detaching: no look at the set's words)
        if get(&sh.detaching) == 0 {
            return None;
        }
        while let Some(s) = sh.dying.take_from(0) {
            let Ok(s) = u32::try_from(s) else { continue };
            let Some(cell) = self.dir.cell(s) else {
                continue;
            };
            let g = cell.dom.lock();
            let gen = cell.gen.load(Ordering::Relaxed);
            let found = g.0.as_deref().and_then(|dom| {
                (dom.state == State::Detaching && dom.quarantined && !dom.claimed).then(|| {
                    Destroying {
                        domain: DomainId((u64::from(gen) << 32) | (u64::from(s) + 1)),
                        ticket: Ticket(dom.destroy_ticket),
                    }
                })
            });
            drop(g);
            if found.is_some() {
                return found;
            }
        }
        None
    }

    /// A destruction the device worker took from the dying set and could not finish now (its completion answered NotDone): back in the set, if the domain is
    /// still detaching and not a call's to finish. True if it was put back (one hold of `IODOM`).
    pub fn keep_dying(&mut self, d: DomainId) -> bool {
        let Some(s) = (d.0 & 0xffff_ffff)
            .checked_sub(1)
            .and_then(|s| usize::try_from(s).ok())
        else {
            return false;
        };
        let sh = self.sh;
        self.with(d, (), |dom, _, ()| {
            let keep = dom.state == State::Detaching && dom.quarantined && !dom.claimed;
            if keep {
                sh.dying.set(s);
            }
            keep
        })
        .unwrap_or(false)
    }

    // ---- vectors (IOMMU7): `AIA` -> `IODOM` -> `IOMMU` ---------------------------------------------------------------------

    /// The state of vector `index` of domain `d` (`None`: no such domain or index).
    pub fn vector_state(&mut self, d: DomainId, index: u16) -> Option<VectorState> {
        self.read(d, |dom| vstate_of(dom, index)).flatten()
    }

    /// The interrupt file of vector `index` (its physical address), while the index is granted (not free) in a live domain.
    pub fn vector_file(&mut self, d: DomainId, index: u16) -> Option<u64> {
        self.read(d, |dom| vfile_of(dom, index)).flatten()
    }

    /// 8.3, one hold of `IODOM` with `IOMMU` inside to submit (the caller holds `AIA` and took the vector's identity and charge): see `IoDomains::vector_grant`.
    #[allow(clippy::too_many_arguments)]
    pub fn vector_grant<M: PhysMem64, F: TableFrames>(
        &mut self,
        mem: &M,
        frames: &mut F,
        d: DomainId,
        index: u16,
        notice_page: u64,
        notice_id: u16,
    ) -> Result<(Ticket, u64), IoError> {
        if u64::from(index) >= IO_VECTOR_PAGES {
            return Err(IoError::InvalidArgs);
        }
        self.with(d, (), |dom, cx, ()| {
            if dom.state != State::Attached {
                return Err(IoError::BadState);
            }
            let file = grant_entry(dom, mem, frames, index, (notice_page, notice_id))?;
            let ticket = cx.submit(mem, &vector_cmds(dom.gscid, index));
            dom.vset(index, VState::Granting(ticket.0));
            add(&cx.sh.vectors, 1);
            Ok((ticket, file))
        })
        .unwrap_or(Err(IoError::BadState))
    }

    /// 8.5, a move, one hold of `IODOM` with `IOMMU` inside to submit: see `IoDomains::vector_retarget`.
    pub fn vector_retarget<M: PhysMem64>(
        &mut self,
        mem: &M,
        d: DomainId,
        index: u16,
        notice_page: u64,
        notice_id: u16,
    ) -> Result<Ticket, IoError> {
        self.with(d, (), |dom, cx, ()| {
            if dom.state != State::Attached
                || dom.vectors.get(usize::from(index)).map(|v| v.state) != Some(VState::Live)
            {
                return Err(IoError::BadState);
            }
            let file = file_of(dom, index).ok_or(IoError::BadState)?;
            let pte = vector_pte(file, notice_page, notice_id).ok_or(IoError::InvalidArgs)?;
            // (`MsiTable::set` writes only the notice doubleword when the mode and the file stay: one store, A16)
            if dom.msi.set(mem, u64::from(index), pte).is_err() {
                return Err(IoError::InvalidArgs);
            }
            let ticket = cx.submit(mem, &vector_cmds(dom.gscid, index));
            dom.vset(index, VState::Moving(ticket.0));
            Ok(ticket)
        })
        .unwrap_or(Err(IoError::BadState))
    }

    /// The fence a vector waits for (a grant's, a move's or a revoke's: its own ticket), `None` when it waits for none (live, free, leaked, or its domain is
    /// being destroyed or gone: the destruction's fence covers it). One hold of `IODOM`.
    pub fn vector_ticket(&mut self, d: DomainId, index: u16) -> Option<Ticket> {
        self.read(d, |dom| vector_ticket_of(dom, index)).flatten()
    }

    /// The fence of a grant or a move has completed: the vector is `Live` (one hold of `IODOM`; no `IOMMU` when the caller's look saw the fence done). See
    /// `IoDomains::vector_fenced`.
    pub fn vector_fenced(&mut self, d: DomainId, index: u16) -> Result<bool, IoError> {
        self.with(d, (), |dom, cx, ()| {
            let done = vector_ticket_of(dom, index).map(|t| cx.done(t));
            if dom.state != State::Attached {
                return Ok(false);
            }
            let Some(state) = dom.vectors.get(usize::from(index)).map(|v| v.state) else {
                return Ok(false);
            };
            match (state, done) {
                (VState::Granting(_) | VState::Moving(_), Some(true)) => {
                    dom.vset(index, VState::Live);
                    Ok(true)
                }
                (VState::Granting(_) | VState::Moving(_), _) => Err(IoError::NotDone),
                _ => Ok(false),
            }
        })
        .unwrap_or(Ok(false))
    }

    /// 8.5, revoke, steps 1 to 3, one hold of `IODOM` with `IOMMU` inside to submit: see `IoDomains::vector_revoke`.
    pub fn vector_revoke<M: PhysMem64>(
        &mut self,
        mem: &M,
        d: DomainId,
        index: u16,
    ) -> Option<Ticket> {
        self.with(d, (), |dom, cx, ()| {
            if dom.state != State::Attached {
                return None;
            }
            let v = dom.vectors.get(usize::from(index))?;
            if matches!(v.state, VState::Free | VState::Leaked | VState::Revoking(_)) {
                return None;
            }
            if let Some(f) = file_of(dom, index).and_then(|f| Mrif::new(f).ok()) {
                let _ = f.disable(mem, VECTOR_DATA);
            }
            let _ = dom.msi.clear(mem, u64::from(index));
            let ticket = cx.submit(mem, &vector_cmds(dom.gscid, index));
            dom.vset(index, VState::Revoking(ticket.0));
            add(&cx.sh.revoking, 1);
            Some(ticket)
        })
        .ok()
        .flatten()
    }

    /// Queue a vector's commands again (a grant's, a move's or a revoke's whose queue had no room). `t` is the waiter's ticket: when another waiter queued them
    /// meanwhile, `t` takes the vector's current ticket. `Done` if the vector waits for no fence any more. One hold of `IODOM`, `IOMMU` inside to submit.
    pub fn requeue_vector<M: PhysMem64>(
        &mut self,
        mem: &M,
        d: DomainId,
        index: u16,
        t: &mut Ticket,
    ) -> Fence {
        self.with(d, t, |dom, cx, t| {
            let Some(cur) = vector_ticket_of(dom, index) else {
                return Fence::Done;
            };
            if cur.0 != NO_TICKET {
                *t = cur;
                return Fence::Waiting;
            }
            let n = cx.submit(mem, &vector_cmds(dom.gscid, index));
            if n.0 == NO_TICKET {
                return Fence::Unqueued;
            }
            if let Some(v) = dom.vectors.get(usize::from(index)).map(|v| v.state) {
                let to = match v {
                    VState::Granting(_) => VState::Granting(n.0),
                    VState::Moving(_) => VState::Moving(n.0),
                    VState::Revoking(_) => VState::Revoking(n.0),
                    other => other,
                };
                dom.vset(index, to);
            }
            *t = n;
            Fence::Waiting
        })
        .unwrap_or(Fence::Done)
    }

    /// 8.5, revoke, the end, once the vector's fence has completed (one hold of `IODOM`): see `IoDomains::vector_revoked`.
    pub fn vector_revoked<M: PhysMem64, F: TableFrames>(
        &mut self,
        mem: &M,
        frames: &mut F,
        d: DomainId,
        index: u16,
    ) -> Result<Option<u64>, IoError> {
        self.with(d, (), |dom, cx, ()| {
            if dom.state != State::Attached {
                return Err(IoError::NotDone);
            }
            let Some(VState::Revoking(x)) = dom.vectors.get(usize::from(index)).map(|v| v.state)
            else {
                return Ok(None);
            };
            if !cx.done(Ticket(x)) {
                return Err(IoError::NotDone);
            }
            let strays = file_of(dom, index)
                .and_then(|f| Mrif::new(f).ok())
                .and_then(|f| f.stray(mem, VECTOR_DATA).ok())
                .map_or(0, |w| w.iter().map(|x| u64::from(x.count_ones())).sum());
            dom.vset(index, VState::Free);
            free_file_frame(dom, index, frames);
            let s = cx.sh;
            sub(&s.revoking, 1);
            sub(&s.vectors, 1);
            add(&s.strays, strays);
            Ok(Some(strays))
        })
        .unwrap_or(Ok(None))
    }

    /// A grant's, a move's or a revoke's fence will not complete (6.4): the vector is leaked (IO8). One hold of `IODOM`. See `IoDomains::vector_abandon`.
    pub fn vector_abandon(&mut self, d: DomainId, index: u16) -> bool {
        self.with(d, (), |dom, cx, ()| {
            if dom.state != State::Attached {
                return false;
            }
            // (the frame that holds this vector's file is never freed from now on: counted in `tables_leaked` with its first leaked file)
            let frame_leaks = group_bits(dom.vleaked(), index) == 0;
            let Some(state) = dom.vectors.get(usize::from(index)).map(|v| v.state) else {
                return false;
            };
            let revoking = match state {
                VState::Granting(_) | VState::Moving(_) => false,
                VState::Revoking(_) => true,
                _ => return false,
            };
            dom.vset(index, VState::Leaked);
            dom.leaks = true;
            let s = cx.sh;
            if revoking {
                sub(&s.revoking, 1);
            }
            sub(&s.vectors, 1);
            add(&s.vectors_leaked, 1);
            add(&s.fence_timeouts, 1);
            if frame_leaks {
                add(&s.tables_leaked, 1);
            }
            true
        })
        .unwrap_or(false)
    }
}

/// A domain's live, pending and leaked mappings.
fn counts_of(dom: &Domain) -> (u64, u64, u64) {
    let len = |mut l: &Link| {
        let mut n = 0u64;
        while let Some(r) = l {
            n = n.saturating_add(1);
            l = &r.next;
        }
        n
    };
    (dom.mappings, len(&dom.pending), len(&dom.leaked))
}

/// The live mapping of `dom` at `io_address`: (pages, VMO, VMO page, access).
fn mapping_of(dom: &Domain, io_address: u64) -> Option<(u64, VmoRef, u64, Access)> {
    find(&dom.live, io_address >> PAGE_SHIFT).map(|m| (m.pages, m.vmo, m.vmo_page, m.access))
}

/// The state of vector `index` of `dom`.
fn vstate_of(dom: &Domain, index: u16) -> Option<VectorState> {
    Some(match dom.vectors.get(usize::from(index))?.state {
        VState::Free => VectorState::Free,
        VState::Granting(_) => VectorState::Granting,
        VState::Live => VectorState::Live,
        VState::Moving(_) => VectorState::Moving,
        VState::Revoking(_) => VectorState::Revoking,
        VState::Leaked => VectorState::Leaked,
    })
}

/// The interrupt file of vector `index` of `dom`, while the index is granted.
fn vfile_of(dom: &Domain, index: u16) -> Option<u64> {
    if matches!(dom.vectors.get(usize::from(index))?.state, VState::Free) {
        return None;
    }
    file_of(dom, index)
}

/// The counts of a domain that left its slot after its fence (`Io::destroy_take`), and its [`Detached`] with its tag. A frame of its own (KT13).
#[inline(never)]
fn detach(mut dom: FBox<Domain>, sh: &IoShared) -> (Detached, [u64; 2]) {
    let held = dom.io_pages.saturating_sub(dom.leaked_pages);
    sub(&sh.io_pages, held);
    dom.io_pages = held;
    let (granted, revoking) = vector_counts(&dom);
    sub(&sh.vectors, granted);
    sub(&sh.revoking, revoking);
    dom.mappings = 0;
    add(&sh.releasing, 1);
    sub(&sh.detaching, 1);
    sub(&sh.domains, 1);
    let tag = dom.tag;
    (
        Detached {
            dom,
            cursor: 0,
            freed: 0,
            tables_done: false,
        },
        tag,
    )
}

/// The counts of a domain whose destruction's fence was abandoned (`Io::destroy_abandon`): everything it holds is leaked. A frame of its own (KT13).
#[inline(never)]
fn abandon_counts(dom: &mut Domain, sh: &IoShared) {
    dom.leaks = true;
    let holds = dom.mappings.saturating_add(dom.pending_n);
    let pages = dom.io_pages.saturating_sub(dom.leaked_pages);
    // (a frame that holds a leaked vector's file was counted when that vector leaked)
    let files = dom
        .file_frames()
        .iter()
        .enumerate()
        .filter(|&(gi, &f)| {
            f != 0
                && u16::try_from(gi.saturating_mul(FILES_PER_FRAME as usize))
                    .is_ok_and(|k| group_bits(dom.vleaked(), k) == 0)
        })
        .count() as u64;
    let tables = dom
        .tables
        .saturating_add(ROOT_FRAMES + MSI_FRAMES)
        .saturating_add(dom.pending_tables)
        .saturating_add(files);
    let (granted, revoking) = vector_counts(dom);
    sub(&sh.revoking, revoking);
    sub(&sh.vectors, granted);
    add(&sh.vectors_leaked, granted);
    sub(&sh.io_pages, pages);
    add(&sh.fence_timeouts, 1);
    add(&sh.holds_leaked, holds);
    add(&sh.pages_leaked, pages);
    add(&sh.tables_leaked, tables);
    sub(&sh.detaching, 1);
    sub(&sh.domains, 1);
}

/// A requeue's new ticket into `t` (`Unqueued` if the queue is still full).
fn requeued(n: Ticket, t: &mut Ticket) -> Fence {
    if n.0 == NO_TICKET {
        return Fence::Unqueued;
    }
    *t = n;
    Fence::Waiting
}

/// The pending record of `p`, once its leaves are all clear.
fn is_pending(p: &Pending) -> impl Fn(&Mapping) -> bool + '_ {
    move |m: &Mapping| m.page == p.page && m.ticket == p.ticket.0 && m.cleared == m.pages
}

/// The fence a vector of `dom` waits for (`Io::vector_ticket`).
fn vector_ticket_of(dom: &Domain, index: u16) -> Option<Ticket> {
    if dom.state != State::Attached {
        return None;
    }
    match dom.vectors.get(usize::from(index))?.state {
        VState::Granting(x) | VState::Moving(x) | VState::Revoking(x) => Some(Ticket(x)),
        _ => None,
    }
}

/// The commands that invalidate vector `index`'s cached MSI entry (A6: the address form of `IOTINVAL.GVMA` on the vector's page).
fn vector_cmds(gscid: u16, index: u16) -> [Command; 1] {
    [Command::iotinval_gvma(
        gscid,
        Some(IoDomains::vector_address(index)),
    )]
}

/// The entry of a granted vector: MRIF mode, naming its file and the notice target (IO11). The negative control `fault-iommu-msi-basic` writes basic-translate
/// mode to the target's file instead (the device's data word then reaches the hart unchanged: `msi_forgery_faults` must see it).
fn vector_pte(file: u64, notice_page: u64, notice_id: u16) -> Option<MsiPte> {
    #[cfg(feature = "fault-iommu-msi-basic")]
    {
        let _ = (file, notice_id);
        Some(MsiPte::basic(notice_page))
    }
    #[cfg(not(feature = "fault-iommu-msi-basic"))]
    MsiPte::mrif(file, notice_page, notice_id).ok()
}

/// `vector_grant`'s change to the domain: the file (and its frame, the first time), reset, and the MSI entry. The file's address. A frame of its own (KT13).
#[inline(never)]
fn grant_entry<M: PhysMem64, F: TableFrames>(
    dom: &mut Domain,
    mem: &M,
    frames: &mut F,
    index: u16,
    (notice_page, notice_id): (u64, u16),
) -> Result<u64, IoError> {
    if dom.vectors.get(usize::from(index)).map(|v| v.state) != Some(VState::Free) {
        return Err(IoError::BadState);
    }
    let group = usize::from(index)
        .checked_div(FILES_PER_FRAME as usize)
        .unwrap_or(usize::MAX);
    let frame = dom
        .file_frames()
        .get(group)
        .copied()
        .ok_or(IoError::InvalidArgs)?;
    if frame == 0 {
        let pa = frames.alloc().ok_or(IoError::NoMemory)?;
        if let Some(f) = dom.file_frames_mut().get_mut(group) {
            *f = pa;
        }
    }
    let file = file_of(dom, index).ok_or(IoError::NoMemory)?;
    let mrif = Mrif::new(file).map_err(|_| IoError::NoMemory)?;
    mrif.reset(mem);
    let pte = vector_pte(file, notice_page, notice_id).ok_or(IoError::InvalidArgs)?;
    if dom.msi.set(mem, u64::from(index), pte).is_err() {
        return Err(IoError::InvalidArgs);
    }
    Ok(file)
}

/// A map step's writes (`map_leaves`), and the publication after the last: the store's count, and the invalidation of the range and its fence queued (`IOMMU`
/// inside the domain's lock).
#[inline(never)]
fn map_write<M: PhysMem64, R: Regs, F: TableFrames>(
    dom: &mut Domain,
    cx: &mut Ctx<'_, R>,
    mem: &M,
    frames: &mut F,
    cur: MapCursor,
    pfns: &[Pfn],
) -> MapStep {
    match map_leaves(dom, mem, frames, cur, pfns) {
        Ok(c) => MapStep::More(c),
        Err((page, n, gscid, tables)) => {
            add(&cx.sh.io_pages, n);
            let (cmds, k) = inval_range(gscid, page, n);
            let ticket = cx.submit(mem, cmds.get(..k).unwrap_or(&cmds));
            MapStep::Done(Mapped {
                iova: page << PAGE_SHIFT,
                ticket,
                tables,
            })
        }
    }
}

/// A map step's roll-back (`unmap_leaves`), and the pending unmap after its last: the roll-back is an unmap (4.3, 6.1): the record waits in the pending list for
/// the fence queued here.
#[inline(never)]
fn map_back<M: PhysMem64, R: Regs>(
    dom: &mut Domain,
    cx: &mut Ctx<'_, R>,
    mem: &M,
    cur: MapCursor,
) -> MapStep {
    match unmap_leaves(dom, mem, cur) {
        Ok(c) => MapStep::More(c),
        Err((cur, gscid)) => map_rolled_back(dom, cx, mem, cur, gscid),
    }
}

/// The end of a map's roll-back (`unmap_leaves` cleared every leaf it wrote, and its range is pending): the record waits in the pending list for the fence
/// queued here (`IOMMU` inside the domain's lock). A frame of its own (KT13).
#[inline(never)]
fn map_rolled_back<M: PhysMem64, R: Regs>(
    dom: &mut Domain,
    cx: &mut Ctx<'_, R>,
    mem: &M,
    cur: MapCursor,
    gscid: u16,
) -> MapStep {
    let (page, n) = (cur.rec.page, cur.rec.pages);
    let error = cur.back.unwrap_or(IoError::NoMemory);
    let tables = cur.allocs;
    let mut rec = cur.rec;
    rec.cleared = rec.pages;
    let (cmds, k) = inval_for(gscid, &rec);
    let ticket = cx.submit(mem, cmds.get(..k).unwrap_or(&cmds));
    rec.ticket = ticket.0;
    add(&cx.sh.io_pages, n);
    dom.push_pending(rec);
    MapStep::Failed(MapFailed::RolledBack {
        pending: Pending {
            domain: cur.domain,
            page,
            ticket,
        },
        tables,
        error,
    })
}

/// The end of an unmap (`unmap_step`, every leaf clear): queue the invalidation `cmds[..n]` and a fence (`IOMMU` inside the domain's lock), whose ticket the
/// record takes. A frame of its own (KT13).
#[inline(never)]
fn unmap_queue<M: PhysMem64, R: Regs>(
    dom: &mut Domain,
    cx: &mut Ctx<'_, R>,
    mem: &M,
    u: Unmapping,
    cmds: &[Command; INVAL_PAGES],
    n: usize,
) -> UnmapStep {
    #[cfg(not(feature = "fault-iommu-skip-inval"))]
    let ticket = cx.submit(mem, cmds.get(..n).unwrap_or(cmds));
    // (the negative control: the leaves are clear but nothing is invalidated and no fence is waited for)
    #[cfg(feature = "fault-iommu-skip-inval")]
    let ticket = {
        let _ = (&cx, mem, cmds, n);
        Ticket(SKIPPED)
    };
    if let Some(rec) = find_list_mut(&mut dom.pending, |m| {
        m.page == u.page && m.ticket == NO_TICKET
    }) {
        rec.ticket = ticket.0;
    }
    UnmapStep::Queued(Pending {
        domain: u.domain,
        page: u.page,
        ticket,
    })
}

/// `create`'s new domain, made with no lock held: its parts (`domain_parts`), then its box (`box_domain`). A frame of its own (KT13).
#[inline(never)]
#[allow(clippy::type_complexity)]
fn build_domain<M: PhysMem64, F: IoFrames>(
    mem: &M,
    frames: &mut F,
    who: (u32, JobId, u16, u64),
) -> Result<(FBox<Domain>, TableRoot, u64, u64), IoError> {
    let parts = domain_parts(mem, frames)?;
    box_domain(frames, parts, who)
}

/// `create`'s new domain in its box (built in the box's own frame, not copied through this one: KT13), with the context's root and the two frames to give
/// back if the attach fails. On a failure the two frames of `parts` go back, then the rest of `parts` is dropped. No lock is held.
#[inline(never)]
#[allow(clippy::type_complexity)]
fn box_domain<F: IoFrames>(
    frames: &mut F,
    parts: DomainParts,
    (device_id, job, gscid, seed): (u32, JobId, u16, u64),
) -> Result<(FBox<Domain>, TableRoot, u64, u64), IoError> {
    let (root, msi_pa) = (parts.4, parts.5);
    let undo_frames = |frames: &mut F| {
        frames.free_msi(msi_pa);
        frames.free_root(root);
    };
    let Some(ctx_root) = parts.1.context_root(u32::from(gscid)) else {
        undo_frames(frames);
        return Err(IoError::NoMemory);
    };
    // (on a failure the closure, and the parts it holds, come back and are dropped last, as the unboxed domain was)
    let dom = match FBox::try_new_with(move || {
        let (iova, iopt, msi, (vectors, ring, files), _, _) = parts;
        Domain {
            device: device_id,
            job,
            state: State::Attached,
            gscid,
            iopt: Some(iopt),
            msi,
            iova,
            live: None,
            mappings: 0,
            pending: None,
            pending_n: 0,
            pending_tables: 0,
            leaked: None,
            leaked_pages: 0,
            tag: [0; 2],
            claimed: false,
            quarantined: false,
            stray_total: 0,
            tables: 0,
            io_pages: 0,
            leaks: false,
            ring,
            ring_head: 0,
            ring_len: 0,
            dropped: 0,
            added: 0,
            destroy_ticket: NO_TICKET,
            vectors,
            granted_n: 0,
            revoking_n: 0,
            files,
            prio_state: seed,
            stored_detached: 0,
            next: None,
        }
    }) {
        Ok(d) => d,
        Err(_) => {
            undo_frames(frames);
            return Err(IoError::NoMemory);
        }
    };
    Ok((dom, ctx_root, root, msi_pa))
}

/// `create`'s attach of the domain to `device_id` in the directory, and the invalidations (under `IOMMU`, inside the slot's `IODOM`): the fence's ticket. On a
/// failure the directory pages a write linked and unlinked again wait for a whole-directory invalidation (a later create frees them). A frame of its own (KT13).
#[inline(never)]
fn attach_domain<M: PhysMem64, R: Regs, F: TableFrames>(
    u: &mut IoUnit,
    sh: &IoShared,
    mem: &M,
    regs: &mut R,
    frames: &mut F,
    device_id: u32,
    (ctx_root, dom): (TableRoot, Option<&Domain>),
) -> Result<Ticket, IoError> {
    let Some(dom) = dom else {
        return Err(IoError::NoMemory); // (not reached: the caller placed it)
    };
    let was_quarantined = u.device_state(mem, device_id) == DeviceState::Quarantined;
    // (a directory page the write links and then unlinks again on a failure may already be in the IOMMU's directory cache: it is freed only after a
    // whole-directory invalidation and its fence, by a later create)
    let before = u.dir_dead.n;
    let mut df = Deferring {
        mem,
        frames,
        chain: &mut u.dir_dead,
        allocs: 0,
    };
    let set = u.ddt.set(
        mem,
        &mut df,
        device_id,
        &DeviceContext::translate(ctx_root, Some(&dom.msi)),
    );
    if set.is_err() {
        if u.dir_dead.n > before {
            u.queue_dir_dead(mem, regs, sh);
        }
        return Err(IoError::NoMemory);
    }
    // the context left behind: the directory entry, and (from quarantine) the shared empty table's soft context
    let cmds = [
        Command::iodir_inval_ddt(Some(device_id)),
        Command::iotinval_gvma(QUARANTINE_GSCID, None),
    ];
    let n = if was_quarantined { 2 } else { 1 };
    Ok(u.submit(mem, regs, cmds.get(..n).unwrap_or(&cmds), sh))
}

/// The domain store, whole (the host tests' and the model tests' single critical section: the unit, the shared words and a directory of `RefCell` cells,
/// owned together, every step of [`Io`] run over them with the unit owned). The kernel runs the same steps over its own locks: `IOMMU` for the unit and
/// `IODOM` for each cell (`ksys::iodomain`, `kernel/src/arch/riscv64/iommu.rs`).
pub struct IoDomains {
    unit: IoUnit,
    sh: IoShared,
    dir: HostDir,
}

/// The slots of a façade store.
const HOST_SLOTS: u32 = 1024;

impl IoDomains {
    /// The store over the directory `ddt` (already written to `ddtp`) and the command queue `cmdq` (already enabled), with `quarantine` the kernel's empty
    /// second-stage table that quarantined devices translate through (soft-context id 0). `None` without memory.
    ///
    /// `seed` seeds the priorities of the mapping index (a treap): the kernel passes entropy, so the index's depth stays logarithmic in expectation whatever
    /// addresses a driver keeps.
    #[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under (the IOMMU's tables, built once at boot)
    pub fn new(ddt: Ddt, cmdq: CmdQueue, quarantine: &Iopt, seed: u64) -> Option<IoDomains> {
        let entries = cmdq.entries();
        Some(IoDomains {
            unit: IoUnit::new(ddt, cmdq, quarantine, seed, HOST_SLOTS)?,
            sh: IoShared::new(entries, HOST_SLOTS),
            dir: HostDir::new(HOST_SLOTS)?,
        })
    }

    /// Run `f` over the store as a step sees it, with `regs` the IOMMU's registers.
    pub fn with_io<R: Regs, T>(
        &mut self,
        regs: &mut R,
        f: impl FnOnce(&mut Io<'_, HostDir, R>) -> T,
    ) -> T {
        let mut o = Owned {
            unit: &mut self.unit,
            regs,
            sh: &self.sh,
        };
        let mut io = Io {
            dir: &self.dir,
            sh: &self.sh,
            unit: &mut o,
        };
        f(&mut io)
    }

    /// [`IoDomains::with_io`] for a step that submits nothing.
    fn io0<T>(&mut self, f: impl FnOnce(&mut Io<'_, HostDir, NoRegs>) -> T) -> T {
        self.with_io(&mut NoRegs, f)
    }

    /// The unit, the shared words and the cells, apart (a host environment that takes them as the kernel does: `ksys`'s).
    pub fn parts(&mut self) -> (&mut IoUnit, &IoShared, &HostDir) {
        (&mut self.unit, &self.sh, &self.dir)
    }

    pub fn shared(&self) -> &IoShared {
        &self.sh
    }

    pub fn stats(&self) -> IoStats {
        let mut s = self.sh.stats();
        self.unit.stats_into(&mut s);
        s
    }

    /// One look at domain `d` (its slot's lock, as a step of [`Io`] takes it; no unit).
    fn peek<T>(&self, d: DomainId, f: impl FnOnce(&Domain) -> T) -> Option<T> {
        let s = u32::try_from((d.0 & 0xffff_ffff).checked_sub(1)?).ok()?;
        let c = self.dir.cell(s)?;
        if u64::from(c.gen.load(Ordering::Acquire)) != d.0 >> 32 {
            return None;
        }
        let g = c.dom.lock();
        g.0.as_deref().map(f)
    }

    pub fn msi_root(&self, d: DomainId) -> Option<u64> {
        self.peek(d, |dom| dom.msi.root())
    }

    /// The live domain of a device (attached or detaching).
    pub fn domain_of(&self, device_id: u32) -> Option<DomainId> {
        self.unit.domain_of(device_id)
    }

    /// Queue the kernel's own commands (the boot invalidation, the self-test's) and a fence: see [`IoUnit::queue`].
    pub fn queue<M: PhysMem64, R: Regs>(
        &mut self,
        mem: &M,
        regs: &mut R,
        cmds: &[Command],
    ) -> Ticket {
        let t = self.unit.queue(mem, regs, cmds, &self.sh);
        self.unit.publish(&self.sh);
        t
    }

    /// The device directory, for the kernel's self-test.
    pub fn directory(&mut self) -> &mut Ddt {
        self.unit.directory()
    }

    /// Poll a fence (exact, under the unit's lock).
    pub fn poll<R: Regs>(&mut self, regs: &mut R, t: Ticket) -> Fence {
        self.unit.poll(regs, t)
    }

    /// The state of `device_id` in the directory.
    pub fn device_state<M: PhysMem64>(&self, mem: &M, device_id: u32) -> DeviceState {
        self.unit.device_state(mem, device_id)
    }

    /// See [`Io::create`].
    pub fn create<M: PhysMem64, R: Regs, F: IoFrames>(
        &mut self,
        mem: &M,
        regs: &mut R,
        frames: &mut F,
        device_id: u32,
        job: JobId,
    ) -> Result<(DomainId, Ticket), IoError> {
        self.with_io(regs, |io| io.create(mem, frames, device_id, job))
    }

    /// The domain's job, while it is in the store. A `JobId` is an index that is reused once its job is freed, so the kernel does not carry this across a lock
    /// release to charge later: it charges the job its domain *object* names, whose own use keeps the job alive until the last handle and vector object are gone
    /// (IOMMU-SPEC 4.5; the use the store holds, `charge_create`'s, ends at `Detached::finish`).
    pub fn job_of(&self, d: DomainId) -> Option<JobId> {
        self.peek(d, |dom| dom.job)
    }

    pub fn device_of(&self, d: DomainId) -> Option<u32> {
        self.peek(d, |dom| dom.device)
    }

    /// The domain's soft-context id (for tests).
    pub fn gscid_of(&self, d: DomainId) -> Option<u16> {
        self.peek(d, |dom| dom.gscid)
    }

    /// Live mappings, pending ones and leaked ones of a domain.
    pub fn counts(&self, d: DomainId) -> Option<(u64, u64, u64)> {
        self.peek(d, counts_of)
    }

    /// The domain's table frames (the root not counted, nor the frames detached onto records), and the pages of its live, pending and leaked mappings (a
    /// leaked range stays taken and charged).
    pub fn usage(&self, d: DomainId) -> Option<(u64, u64)> {
        self.peek(d, |dom| (dom.tables, dom.io_pages))
    }

    /// The live mapping at `io_address`: (pages, VMO, VMO page, access).
    pub fn mapping_at(&self, d: DomainId, io_address: u64) -> Option<(u64, VmoRef, u64, Access)> {
        self.peek(d, |dom| mapping_of(dom, io_address)).flatten()
    }

    /// Map the record's VMO pages, whose frames are `pfns` (from `retain_for_io`, whose hold the record now owns), at the lowest free range of the domain's
    /// window, with the record's access: every step of [`IoDomains::map_begin`] and [`IoDomains::map_step`] in one call (the host tests' single critical
    /// section; the kernel takes `IODOM` once per step). Table frames come from `frames` (prepaid by `charge_map`). Queues the invalidation of the range and a
    /// fence: the caller waits, and on a failed fence unmaps again (4.3).
    pub fn map<M: PhysMem64, R: Regs, F: TableFrames>(
        &mut self,
        mem: &M,
        regs: &mut R,
        frames: &mut F,
        d: DomainId,
        rec: Record,
        pfns: &[Pfn],
    ) -> Result<Mapped, MapFailed> {
        self.map_with(mem, regs, frames, d, rec, pfns, &mut Spare::empty())
    }

    /// [`IoDomains::map`] with the chunks a range above the allocator's made chunks needs made ahead (`map_begin_with`).
    #[allow(clippy::too_many_arguments)]
    pub fn map_with<M: PhysMem64, R: Regs, F: TableFrames>(
        &mut self,
        mem: &M,
        regs: &mut R,
        frames: &mut F,
        d: DomainId,
        rec: Record,
        pfns: &[Pfn],
        spare: &mut Spare,
    ) -> Result<Mapped, MapFailed> {
        if rec.0.pages == 0 || pfns.len() as u64 != rec.0.pages {
            return Err(MapFailed::Refused(IoError::InvalidArgs, rec));
        }
        self.with_io(regs, |io| {
            let mut cur = io.map_begin_with(d, rec, spare)?;
            loop {
                let chunk = cur.chunk_of(pfns);
                match io.map_step(mem, frames, cur, chunk) {
                    MapStep::More(c) => cur = c,
                    MapStep::Done(m) => return Ok(m),
                    MapStep::Failed(f) => return Err(f),
                }
            }
        })
    }

    /// See [`Io::map_begin`].
    pub fn map_begin(&mut self, d: DomainId, rec: Record) -> Result<MapCursor, MapFailed> {
        self.io0(|io| io.map_begin(d, rec))
    }

    /// See [`Io::map_begin_with`].
    pub fn map_begin_with(
        &mut self,
        d: DomainId,
        rec: Record,
        spare: &mut Spare,
    ) -> Result<MapCursor, MapFailed> {
        self.io0(|io| io.map_begin_with(d, rec, spare))
    }

    /// One more step of a map (OD168 points a and c): write the leaves of the next `RANGE_STEP` pages, whose frames are `pfns` (`MapCursor::next_frames` says
    /// which: the caller reads them under `VMO` between steps), or, once the map is failing, clear `RANGE_STEP` of the leaves it wrote. The last write publishes
    /// the record and queues the invalidation and the fence (`Done`). A domain marked destroyed since the last step makes the map roll back its own leaves and
    /// fail with BAD_STATE; a table frame that cannot be allocated, with NO_MEMORY. A finished roll-back is an unmap (`MapFailed::RolledBack`: its fence is
    /// waited for and completed like one); a domain whose destruction has completed meanwhile took the leaves with its tables after its own fence, and the record
    /// comes back at once (`MapFailed::Dropped`). A destruction never waits for a map.
    pub fn map_step<M: PhysMem64, R: Regs, F: TableFrames>(
        &mut self,
        mem: &M,
        regs: &mut R,
        frames: &mut F,
        cur: MapCursor,
        pfns: &[Pfn],
    ) -> MapStep {
        self.with_io(regs, |io| io.map_step(mem, frames, cur, pfns))
    }

    pub fn requeue_create<M: PhysMem64, R: Regs>(
        &mut self,
        mem: &M,
        regs: &mut R,
        d: DomainId,
        t: &mut Ticket,
    ) -> Fence {
        self.with_io(regs, |io| io.requeue_create(mem, d, t))
    }

    pub fn requeue_map<M: PhysMem64, R: Regs>(
        &mut self,
        mem: &M,
        regs: &mut R,
        d: DomainId,
        m: &mut Mapped,
    ) -> Fence {
        self.with_io(regs, |io| io.requeue_map(mem, d, m))
    }

    pub fn requeue_unmap<M: PhysMem64, R: Regs>(
        &mut self,
        mem: &M,
        regs: &mut R,
        p: &mut Pending,
    ) -> Fence {
        self.with_io(regs, |io| io.requeue_unmap(mem, p))
    }

    pub fn requeue_destroy<M: PhysMem64, R: Regs>(
        &mut self,
        mem: &M,
        regs: &mut R,
        x: &mut Destroying,
    ) -> Fence {
        self.with_io(regs, |io| io.requeue_destroy(mem, x))
    }

    /// 6.1 step 1 in one call: every step of [`IoDomains::unmap_begin`] and [`IoDomains::unmap_step`] (the host tests' single critical section; the kernel takes
    /// `IODOM` once per step). Allocates nothing; the table frames the unmap emptied go onto the record's chain.
    pub fn unmap<M: PhysMem64, R: Regs>(
        &mut self,
        mem: &M,
        regs: &mut R,
        d: DomainId,
        io_address: u64,
        pages: u64,
    ) -> Result<Pending, IoError> {
        self.with_io(regs, |io| {
            let mut u = io.unmap_begin(d, io_address, pages)?;
            loop {
                match io.unmap_step(mem, u) {
                    UnmapStep::More(n) => u = n,
                    UnmapStep::Queued(p) => return Ok(p),
                    // (not reached: nothing can destroy the domain inside one call)
                    UnmapStep::Taken => return Err(IoError::BadState),
                }
            }
        })
    }

    pub fn unmap_begin(
        &mut self,
        d: DomainId,
        io_address: u64,
        pages: u64,
    ) -> Result<Unmapping, IoError> {
        self.io0(|io| io.unmap_begin(d, io_address, pages))
    }

    pub fn unmap_step<M: PhysMem64, R: Regs>(
        &mut self,
        mem: &M,
        regs: &mut R,
        u: Unmapping,
    ) -> UnmapStep {
        self.with_io(regs, |io| io.unmap_step(mem, u))
    }

    pub fn complete(&mut self, p: &Pending) -> Result<Option<Released>, IoError> {
        self.io0(|io| io.complete(p))
    }

    pub fn abandon(&mut self, p: &Pending) -> bool {
        self.io0(|io| io.abandon(p))
    }

    /// 6.3 step 1 (see [`Io::destroy`]).
    pub fn destroy<M: PhysMem64, R: Regs>(
        &mut self,
        mem: &M,
        regs: &mut R,
        d: DomainId,
    ) -> Option<Destroying> {
        self.with_io(regs, |io| io.destroy(mem, d, false))
    }

    /// [`Io::destroy_begin`], [`Io::disable_step`] and [`Io::destroy_quarantine`]: step 1 in holds, as the kernel runs them (the host models put their own steps between).
    pub fn destroy_begin<R: Regs>(&mut self, regs: &mut R, d: DomainId, claim: bool) -> bool {
        self.with_io(regs, |io| io.destroy_begin(d, claim))
    }

    pub fn disable_step<M: PhysMem64, R: Regs>(
        &mut self,
        mem: &M,
        regs: &mut R,
        d: DomainId,
        cursor: &mut u32,
    ) -> bool {
        self.with_io(regs, |io| io.disable_step(mem, d, cursor))
    }

    pub fn destroy_quarantine<M: PhysMem64, R: Regs>(
        &mut self,
        mem: &M,
        regs: &mut R,
        d: DomainId,
    ) -> Option<Destroying> {
        self.with_io(regs, |io| io.destroy_quarantine(mem, d))
    }

    pub fn destroy_complete<M: PhysMem64>(
        &mut self,
        _mem: &M,
        x: &Destroying,
    ) -> Result<Option<Detached>, IoError> {
        self.io0(|io| io.destroy_complete(x))
    }

    pub fn destroy_done(&mut self, x: &Destroying) -> bool {
        self.io0(|io| io.destroy_done(x))
    }

    pub fn destroy_abandon(&mut self, x: &Destroying) -> bool {
        self.io0(|io| io.destroy_abandon(x))
    }

    /// The device's address of vector `index`: page `index` of the interrupt window (8.2), what MSI-X entry `index` is given.
    pub const fn vector_address(index: u16) -> u64 {
        IO_BASE.wrapping_add((index as u64).wrapping_mul(PAGE_SIZE))
    }

    pub fn vector_state(&self, d: DomainId, index: u16) -> Option<VectorState> {
        self.peek(d, |dom| vstate_of(dom, index)).flatten()
    }

    pub fn vector_file(&self, d: DomainId, index: u16) -> Option<u64> {
        self.peek(d, |dom| vfile_of(dom, index)).flatten()
    }

    /// The bitmaps and counts of domain `d`'s vectors against a full scan of its slots (IOL5; the models call it after every operation): `Err` says what differs, `Ok(false)` if
    /// there is no such domain.
    #[cfg(feature = "count-visits")]
    #[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under (a host test's oracle, `count-visits`)
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
    // INVARIANT: a host test's oracle (`count-visits`, never built into the kernel): a full scan, whose panic is the test failing
    pub fn audit_vectors(&self, d: DomainId) -> Result<bool, alloc::string::String> {
        let Some(r) = self.peek(d, |dom| {
            let (mut granted, mut revoking) = (0u32, 0u32);
            for k in 0..IO_VECTOR_PAGES as usize {
                let (w, bit) = (k / 64, 1u64 << (k % 64));
                let state = dom.vectors[k].state;
                let is_granted = !matches!(state, VState::Free | VState::Leaked);
                if is_granted != (dom.granted()[w] & bit != 0) {
                    return Err(alloc::format!(
                        "vector {k} is {state:?}, granted bit {}",
                        !is_granted
                    ));
                }
                if (state == VState::Leaked) != (dom.vleaked()[w] & bit != 0) {
                    return Err(alloc::format!("vector {k} is {state:?}, leaked bit wrong"));
                }
                granted += u32::from(is_granted);
                revoking += u32::from(matches!(state, VState::Revoking(_)));
            }
            if (granted, revoking) != (dom.granted_n, dom.revoking_n) {
                return Err(alloc::format!(
                    "counts ({}, {}), scan ({granted}, {revoking})",
                    dom.granted_n,
                    dom.revoking_n
                ));
            }
            Ok(())
        }) else {
            return Ok(false);
        };
        r.map(|()| true)
    }

    /// 8.3: grant vector `index` of attached domain `d`: its interrupt file (a frame of eight files is taken with `frames` if this is its first), reset with
    /// every enable bit clear, the MRIF entry naming the file and the notice target (`notice_page`, the target hart's interrupt-file page, and `notice_id`), the
    /// entry's invalidation and a fence queued. Returns the fence's ticket and the file's address; the vector is `Granting` until `vector_fenced`.
    /// `InvalidArgs`: `index` is 2048 or more. `BadState`: the domain is gone or being destroyed, or the index is not free. `NoMemory`: no frame for the file.
    #[allow(clippy::too_many_arguments)]
    pub fn vector_grant<M: PhysMem64, R: Regs, F: TableFrames>(
        &mut self,
        mem: &M,
        regs: &mut R,
        frames: &mut F,
        d: DomainId,
        index: u16,
        notice_page: u64,
        notice_id: u16,
    ) -> Result<(Ticket, u64), IoError> {
        self.with_io(regs, |io| {
            io.vector_grant(mem, frames, d, index, notice_page, notice_id)
        })
    }

    /// 8.5, a move: rewrite live vector `index`'s notice target (page and identity) with one store (A16), queue the entry's invalidation and a fence. The vector
    /// is `Moving` until `vector_fenced`. `BadState`: the domain is gone or being destroyed, or the vector is not live.
    pub fn vector_retarget<M: PhysMem64, R: Regs>(
        &mut self,
        mem: &M,
        regs: &mut R,
        d: DomainId,
        index: u16,
        notice_page: u64,
        notice_id: u16,
    ) -> Result<Ticket, IoError> {
        self.with_io(regs, |io| {
            io.vector_retarget(mem, d, index, notice_page, notice_id)
        })
    }

    pub fn vector_ticket(&self, d: DomainId, index: u16) -> Option<Ticket> {
        self.peek(d, |dom| vector_ticket_of(dom, index)).flatten()
    }

    /// The fence of a grant or a move (the vector's own ticket) has completed: the vector is `Live`. `Ok(false)`: the write did not take effect as a grant or a
    /// move (a revoke followed it, or the domain's destruction has begun: theirs end the vector). `NotDone` before the fence.
    pub fn vector_fenced(&mut self, d: DomainId, index: u16) -> Result<bool, IoError> {
        self.io0(|io| io.vector_fenced(d, index))
    }

    /// 8.5, revoke, steps 1 to 3: clear the enable bit of the vector's file (nothing more is noticed), make its entry invalid, queue the invalidation and a
    /// fence. `None` (nothing done): the domain is gone or being destroyed (its destruction revokes every vector: 6.3, 10.6), or the index is free or leaked. A
    /// vector being granted or moved is revoked all the same: this fence comes after theirs. Allocates nothing.
    pub fn vector_revoke<M: PhysMem64, R: Regs>(
        &mut self,
        mem: &M,
        regs: &mut R,
        d: DomainId,
        index: u16,
    ) -> Option<Ticket> {
        self.with_io(regs, |io| io.vector_revoke(mem, d, index))
    }

    pub fn requeue_vector<M: PhysMem64, R: Regs>(
        &mut self,
        mem: &M,
        regs: &mut R,
        d: DomainId,
        index: u16,
        t: &mut Ticket,
    ) -> Fence {
        self.with_io(regs, |io| io.requeue_vector(mem, d, index, t))
    }

    /// 8.5, revoke, the end, once the vector's fence has completed: the stray bits left in the file are taken and counted (8.4), and the file is freed (its frame
    /// too, when it was the last of its eight). The index is free for a new grant. Returns the strays taken. `Ok(None)`: the domain is gone, or the vector is not
    /// being revoked. `NotDone`: the fence has not completed, or the domain's destruction has begun and its fence has not. Allocates nothing.
    pub fn vector_revoked<M: PhysMem64, F: TableFrames>(
        &mut self,
        mem: &M,
        frames: &mut F,
        d: DomainId,
        index: u16,
    ) -> Result<Option<u64>, IoError> {
        self.io0(|io| io.vector_revoked(mem, frames, d, index))
    }

    /// A grant's, a move's or a revoke's fence will not complete (6.4): the vector is leaked (IO8): its index, its file and its identities are never reused, and
    /// its charge stays. False if there was nothing to abandon (no fence outstanding, or the domain's destruction has begun: its own fence decides).
    pub fn vector_abandon(&mut self, d: DomainId, index: u16) -> bool {
        self.io0(|io| io.vector_abandon(d, index))
    }

    pub fn count_strays(&mut self, n: u64) {
        self.sh.count_strays(n);
    }

    /// A record from the fault queue (7.1): counted; stored in the ring of the device's domain if it has an attached one (a quarantined or detaching device's
    /// faults reach no ring); and whether the console line is due. Allocates nothing.
    pub fn fault(&mut self, rec: FaultRecord, now: u64, freq: u64) -> FaultOutcome {
        self.io0(|io| io.fault(rec, now, freq))
    }

    pub fn next_detaching(&mut self) -> Option<Destroying> {
        self.io0(|io| io.next_detaching())
    }

    pub fn claim(&mut self, d: DomainId) -> bool {
        self.io0(|io| io.claim(d))
    }

    pub fn tag_of(&self, d: DomainId) -> Option<[u64; 2]> {
        self.peek(d, |dom| dom.tag)
    }

    pub fn destroying_on(&self, device_id: u32) -> bool {
        self.unit.destroying_on(device_id)
    }

    pub fn destroy_released(&mut self) {
        self.sh.destroy_released();
    }

    pub fn unfinished(&self) -> bool {
        self.sh.unfinished()
    }

    pub fn set_tag(&mut self, d: DomainId, tag: [u64; 2]) -> bool {
        self.io0(|io| io.set_tag(d, tag))
    }

    pub fn fault_seq(&self, d: DomainId) -> u64 {
        self.peek(d, |dom| dom.added).unwrap_or(0)
    }

    pub fn fault_read(&mut self, d: DomainId) -> Result<Option<FaultRead>, IoError> {
        self.io0(|io| io.fault_read(d))
    }
}

// ---------------------------------------------------------------------------------------------------------------------------
// charging (the caller's steps inside the ledger's gate: IOMMU-SPEC 5.3, J1, J2)

/// Charge `job` a domain's kernel bytes and take the use the store's domain record holds of it (from creation until `Detached::finish`,
/// or for good if a fence of the domain was abandoned: J2). Undo with `uncharge_create` if the creation fails. This is the record's use
/// only: the kernel's domain object takes its own, held to its last handle and vector object (IOMMU-SPEC 4.5), so a map that read the job
/// from the object cannot charge a job that a finished destruction let go.
pub fn charge_create(jobs: &Jobs, job: JobId) -> Result<(), JobError> {
    jobs.charge(job, Resource::KernelBytes, DOMAIN_RECORD_BYTES)?;
    if let Err(e) = jobs.charge_io_frames(job, DOMAIN_FRAMES) {
        jobs.credit(job, Resource::KernelBytes, DOMAIN_RECORD_BYTES);
        return Err(e);
    }
    jobs.retain(job);
    Ok(())
}

pub fn uncharge_create(jobs: &Jobs, job: JobId) {
    jobs.credit(job, Resource::KernelBytes, DOMAIN_RECORD_BYTES);
    jobs.credit_io_frames(job, DOMAIN_FRAMES);
    jobs.release(job);
}

/// Charge a granted vector to its domain's job (IOMMU-SPEC 5.3): one of the job's interrupt vectors (hierarchical, J1) and its
/// interrupt file's kernel bytes, and a use of the job that keeps its record until the vector's identities are freed. All or nothing.
pub fn charge_vector(jobs: &Jobs, job: JobId) -> Result<(), JobError> {
    jobs.charge_io(job, IoResource::Vectors, 1)?;
    if let Err(e) = jobs.charge(job, Resource::KernelBytes, VECTOR_FILE_BYTES) {
        jobs.credit_io(job, IoResource::Vectors, 1);
        return Err(e);
    }
    jobs.retain(job);
    Ok(())
}

/// Give back what `charge_vector` took: when the vector's last identity is freed (8.5), or when the grant fails before any entry named it.
pub fn credit_vector(jobs: &Jobs, job: JobId) {
    jobs.credit_io(job, IoResource::Vectors, 1);
    jobs.credit(job, Resource::KernelBytes, VECTOR_FILE_BYTES);
    jobs.release(job);
}

/// The table frames a map of `pages` pages may need at most, wherever its range falls: the leaf tables it spans (one more than a full
/// count, for a range that straddles), and the tables above them (likewise). The root is the domain's.
pub const fn table_prepay(pages: u64) -> u64 {
    pages
        .div_ceil(512)
        .saturating_add(1)
        .saturating_add(pages.div_ceil(512 * 512).saturating_add(1))
}

/// What a map charged its domain's job before the store was entered: the I/O-mapped pages, the record's kernel bytes and the table
/// frames it may need (prepaid, because nothing charges a job under `IOMMU`).
#[derive(Debug)]
#[must_use = "a map's charge is settled or refunded"]
pub struct MapCharge {
    job: JobId,
    pages: u64,
    prepaid: u64,
}

/// Charge a map of `pages` pages to `job`, all or nothing (J1).
pub fn charge_map(jobs: &Jobs, job: JobId, pages: u64) -> Result<MapCharge, JobError> {
    let prepaid = table_prepay(pages);
    jobs.charge_io(job, IoResource::MappedPages, pages)?;
    if let Err(e) = jobs.charge(job, Resource::KernelBytes, MAPPING_BYTES) {
        jobs.credit_io(job, IoResource::MappedPages, pages);
        return Err(e);
    }
    // (the table frames take the machine's commit too, T255: a map the commit cannot back is NO_MEMORY before the store is entered)
    if let Err(e) = jobs.charge_io_frames(job, prepaid) {
        jobs.credit(job, Resource::KernelBytes, MAPPING_BYTES);
        jobs.credit_io(job, IoResource::MappedPages, pages);
        return Err(e);
    }
    Ok(MapCharge {
        job,
        pages,
        prepaid,
    })
}

/// The chunks and groups a map of `pages` pages may make in a domain's allocator (`Iova::spare_need` for the window): what its spare holds, and what
/// `charge_chunks` charges.
pub fn chunk_need(pages: u64) -> (usize, usize) {
    Iova::spare_need_in(IO_WINDOW_PAGES, pages)
}

/// What a map that was told `MapFailed::NeedChunks` charged its domain's job before it made its spare, outside every lock: the kernel bytes of every
/// chunk and group the spare holds. What the map took stays charged (credited with the domain, `Detached::finish`); the rest is credited (`settle`).
#[derive(Debug)]
#[must_use = "a chunk charge is settled or refunded"]
pub struct ChunkCharge {
    job: JobId,
    chunks: u64,
    groups: u64,
}

fn chunk_bytes(chunks: u64, groups: u64) -> u64 {
    IOVA_CHUNK_BYTES
        .saturating_mul(chunks)
        .saturating_add(IOVA_GROUP_BYTES.saturating_mul(groups))
}

/// Charge `job` the kernel bytes of `need` chunks and groups (`chunk_need`), all or nothing.
pub fn charge_chunks(
    jobs: &Jobs,
    job: JobId,
    need: (usize, usize),
) -> Result<ChunkCharge, JobError> {
    let (chunks, groups) = (need.0 as u64, need.1 as u64);
    jobs.charge(job, Resource::KernelBytes, chunk_bytes(chunks, groups))?;
    Ok(ChunkCharge {
        job,
        chunks,
        groups,
    })
}

impl ChunkCharge {
    /// The map's second hold is over: the chunks and groups it took (`Spare::used`) stay charged, the others are credited.
    pub fn settle(self, jobs: &Jobs, used: (u32, u32)) {
        let (c, g) = (
            u64::from(used.0).min(self.chunks),
            u64::from(used.1).min(self.groups),
        );
        jobs.credit(
            self.job,
            Resource::KernelBytes,
            chunk_bytes(self.chunks.saturating_sub(c), self.groups.saturating_sub(g)),
        );
    }
}

impl MapCharge {
    /// The store took `tables` table frames (`Mapped::tables`, `MapFailed::RolledBack`): give back the rest of the prepayment. What
    /// stays is credited when the mapping's record is settled and when its tables are freed.
    pub fn settle(self, jobs: &Jobs, tables: u64) {
        debug_assert!(
            tables <= self.prepaid,
            "the prepayment covers every table frame"
        );
        let rest = self.prepaid.saturating_sub(tables);
        if rest > 0 {
            jobs.credit_io_frames(self.job, rest);
        }
    }

    /// The map was refused before anything was written: give everything back.
    pub fn refund(self, jobs: &Jobs) {
        jobs.credit_io(self.job, IoResource::MappedPages, self.pages);
        jobs.credit(self.job, Resource::KernelBytes, MAPPING_BYTES);
        jobs.credit_io_frames(self.job, self.prepaid);
    }
}
