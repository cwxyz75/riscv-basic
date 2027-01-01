//! The job ledger as hierarchical atomic counters with a per-hart stock (LGS1; OD313, OD340; KERNEL-V1-SPEC 4.7 as amended on 2026-12-06 item 1;
//! Linux memcg's `page_counter` and `memcg_stock`). A pure model beside [`crate::job::Jobs`]: the kernel does not call it yet (LGS3 moves every charge
//! and credit onto it and deletes `JOBS`).
//!
//! **Counters.** Each job's usage of each resource is an atomic ([`Ledger::counted`]): the job's own and everything below it, plus the stock held for
//! it and for the jobs below it. A charge walks the job's ancestors and adds to each counter by a compare-and-swap that refuses to pass the level's
//! limit, so no counter is ever above a limit that was in force when it was raised; a refusal at a level takes back what the walk added below it (all
//! or nothing, J1). A limit is an atomic per resource, read in the compare-and-swap's loop; a limit lowered below a counter refuses further charges, and
//! a credit always succeeds. No counter wraps (CNT1): a charge that would carry one past `u64::MAX` is refused, and a credit stops at 0.
//!
//! **Stock.** Each hart keeps [`STOCK_CELLS`] cells, each one word: a job, a stocked resource ([`STOCKED_RESOURCES`]: pages, objects, IPC bytes,
//! kernel bytes) and an amount charged to the counters and not yet used. A charge the hart's cell covers takes it from the cell and touches nothing
//! shared (the hit reads only the hart's own cells: records and cells are laid out on cache lines of their own). A miss charges the request plus the resource's [`BATCH`] to the counters and keeps the batch in the cell (a request of a batch or more is
//! charged exactly). A credit goes back to the hart's cell for the job, or an empty one (a credit evicts nothing: with neither it goes to the
//! counters); past twice the batch the cell keeps a batch and the rest goes to the counters. Processes, threads, jobs, large pages and the two
//! device resources are charged exactly; every charge and credit of `processes` is `SeqCst` (LGS3's lock-free NO_PROCESSES check reads it against
//! the job head's `np_shown` bit, a store-load pair on both sides).
//!
//! **Who writes a cell.** Only its hart puts an amount in a cell or takes one from it (the kernel's hart with interrupts off). Any hart may *empty* a
//! cell: it marks the cell busy by a compare-and-swap (the word keeps its job and amount), credits the amount to the job's counters, and stores the
//! cell empty. A busy cell is left alone by its own hart; a drain that wants it waits until it is empty again (a few atomics: the busy section is
//! non-preemptible, and no one waits while holding a cell busy): a job's death for as long as it takes, any other drain for at most a bound
//! (`WAIT_SPINS`). The death's wait is what lets a job's record be freed: [`Ledger::free`] waits out every cell that names the job, so no credit to
//! a freed or reused record is ever in flight.
//!
//! **Exact refusal.** When the counters refuse a charge at some level, every cell of that resource whose job is the level or below it is emptied, on
//! every hart, with no IPI; the charge is then tried again, and refused only when it is refused at a level whose subtree was drained (so a few rounds
//! at most, one per level of the chain). Draining the refusing level's whole subtree, not only the job's own cells and its ancestors', is what makes
//! the refusal exact: a sibling's stock is counted at the common ancestor too. A refusal therefore never fails a charge that the exact ledger would
//! allow (when nothing runs at the same time). [`Ledger::set_limits`] that lowers a stocked limit drains the job's subtree too, and while a counter
//! is above its limit no credit is put in stock for a job at or below it ([`Ledger::credit`]), so a lowered limit refuses further charges, as today.
//!
//! **Concurrency.** Exactness is promised for operations that do not overlap. A charge refused at an ancestor has raised the levels below it for a
//! moment (as Linux's `page_counter` does), so an overlapping charge may be refused that would have fitted, and a lock-free reader of a counter
//! (LGS3's NO_PROCESSES check on `processes`) may see a count no process stood for; the rollback is a credit, which such a reader must treat as one.
//!
//! **Exact report.** [`Ledger::usage`] is each counter less the cells held for the job and the jobs below it (a walk of every hart's cells; the info
//! call is not a hot path).
//!
//! **Job records.** The slots are the caller's (`JobId` index, the job head's key, JBO1): [`Ledger::create`] fills a free slot the caller chose and
//! charges the parent's `jobs`; [`Ledger::free`] drains the job's cells, credits the parent and resets the job's head in the same step. The job heads
//! themselves are outside the ledger.
//!
//! Every operation may run on any hart at any time; it takes no lock and allocates nothing. Its cost is the job's depth in the tree, except a refusal,
//! a lowering of a limit, a job's death and a report, which also walk every hart's cells (`STOCK_CELLS` words per hart).

use crate::job::{
    IoResource, JobDir, JobError, JobId, Limits, Resource, Usage, JOB_DEPTH_MAX, UNLIMITED,
};
use crate::sync::{
    fence, spin_loop, AtomicBool, AtomicU32, AtomicU64, AtomicU8, AtomicUsize, Ordering,
};
use alloc::vec::Vec;

/// The resources kept in stock (OD313): the four charged on hot paths. Their index here is the cell's resource field.
pub const STOCKED_RESOURCES: [Resource; STOCKED] = [
    Resource::Pages,
    Resource::Objects,
    Resource::IpcBytes,
    Resource::KernelBytes,
];
/// How many resources are kept in stock.
pub const STOCKED: usize = 4;
/// The batch a miss charges beyond the request, per stocked resource (OD340): 64 pages (Linux's `MEMCG_CHARGE_BATCH`), 64 objects, 64 KiB of IPC
/// bytes and 64 KiB of kernel bytes. A cell holds at most twice its resource's batch.
pub const BATCH: [u64; STOCKED] = [64, 64, 64 * 1024, 64 * 1024];
/// Cells per hart (OD340): four jobs' worth of the four stocked resources.
pub const STOCK_CELLS: usize = 16;

/// A ledger's shape: how many cells per hart, and the batches (the job slots are the directory's, [`crate::job::JobDir`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Config {
    pub cells: usize,
    pub batch: [u64; STOCKED],
}

impl Config {
    /// The kernel's: [`STOCK_CELLS`] cells, [`BATCH`].
    pub const KERNEL: Config = Config {
        cells: STOCK_CELLS,
        batch: BATCH,
    };
}

/// The eight resources of `Limits` and `Usage`, then the two device resources: the counters' order.
const RESOURCES: [Resource; 8] = [
    Resource::Processes,
    Resource::Threads,
    Resource::Pages,
    Resource::Jobs,
    Resource::Objects,
    Resource::IpcBytes,
    Resource::KernelBytes,
    Resource::LargePages,
];
const COUNTERS: usize = 10;
const PROCESSES: usize = 0;
const JOBS: usize = 3;

const fn counter(r: Resource) -> usize {
    match r {
        Resource::Processes => PROCESSES,
        Resource::Threads => 1,
        Resource::Pages => 2,
        Resource::Jobs => JOBS,
        Resource::Objects => 4,
        Resource::IpcBytes => 5,
        Resource::KernelBytes => 6,
        Resource::LargePages => 7,
    }
}

const fn io_counter(r: IoResource) -> usize {
    match r {
        IoResource::MappedPages => 8,
        IoResource::Vectors => 9,
    }
}

/// The stock index of `r`, if it is kept in stock.
pub const fn stock_index(r: Resource) -> Option<usize> {
    match r {
        Resource::Pages => Some(0),
        Resource::Objects => Some(1),
        Resource::IpcBytes => Some(2),
        Resource::KernelBytes => Some(3),
        _ => None,
    }
}

/// The counter of stock index `s`.
const fn stock_counter(s: usize) -> usize {
    match s {
        0 => counter(Resource::Pages),
        1 => counter(Resource::Objects),
        2 => counter(Resource::IpcBytes),
        _ => counter(Resource::KernelBytes),
    }
}

/// The orderings of counter `k`: `processes` is `SeqCst` throughout (LGS3's NO_PROCESSES check), every other counter acquire and release.
const fn orderings(k: usize) -> (Ordering, Ordering) {
    if k == PROCESSES {
        (Ordering::SeqCst, Ordering::SeqCst)
    } else {
        (Ordering::AcqRel, Ordering::Acquire)
    }
}

/// How many times a drain other than a death looks again at a cell another hart has busy before it leaves it (OD340). The busy section is a credit
/// walk with interrupts off, so on a running hart it ends long before; the bound only keeps a refusal from waiting on a hart its hypervisor stopped.
/// Under loom it is 3: loom cannot explore two threads waiting on a third's flag with no bound (any such model exceeds its branches).
#[cfg(not(loom))]
const WAIT_SPINS: u32 = 1 << 20;
#[cfg(loom)]
const WAIT_SPINS: u32 = 3;

// A cell's word: bits 0..32 the amount, 32..34 the stock index, 34 busy, 35..64 the job's index (`NO_JOB`: the cell is empty).
const AMOUNT: u64 = 0xffff_ffff;
const RES_SHIFT: u32 = 32;
const RES_MASK: u64 = 0b11;
const BUSY: u64 = 1 << 34;
const JOB_SHIFT: u32 = 35;
const NO_JOB: u64 = (1 << 29) - 1;
const EMPTY: u64 = NO_JOB << JOB_SHIFT;
/// The most job slots a directory may have: every index fits the cells' job field with `NO_JOB` to spare (a directory's capacity is checked against it at
/// boot, `Ledger::with_stocks`; a batch is clamped so that twice it fits the amount).
pub const JOB_SLOTS_MAX: u32 = (NO_JOB - 1) as u32;
const _: () = assert!(STOCKED as u64 <= RES_MASK + 1);

const fn word(job: u32, s: usize, amount: u64) -> u64 {
    ((job as u64) << JOB_SHIFT) | (((s as u64) & RES_MASK) << RES_SHIFT) | (amount & AMOUNT)
}
const fn job_of(w: u64) -> u64 {
    w >> JOB_SHIFT
}
const fn res_of(w: u64) -> usize {
    ((w >> RES_SHIFT) & RES_MASK) as usize
}
const fn amount_of(w: u64) -> u64 {
    w & AMOUNT
}
/// `w` with its amount replaced (the job and resource kept, not busy).
const fn with_amount(w: u64, amount: u64) -> u64 {
    (w & !AMOUNT & !BUSY) | (amount & AMOUNT)
}

/// An assertion that is `debug_assert!` in the kernel and a hard `assert!` under the model checkers, whose tests run optimised.
macro_rules! model_assert {
    ($($t:tt)*) => {
        #[cfg(any(loom, shuttle))]
        assert!($($t)*);
        #[cfg(not(any(loom, shuttle)))]
        debug_assert!($($t)*);
    };
}

/// Take `n` from `a`, stopping at 0 (CNT1: no counter wraps); the value before.
fn sub_saturating(a: &AtomicU64, n: u64, rmw: Ordering, load: Ordering) -> u64 {
    let mut v = a.load(load);
    loop {
        match a.compare_exchange(v, v.saturating_sub(n), rmw, load) {
            Ok(was) => return was,
            Err(now) => v = now,
        }
    }
}

/// A stock take's store: a compare-and-swap of the cell from `w` to `new` (the cell's current word on a failure).
fn take_word(cell: &AtomicU64, w: u64, new: u64) -> Result<(), u64> {
    if cfg!(feature = "fault-ledger-take-store") {
        // (the negative control: a take that stores what it read less the request; a drain between the read and the store is undone, and its amount
        // is both in the cell and credited)
        cell.store(new, Ordering::SeqCst);
        return Ok(());
    }
    cell.compare_exchange(w, new, Ordering::SeqCst, Ordering::Acquire)
        .map(|_| ())
}

/// One job's record: what is read on every walk and written rarely (`Head`), and the counters every hart's misses write (`Counts`), each on cache
/// lines of its own, so a charge from stock or a walk's read of a limit does not share a line with another hart's writes.
pub(crate) struct Rec {
    head: Head,
    counts: Counts,
}

#[repr(align(64))]
struct Head {
    live: AtomicBool,
    /// The parent's index plus one (0: none, the root or a free slot). Written by `create` before `live` and cleared by `free` after it.
    parent: AtomicU32,
    /// The mark of a lowered limit: bit 0 set while a stocked counter may be above its limit (`set_limits`; counted in `Ledger::over`), bits 1 to 63
    /// a generation that every marking moves on, so a clear decided before a marking fails (`clear_over`).
    mark: AtomicU64,
    /// The effective limits (`Limits::effective`, and the two device limits).
    limit: [AtomicU64; COUNTERS],
}

#[repr(align(64))]
struct Counts {
    /// The counters (the job and everything below it, and the stock held for them).
    used: [AtomicU64; COUNTERS],
    /// The cells, on every hart, that name this job or a job below it, raised before a cell is filled and lowered once its amount is credited: never
    /// below the cells that hold an amount, so 0 lets a refusal skip the walk of the cells.
    held: AtomicU64,
}

impl Rec {
    /// A free record (a frame of its own: a record is 256 bytes, KT13).
    #[inline(never)]
    pub(crate) fn new() -> Rec {
        Rec {
            head: Head {
                live: AtomicBool::new(false),
                parent: AtomicU32::new(0),
                mark: AtomicU64::new(0),
                limit: core::array::from_fn(|_| AtomicU64::new(UNLIMITED)),
            },
            counts: Counts {
                used: core::array::from_fn(|_| AtomicU64::new(0)),
                held: AtomicU64::new(0),
            },
        }
    }
}

/// Eight cells, a cache line.
#[repr(align(64))]
struct Line([AtomicU64; 8]);

/// Lines of cells a hart's stock has: [`STOCK_CELLS`] cells at most.
const LINES: usize = STOCK_CELLS / 8;
const _: () = assert!(STOCK_CELLS.is_multiple_of(8));

/// Entries of a hart's hint table ([`Stock`]): eight job rows of [`STOCKED`] resources.
pub const HINTS: usize = 32;
const _: () = assert!(HINTS.is_multiple_of(STOCKED) && (HINTS / STOCKED).is_power_of_two());

/// The hint entry of job slot `i` and stock index `s`. The slot's higher bits are folded into the row, so that jobs a multiple of eight slots apart
/// (which the low bits alone would put together) have rows of their own **within one aligned block of 64 slots**; across blocks they may share
/// (slots 8 and 64, or 0 and 72).
const fn hint_of(i: u32, s: usize) -> usize {
    let row = (i ^ (i >> 3) ^ (i >> 6)) as usize % (HINTS / STOCKED);
    row.wrapping_mul(STOCKED).wrapping_add(s) % HINTS
}

// (OD515: the hints are on the header's line with `victim`, and cost a stock no line of its own)
#[cfg(not(any(loom, shuttle)))]
const _: () = {
    use core::mem::{offset_of, size_of};
    assert!(size_of::<Stock>() == 192);
    assert!(offset_of!(Stock, hint) / 64 == offset_of!(Stock, victim) / 64);
    assert!((offset_of!(Stock, hint) % 64).saturating_add(HINTS) <= 64);
};

/// One hart's stock (LGS3: public, so that the kernel keeps each hart's in its per-hart record, sized when the device tree's hart count is known,
/// as the commit's cells are): its header on a cache line of its own, its cells on lines of their own (`Line`), so no two harts' cells share a line.
/// A ledger uses the first `Config::cells` of its [`STOCK_CELLS`] cells.
#[repr(align(64))]
pub struct Stock {
    lines: [Line; LINES],
    /// The next cell to evict (the hart's own).
    victim: AtomicUsize,
    /// Where the hart last found the cell of each [`hint_of`] (OD515), so that a lookup costs the same wherever a boot left the cell. A **hint**: a
    /// lookup believes it only when the cell it names holds that job and resource, and scans otherwise, so any value at all is correct. The hart's
    /// own, on the header's line.
    hint: [AtomicU8; HINTS],
    /// Walks of the shared counters this hart made (`touches`).
    touches: AtomicU64,
    /// Charges made on this hart through the job ledger (`Ledger::note_charge`, LGS3: a page fault's section counts what it charged, T311).
    charges: AtomicU64,
}

impl Stock {
    /// An empty stock (the kernel's per-hart records hold one each, made at compile time).
    #[cfg(not(any(loom, shuttle)))]
    pub const fn new() -> Stock {
        Stock {
            lines: [const { Line([const { AtomicU64::new(EMPTY) }; 8]) }; LINES],
            victim: AtomicUsize::new(0),
            hint: [const { AtomicU8::new(0) }; HINTS],
            touches: AtomicU64::new(0),
            charges: AtomicU64::new(0),
        }
    }

    /// An empty stock (the model checkers' atomics are not made at compile time).
    #[cfg(any(loom, shuttle))]
    pub fn new() -> Stock {
        Stock {
            lines: core::array::from_fn(|_| Line(core::array::from_fn(|_| AtomicU64::new(EMPTY)))),
            victim: AtomicUsize::new(0),
            hint: core::array::from_fn(|_| AtomicU8::new(0)),
            touches: AtomicU64::new(0),
            charges: AtomicU64::new(0),
        }
    }

    /// The first `n` cells.
    fn cells(&self, n: usize) -> impl Iterator<Item = &AtomicU64> {
        self.lines.iter().flat_map(|l| l.0.iter()).take(n)
    }

    /// Cell `at` of the first `n`.
    fn cell(&self, at: usize, n: usize) -> Option<&AtomicU64> {
        if at >= n {
            return None;
        }
        self.lines.get(at / 8)?.0.get(at % 8)
    }
}

impl Default for Stock {
    fn default() -> Self {
        Stock::new()
    }
}

/// Where the harts' stocks are (LGS3): the kernel's are in its per-hart records (`percpu::PerHart::ledger_stock`), whose number is the started
/// harts' and may grow after the ledger is made (a hart not yet started has an empty stock); the host's in [`HostStocks`].
pub trait Stocks: Send + Sync {
    /// Hart `h`'s stock, if there is such a hart.
    fn stock(&self, h: usize) -> Option<&Stock>;
    /// How many harts have a stock (a drain visits `0..count`).
    fn count(&self) -> usize;
}

/// The host's stocks: one per hart, made with the ledger.
pub struct HostStocks(Vec<Stock>);

impl HostStocks {
    /// `harts` empty stocks (a frame of its own, KT13).
    #[inline(never)]
    pub fn new(harts: usize) -> HostStocks {
        let mut v = Vec::with_capacity(harts);
        for _ in 0..harts {
            v.push(Stock::new());
        }
        HostStocks(v)
    }
}

impl Stocks for HostStocks {
    fn stock(&self, h: usize) -> Option<&Stock> {
        self.0.get(h)
    }
    fn count(&self) -> usize {
        self.0.len()
    }
}

/// Which cells a drain empties.
#[derive(Clone, Copy)]
enum Scope {
    /// Cells of the job `root` or of a job below it; of one stock index, or of all.
    Subtree(u32, Option<usize>),
    /// Cells naming exactly this job (its death).
    Job(u32),
    /// Every cell of one hart.
    Hart(usize),
}

/// The ledger (see the module comment).
pub struct Ledger {
    /// The job slots (KLIM1): each slot's record is `JobSlot::rec`, reached by index with no lock; the table grows in chunks that never move.
    dir: alloc::sync::Arc<dyn JobDir>,
    stocks: alloc::boxed::Box<dyn Stocks>,
    /// The cells of a stock this ledger uses (`Config::cells`, at most [`STOCK_CELLS`]).
    cells: usize,
    batch: [u64; STOCKED],
    /// How many records have `over` set: 0 lets a credit put its amount in stock without looking at the chain's limits.
    over: AtomicU64,
}

impl Ledger {
    /// A ledger for `harts` harts with only the root job (live, unlimited), its stocks and its directory its own ([`HostStocks`], [`crate::job::HostJobDir`]).
    #[cfg(feature = "std-cells")]
    pub fn new(harts: usize, config: Config) -> Ledger {
        Ledger::with_capacity(harts, config, crate::job::HostJobDir::DEFAULT_CAPACITY)
    }

    /// [`Ledger::new`] with a directory of at most `slots` jobs (the model checkers' small worlds).
    #[cfg(feature = "std-cells")]
    pub fn with_capacity(harts: usize, config: Config, slots: u32) -> Ledger {
        Ledger::with_stocks(
            alloc::boxed::Box::new(HostStocks::new(harts)),
            alloc::sync::Arc::new(crate::job::HostJobDir::with_capacity(slots)),
            config,
        )
    }

    /// A ledger with only the root job (live, unlimited), which takes the directory's first slot, whose harts' stocks are `stocks` (the kernel's per-hart
    /// records).
    #[allow(clippy::expect_used)] // INVARIANT: a fresh directory's first slot is 0, and a directory's capacity is below `JOB_SLOTS_MAX` (boot-time checks)
    pub fn with_stocks(
        stocks: alloc::boxed::Box<dyn Stocks>,
        dir: alloc::sync::Arc<dyn JobDir>,
        config: Config,
    ) -> Ledger {
        // (every slot must fit a cell's job field, below `NO_JOB`: the one boot check that replaced the old fixed job count's build-time assert)
        assert!(
            dir.capacity() <= JOB_SLOTS_MAX,
            "the job directory's capacity is above what a stock cell names"
        );
        let root = dir.take().expect("the root job's slot");
        assert_eq!(root, 0, "the root job is slot 0 of a fresh directory");
        if let Some(r) = dir.slot(root) {
            r.rec().head.live.store(true, Ordering::Release);
        }
        // (a cell holds at most twice a batch, which must fit its amount field; a batch of 0 would stock nothing and is made 1)
        let batch = config.batch.map(|b| b.clamp(1, AMOUNT / 2));
        Ledger {
            dir,
            stocks,
            cells: config.cells.min(STOCK_CELLS),
            batch,
            over: AtomicU64::new(0),
        }
    }

    /// The harts the ledger keeps stock for.
    pub fn harts(&self) -> usize {
        self.stocks.count()
    }

    fn rec(&self, i: u32) -> Option<&Rec> {
        self.dir.slot(i).map(crate::job::JobSlot::rec)
    }

    fn live_rec(&self, id: JobId) -> Option<&Rec> {
        self.rec(id.index())
            .filter(|r| r.head.live.load(Ordering::Acquire))
    }

    /// Whether `id` names a live job.
    pub fn exists(&self, id: JobId) -> bool {
        self.live_rec(id).is_some()
    }

    fn parent_of(&self, i: u32) -> Option<u32> {
        self.rec(i)?
            .head
            .parent
            .load(Ordering::Acquire)
            .checked_sub(1)
    }

    /// Whether job `j` is `anc` or below it. Bounded by the tree's depth (a walk that meets a slot freed and reused meanwhile cannot loop).
    fn within(&self, j: u32, anc: u32) -> bool {
        let mut cur = j;
        for _ in 0..=JOB_DEPTH_MAX {
            if cur == anc {
                return true;
            }
            match self.parent_of(cur) {
                Some(p) => cur = p,
                None => return false,
            }
        }
        false
    }

    /// Count a walk of the shared counters by `hart` (the host count of LGS1's acceptance). Not counted under the model checkers (one more atomic).
    fn touch(&self, hart: usize) {
        #[cfg(not(any(loom, shuttle)))]
        if let Some(s) = self.stocks.stock(hart) {
            s.touches.fetch_add(1, Ordering::Relaxed);
        }
        #[cfg(any(loom, shuttle))]
        let _ = hart;
    }

    /// Walks of the shared counters made by `hart` so far (charges, credits and the cells' counts, each walk once).
    pub fn touches(&self, hart: usize) -> u64 {
        self.stocks
            .stock(hart)
            .map_or(0, |s| s.touches.load(Ordering::Relaxed))
    }

    /// Count a charge made on `hart` (LGS3, the job ledger's `charges`): a word of the hart's own stock line, written by its hart alone.
    pub fn note_charge(&self, hart: usize) {
        if let Some(s) = self.stocks.stock(hart) {
            s.charges.store(
                s.charges.load(Ordering::Relaxed).wrapping_add(1),
                Ordering::Relaxed,
            );
        }
    }

    /// The charges counted on `hart` so far (`note_charge`).
    pub fn charges_on(&self, hart: usize) -> u64 {
        self.stocks
            .stock(hart)
            .map_or(0, |s| s.charges.load(Ordering::Relaxed))
    }

    /// The charges counted on every hart.
    pub fn charges(&self) -> u64 {
        (0..self.stocks.count())
            .map(|h| self.charges_on(h))
            .fold(0, u64::wrapping_add)
    }

    /// Add `n` to counter `k` of `i` and every ancestor, refusing at the first level it would carry past its limit (or past `u64::MAX`, CNT1); a
    /// refusal takes back what was added below the refusing level, whose index it returns.
    fn chain_charge(&self, i: u32, k: usize, n: u64) -> Result<(), u32> {
        self.chain_charge_to(i, None, k, n)
    }

    /// `chain_charge` up to, **not including**, `stop` (a job on the chain; `None`: the whole chain): the levels below it are charged all or nothing, and `stop` and everything above
    /// it are not touched (STR5's transfer).
    fn chain_charge_to(&self, i: u32, stop: Option<u32>, k: usize, n: u64) -> Result<(), u32> {
        let (rmw, load) = orderings(k);
        let mut cur = Some(i);
        while let Some(c) = cur {
            if Some(c) == stop {
                break;
            }
            let (Some(rec), next) = (self.rec(c), self.parent_of(c)) else {
                self.undo(i, c, k, n);
                return Err(c);
            };
            let (Some(used), Some(limit)) = (rec.counts.used.get(k), rec.head.limit.get(k)) else {
                self.undo(i, c, k, n);
                return Err(c);
            };
            #[cfg(feature = "fault-ledger-check-then-add")]
            {
                // (the negative control: look, then add; two charges that both looked pass the limit together)
                let v = used.load(load);
                let lim = limit.load(load);
                if v.checked_add(n).is_none_or(|s| lim != UNLIMITED && s > lim) {
                    self.undo(i, c, k, n);
                    return Err(c);
                }
                used.fetch_add(n, rmw);
            }
            #[cfg(not(feature = "fault-ledger-check-then-add"))]
            {
                let mut v = used.load(load);
                let added = loop {
                    let lim = limit.load(load);
                    let Some(s) = v.checked_add(n).filter(|&s| lim == UNLIMITED || s <= lim) else {
                        self.undo(i, c, k, n);
                        return Err(c);
                    };
                    match used.compare_exchange(v, s, rmw, load) {
                        Ok(_) => break s,
                        Err(now) => v = now,
                    }
                };
                self.remark(c, k, limit, added);
            }
            cur = next;
        }
        Ok(())
    }

    /// After a charge raised stocked counter `k` of `c` to `s`: if a lowering of its limit raced the charge (the charge read the old limit), mark the
    /// record, so the lowering's clear, which may have looked before the charge landed, does not leave the counter above its limit unmarked (the
    /// charge's add, a fence, the look at the limit; the lowering's limit, its fence, its clear's look at the counter: a store-load pair).
    #[cfg_attr(feature = "fault-ledger-check-then-add", allow(dead_code))]
    fn remark(&self, c: u32, k: usize, limit: &AtomicU64, s: u64) {
        if cfg!(feature = "fault-ledger-charge-no-remark")
            || !(0..STOCKED).any(|x| stock_counter(x) == k)
        {
            return; // (the negative control: an in-flight charge passes a new limit unmarked)
        }
        fence(Ordering::SeqCst);
        let lim = limit.load(Ordering::SeqCst);
        if lim != UNLIMITED && s > lim {
            self.mark(c);
        }
    }

    /// Take `n` back from counter `k` of `i` and its ancestors below `stop` (a refused `chain_charge`'s rollback), and clear the marks of levels the
    /// rollback brought back within their limits.
    fn undo(&self, i: u32, stop: u32, k: usize, n: u64) {
        let mut cur = Some(i);
        while let Some(c) = cur {
            if c == stop {
                break;
            }
            let next = self.parent_of(c);
            self.sub(c, k, n);
            cur = next;
        }
        if self.over.load(Ordering::SeqCst) > 0 {
            self.clear_over(i);
        }
    }

    fn sub(&self, c: u32, k: usize, n: u64) {
        let (rmw, load) = orderings(k);
        if let Some(used) = self.rec(c).and_then(|r| r.counts.used.get(k)) {
            let was = sub_saturating(used, n, rmw, load);
            model_assert!(was >= n, "a credit of more than was charged");
        }
    }

    /// Credit `n` of counter `k` to `i` and every ancestor. Each level's parent is read before its counter moves.
    fn chain_credit(&self, i: u32, k: usize, n: u64) {
        self.chain_credit_to(i, None, k, n);
    }

    /// `chain_credit` up to, **not including**, `stop` (`None`: the whole chain).
    fn chain_credit_to(&self, i: u32, stop: Option<u32>, k: usize, n: u64) {
        let mut cur = Some(i);
        while let Some(c) = cur {
            if Some(c) == stop {
                break;
            }
            model_assert!(
                self.rec(c)
                    .is_some_and(|r| r.head.live.load(Ordering::Acquire)),
                "a credit to a freed job"
            );
            let next = self.parent_of(c);
            self.sub(c, k, n);
            cur = next;
        }
        if self.over.load(Ordering::SeqCst) > 0 {
            self.clear_over(i);
        }
    }

    /// A cell for `i` is about to be filled: `held` up along the chain.
    fn held_up(&self, i: u32) {
        let mut cur = Some(i);
        while let Some(c) = cur {
            let next = self.parent_of(c);
            if let Some(r) = self.rec(c) {
                r.counts.held.fetch_add(1, Ordering::SeqCst);
            }
            cur = next;
        }
    }

    /// A cell for `i` was emptied (its amount credited): `held` down along the chain.
    fn held_down(&self, i: u32) {
        let mut cur = Some(i);
        while let Some(c) = cur {
            let next = self.parent_of(c);
            if let Some(r) = self.rec(c) {
                let was = sub_saturating(&r.counts.held, 1, Ordering::AcqRel, Ordering::Acquire);
                model_assert!(was > 0, "a cell's count below 0");
            }
            cur = next;
        }
    }

    /// Whether some level of `i`'s chain has counter `k` above its limit (a lowered limit): no stock of `k` may be put in a cell for `i`.
    fn chain_over(&self, i: u32, k: usize) -> bool {
        // (`SeqCst`: `recheck`'s look after the mark of a lowering must see the lowered limit)
        let load = Ordering::SeqCst;
        let mut cur = Some(i);
        while let Some(c) = cur {
            let Some(r) = self.rec(c) else { return false };
            let (Some(u), Some(l)) = (r.counts.used.get(k), r.head.limit.get(k)) else {
                return false;
            };
            let lim = l.load(load);
            if lim != UNLIMITED && u.load(load) > lim {
                return true;
            }
            cur = self.parent_of(c);
        }
        false
    }

    /// Whether record `c` has any stocked counter above its limit.
    fn rec_over(&self, c: u32) -> bool {
        let Some(r) = self.rec(c) else { return false };
        (0..STOCKED).any(|s| {
            let k = stock_counter(s);
            let (Some(u), Some(l)) = (r.counts.used.get(k), r.head.limit.get(k)) else {
                return false;
            };
            let lim = l.load(Ordering::SeqCst);
            lim != UNLIMITED && u.load(Ordering::SeqCst) > lim
        })
    }

    /// Mark record `c` (a lowering of a stocked limit): the ledger's count first, then the bit with the generation moved on (so a clear that read the
    /// mark before this fails); the count given back if the bit was set already. The count is never below the bits set.
    fn mark(&self, c: u32) {
        let Some(r) = self.rec(c) else { return };
        self.over.fetch_add(1, Ordering::SeqCst);
        let mut w = r.head.mark.load(Ordering::SeqCst);
        loop {
            match r.head.mark.compare_exchange(
                w,
                w.wrapping_add(2) | 1,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => break,
                Err(now) => w = now,
            }
        }
        if w & 1 != 0 {
            self.over.fetch_sub(1, Ordering::SeqCst);
        }
    }

    /// Clear the mark of record `c` if it is set and every stocked counter is within its limit. The mark is read before the limits and cleared only if
    /// it is still that word: a marking after the read (which stores its limits first) makes the clear fail, and a marking before it shows its
    /// limits to the look.
    fn clear_mark(&self, c: u32) {
        let Some(r) = self.rec(c) else { return };
        let w = r.head.mark.load(Ordering::SeqCst);
        if w & 1 == 0 || self.rec_over(c) {
            return;
        }
        if cfg!(feature = "fault-ledger-clear-unversioned") {
            // (the negative control: the bit cleared whatever happened since the look; a lowering between the two loses its mark)
            if r.head.mark.fetch_and(!1, Ordering::SeqCst) & 1 != 0 {
                self.over.fetch_sub(1, Ordering::SeqCst);
            }
            return;
        }
        if r.head
            .mark
            .compare_exchange(w, w & !1, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            self.over.fetch_sub(1, Ordering::SeqCst);
        }
    }

    /// Clear the mark of every level of `i`'s chain that is back within its limits (a walk of the read-mostly heads; a level's counters are read only
    /// if it is marked).
    fn clear_over(&self, i: u32) {
        let mut cur = Some(i);
        while let Some(c) = cur {
            let next = self.parent_of(c);
            self.clear_mark(c);
            cur = next;
        }
    }

    /// Whether some level of `i`'s chain is marked (a walk of the read-mostly heads).
    fn chain_marked(&self, i: u32) -> bool {
        let mut cur = Some(i);
        while let Some(c) = cur {
            if self
                .rec(c)
                .is_some_and(|r| r.head.mark.load(Ordering::SeqCst) & 1 != 0)
            {
                return true;
            }
            cur = self.parent_of(c);
        }
        false
    }

    /// May stock of counter `k` be put in a cell for `i`? Not while a level of its chain is above its limit. One read of the ledger's count when no
    /// record is marked; otherwise the chain's marks, and the counters only of a chain with a mark (a job over its limit elsewhere costs a credit a
    /// walk of read-mostly lines, no more).
    fn may_stock(&self, i: u32, k: usize) -> bool {
        self.over.load(Ordering::SeqCst) == 0 || !self.chain_marked(i) || !self.chain_over(i, k)
    }

    /// Empty one cell whose word was `w` (not busy, naming a job): mark it busy, credit its amount, lower `held`, store it empty. False when the cell
    /// changed first.
    fn empty_cell(&self, hart: usize, cell: &AtomicU64, w: u64) -> bool {
        #[cfg(feature = "fault-ledger-take-no-busy")]
        {
            // (the negative control: the cell emptied at once and its amount credited after; a job's death between the two sees no cell, frees the
            // record, and the credit lands on a freed record)
            if cell
                .compare_exchange(w, EMPTY, Ordering::SeqCst, Ordering::SeqCst)
                .is_err()
            {
                return false;
            }
            self.give_back(hart, w);
            true
        }
        #[cfg(not(feature = "fault-ledger-take-no-busy"))]
        {
            if cell
                .compare_exchange(w, w | BUSY, Ordering::SeqCst, Ordering::SeqCst)
                .is_err()
            {
                return false;
            }
            self.give_back(hart, w);
            cell.store(EMPTY, Ordering::SeqCst);
            true
        }
    }

    /// Credit a taken cell's amount to its job's counters and lower its job's `held`.
    #[allow(clippy::cast_possible_truncation)] // INVARIANT: a cell's job field holds a slot index below `JOB_SLOTS_MAX` (not `NO_JOB`: callers check)
    fn give_back(&self, hart: usize, w: u64) {
        let j = job_of(w) as u32;
        let amount = amount_of(w);
        if amount > 0 {
            self.touch(hart);
            self.chain_credit(j, stock_counter(res_of(w)), amount);
        }
        self.touch(hart);
        self.held_down(j);
    }

    fn covers(&self, scope: Scope, w: u64) -> bool {
        let j = job_of(w);
        if j == NO_JOB {
            return false;
        }
        #[allow(clippy::cast_possible_truncation)]
        // INVARIANT: not NO_JOB, so a slot index below JOB_SLOTS_MAX
        let j = j as u32;
        match scope {
            Scope::Subtree(root, s) => s.is_none_or(|s| res_of(w) == s) && self.within(j, root),
            Scope::Job(i) => j == i,
            Scope::Hart(_) => true,
        }
    }

    /// Empty every cell of `scope`, on every hart (or on one). A cell another hart has busy is waited out: by a job's death (`Scope::Job`) until it is
    /// empty, by any other drain for at most `WAIT_SPINS` looks.
    fn drain(&self, hart: usize, scope: Scope) {
        if let Scope::Subtree(root, _) = scope {
            if self
                .rec(root)
                .is_none_or(|r| r.counts.held.load(Ordering::SeqCst) == 0)
            {
                return; // (no cell names the job or a job below it)
            }
        }
        for h in 0..self.stocks.count() {
            let Some(stock) = self.stocks.stock(h) else {
                continue;
            };
            if let Scope::Hart(only) = scope {
                if h != only {
                    continue;
                }
            }
            for cell in stock.cells(self.cells) {
                let mut spins = 0u32;
                loop {
                    let w = cell.load(Ordering::SeqCst);
                    if !self.covers(scope, w) {
                        break;
                    }
                    if w & BUSY != 0 {
                        // (another hart is crediting it, a few atomics with interrupts off: a death waits for it to finish, since the credit
                        // reaches the record; any other drain waits up to `WAIT_SPINS`, so that a refusal retries with the amount on the counters,
                        // and past that leaves it)
                        if matches!(scope, Scope::Job(_)) || spins < WAIT_SPINS {
                            spins = spins.saturating_add(1);
                            spin_loop();
                            continue;
                        }
                        break;
                    }
                    if self.empty_cell(hart, cell, w) {
                        break;
                    }
                }
            }
        }
    }

    /// The hart's cell for job `i` and stock index `s`, and its word (at most one not busy: only the hart fills its cells, it merges into an
    /// existing one, and a busy cell ends empty). The hinted cell first, then a scan (OD515).
    fn own_cell(&self, hart: usize, i: u32, s: usize) -> Option<(&AtomicU64, u64)> {
        self.look(hart, i, s).map(|(cell, w, _)| (cell, w))
    }

    /// [`Ledger::own_cell`], with the cells it read.
    fn look(&self, hart: usize, i: u32, s: usize) -> Option<(&AtomicU64, u64, usize)> {
        let stock = self.stocks.stock(hart)?;
        let hint = stock.hint.get(hint_of(i, s))?;
        let mine = |w: u64| {
            // (the negative control: any job's cell is believed; an empty one names none and is not)
            let job = if cfg!(feature = "fault-ledger-hint-unchecked") {
                job_of(w) != NO_JOB
            } else {
                job_of(w) == u64::from(i)
            };
            w & BUSY == 0 && job && res_of(w) == s
        };
        // (`Relaxed`: the hart's own, and no more than a place to look first)
        let first = usize::from(hint.load(Ordering::Relaxed));
        if let Some(cell) = stock.cell(first, self.cells) {
            let w = cell.load(Ordering::Acquire);
            if mine(w) {
                // (in the model builds and the host's debug builds, never the kernel's: what the hint gave is what a scan gives. Only this hart
                // fills its cells, so no other may hold the pair, whatever drains run meanwhile)
                #[cfg(all(
                    any(loom, shuttle, all(debug_assertions, not(target_os = "none"))),
                    not(feature = "fault-ledger-hint-unchecked")
                ))]
                assert!(
                    (0..self.cells).filter(|&at| at != first).all(|at| stock
                        .cell(at, self.cells)
                        .is_none_or(|c| !mine(c.load(Ordering::Acquire)))),
                    "the hinted cell is not the one a scan finds"
                );
                return Some((cell, w, 1));
            }
        }
        for at in 0..self.cells {
            let cell = stock.cell(at, self.cells)?;
            let w = cell.load(Ordering::Acquire);
            if w & BUSY == 0 && job_of(w) == u64::from(i) && res_of(w) == s {
                // (a cell's index fits: `STOCK_CELLS` is the most there are)
                hint.store(u8::try_from(at).unwrap_or(0), Ordering::Relaxed);
                return Some((cell, w, at.saturating_add(2)));
            }
        }
        None
    }

    /// For the model checks: the cells a lookup of `hart`'s cell for `id`, `r` reads (the hinted one counted), `None` when it has none.
    #[doc(hidden)]
    pub fn looks(&self, hart: usize, id: JobId, r: Resource) -> Option<usize> {
        self.look(hart, id.index(), stock_index(r)?)
            .map(|(_, _, n)| n)
    }

    /// For the model checks: whether a lookup on `hart` for `id`, `r` finds the cell a scan of every cell finds (none: none).
    #[doc(hidden)]
    pub fn hint_agrees(&self, hart: usize, id: JobId, r: Resource) -> bool {
        let (Some(stock), Some(s)) = (self.stocks.stock(hart), stock_index(r)) else {
            return true;
        };
        let scanned = stock.cells(self.cells).find(|c| {
            let w = c.load(Ordering::Acquire);
            w & BUSY == 0 && job_of(w) == u64::from(id.index()) && res_of(w) == s
        });
        let hinted = self.own_cell(hart, id.index(), s).map(|(c, _)| c);
        match (scanned, hinted) {
            (Some(a), Some(b)) => core::ptr::eq(a, b),
            (None, None) => true,
            _ => false,
        }
    }

    /// For the model checks: put `value` in a hint entry of `hart`'s stock. No value may change what the ledger does.
    #[doc(hidden)]
    pub fn scramble_hint(&self, hart: usize, entry: usize, value: u8) {
        if let Some(h) = self
            .stocks
            .stock(hart)
            .and_then(|st| st.hint.get(entry % HINTS))
        {
            h.store(value, Ordering::Relaxed);
        }
    }

    /// Take `n` from the hart's cell for `i`, `s`: true on a hit.
    fn take(&self, hart: usize, i: u32, s: usize, n: u64) -> bool {
        let Some((cell, mut w)) = self.own_cell(hart, i, s) else {
            return false;
        };
        loop {
            if w & BUSY != 0 || job_of(w) != u64::from(i) || res_of(w) != s {
                return false; // (emptied by a drain meanwhile)
            }
            let a = amount_of(w);
            if a < n {
                return false;
            }
            match take_word(cell, w, with_amount(w, a.saturating_sub(n))) {
                Ok(()) => return true,
                Err(now) => w = now,
            }
        }
    }

    /// Put `amount` of stock index `s` (already charged to the counters) in the hart's cells for `i`: merged into its cell (past the cap, a batch is
    /// kept and the rest credited), or in an empty cell, or (a miss's batch, `evict`) in place of the next victim (whose amount is credited); with
    /// no room, or a limit of the chain lowered below its counter, it is credited.
    fn stock(&self, hart: usize, i: u32, s: usize, amount: u64, evict: bool) {
        if amount == 0 {
            return;
        }
        let k = stock_counter(s);
        if hart >= self.harts() || !self.may_stock(i, k) {
            self.touch(hart);
            self.chain_credit(i, k, amount);
            return;
        }
        if self.merge(hart, i, s, amount) {
            self.recheck(hart, i, s);
            return;
        }
        if !evict && !self.has_empty(hart) {
            // (a credit evicts nothing: with no cell of its own and none empty it goes to the counters)
            self.touch(hart);
            self.chain_credit(i, k, amount);
            return;
        }
        let b = self.batch.get(s).copied().unwrap_or(1);
        let (keep, excess) = if amount > b.saturating_mul(2) {
            (b, amount.saturating_sub(b))
        } else {
            (amount, 0)
        };
        if excess > 0 {
            self.touch(hart);
            self.chain_credit(i, k, excess);
        }
        self.touch(hart);
        self.held_up(i);
        if self.place(hart, word(i, s, keep), evict) {
            self.recheck(hart, i, s);
        } else {
            // (every cell busy with a drain: the amount goes back)
            self.touch(hart);
            self.chain_credit(i, k, keep);
            self.touch(hart);
            self.held_down(i);
        }
    }

    /// Merge `amount` into the hart's cell for `i`, `s`, if it has one: past twice the batch the cell keeps a batch and the rest is credited.
    fn merge(&self, hart: usize, i: u32, s: usize, amount: u64) -> bool {
        let b = self.batch.get(s).copied().unwrap_or(1);
        while let Some((cell, w)) = self.own_cell(hart, i, s) {
            let sum = amount_of(w).saturating_add(amount);
            let keep = if sum <= b.saturating_mul(2) { sum } else { b };
            if cell
                .compare_exchange(w, with_amount(w, keep), Ordering::SeqCst, Ordering::Acquire)
                .is_ok()
            {
                if keep < sum {
                    self.touch(hart);
                    self.chain_credit(i, stock_counter(s), sum.saturating_sub(keep));
                }
                return true;
            }
        }
        false
    }

    /// Whether the hart has an empty cell.
    fn has_empty(&self, hart: usize) -> bool {
        self.stocks.stock(hart).is_some_and(|st| {
            st.cells(self.cells)
                .any(|c| c.load(Ordering::Acquire) == EMPTY)
        })
    }

    /// Put the cell word `new` in one of the hart's cells: an empty one (only this hart fills its cells, so one it saw empty stays empty), or with
    /// `evict` the next victim that is not busy, whose amount is credited first. False when there is no room.
    fn place(&self, hart: usize, new: u64, evict: bool) -> bool {
        let Some(stock) = self.stocks.stock(hart) else {
            return false;
        };
        for cell in stock.cells(self.cells) {
            if cell
                .compare_exchange(EMPTY, new, Ordering::SeqCst, Ordering::Acquire)
                .is_ok()
            {
                return true;
            }
        }
        if !evict {
            return false;
        }
        let n = self.cells;
        let start = stock.victim.load(Ordering::Relaxed);
        for t in 0..n {
            let at = start.wrapping_add(t).checked_rem(n).unwrap_or(0);
            let Some(cell) = stock.cell(at, n) else {
                continue;
            };
            let w = cell.load(Ordering::SeqCst);
            if w & BUSY != 0 {
                continue;
            }
            if cell
                .compare_exchange(w, w | BUSY, Ordering::SeqCst, Ordering::Acquire)
                .is_ok()
            {
                if job_of(w) != NO_JOB {
                    self.give_back(hart, w);
                }
                cell.store(new, Ordering::SeqCst);
                stock.victim.store(at.wrapping_add(1), Ordering::Relaxed);
                return true;
            }
        }
        false
    }

    /// After a cell for `i` was filled: if a lowering of a limit began meanwhile (it stores its limits and marks before its drain, and this look is
    /// after the fill, each side with a `SeqCst` fence between) and the chain is now above a limit, the cell is emptied again; either this look or the
    /// lowering's drain sees the other.
    fn recheck(&self, hart: usize, i: u32, s: usize) {
        if cfg!(feature = "fault-ledger-no-recheck") {
            return; // (the negative control: a fill that does not look again)
        }
        // (the fill, then this fence, then the looks; a lowering's mark, its fence, then its drain: a store-load pair, `held_up` before the fill)
        fence(Ordering::SeqCst);
        if self.may_stock(i, stock_counter(s)) {
            return;
        }
        if let Some((cell, w)) = self.own_cell(hart, i, s) {
            let _ = self.empty_cell(hart, cell, w);
        }
    }

    /// Charge `n` of `r` to `id` and every ancestor, all or nothing, on `hart`. From the hart's stock when it covers the charge; otherwise the counters
    /// (with a batch for the stock when it fits); a refusal of the counters drains the refusing level's subtree on every hart and tries again, and
    /// is answered (`Exceeded`) only when the counters still refuse.
    pub fn charge(&self, hart: usize, id: JobId, r: Resource, n: u64) -> Result<(), JobError> {
        // (inlined, not a call: this is on the deepest kernel paths, and the budget of their stacks counts every frame, KT13)
        self.charge_core(hart, id, r, n).map_err(|(e, _)| e)
    }

    /// [`Ledger::charge`] that also says **which job refused** (STR6, STR25: the level whose count is the answer's `a2`): the slot index of the lowest job on the chain whose limit the
    /// charge would pass, once the drain every refusal makes has left nothing in the cells that could have paid for it. `None` for a job that is not there.
    pub fn charge_lvl(
        &self,
        hart: usize,
        id: JobId,
        r: Resource,
        n: u64,
    ) -> Result<(), (JobError, Option<u32>)> {
        self.charge_core(hart, id, r, n)
    }

    #[inline(always)]
    fn charge_core(
        &self,
        hart: usize,
        id: JobId,
        r: Resource,
        n: u64,
    ) -> Result<(), (JobError, Option<u32>)> {
        let i = id.index();
        let k = counter(r);
        // (a hit first: a cell naming the job holds its charge, so the job is live, and the hit reads only the hart's own line)
        if let Some(s) = stock_index(r) {
            if n > 0 && self.take(hart, i, s, n) {
                return Ok(());
            }
        }
        if !self.exists(id) {
            return Err((JobError::NoSuchJob, None));
        }
        let Some(s) = stock_index(r) else {
            self.touch(hart);
            return self
                .chain_charge(i, k, n)
                .map_err(|at| (JobError::Exceeded, Some(at)));
        };
        let b = self.batch.get(s).copied().unwrap_or(1);
        if n > 0 && n < b && hart < self.harts() {
            self.touch(hart);
            // (n < b, a batch fits 32 bits: no overflow)
            if self.chain_charge(i, k, n.saturating_add(b)).is_ok() {
                self.stock(hart, i, s, b, true);
                return Ok(());
            }
        }
        self.charge_exact(hart, i, k, s, n)
    }

    /// The exact charge with drain before refusal (see `charge`).
    fn charge_exact(
        &self,
        hart: usize,
        i: u32,
        k: usize,
        s: usize,
        n: u64,
    ) -> Result<(), (JobError, Option<u32>)> {
        let mut drained: Option<u32> = None;
        loop {
            self.touch(hart);
            let at = match self.chain_charge(i, k, n) {
                Ok(()) => return Ok(()),
                Err(at) => at,
            };
            if cfg!(feature = "fault-ledger-no-drain") {
                return Err((JobError::Exceeded, Some(at)));
            }
            // (`at` and `drained` are both on the chain: refused at or below a level already drained is final)
            if drained.is_some_and(|d| self.within(at, d)) {
                return Err((JobError::Exceeded, Some(at)));
            }
            self.drain(hart, Scope::Subtree(at, Some(s)));
            drained = Some(at);
        }
    }

    /// The lowest job that is `a` or above it and `b` or above it, as a slot index (STR5): `None` when either job has no chain to the root (it is gone). A walk of at most
    /// `JOB_DEPTH_MAX + 1` links up each side, so it is bounded by the depth of the tree and not by the number of jobs.
    fn common_ancestor(&self, a: u32, b: u32) -> Option<u32> {
        let mut above = [u32::MAX; JOB_DEPTH_MAX as usize + 2];
        let mut n = 0usize;
        let mut cur = Some(a);
        while let Some(c) = cur {
            *above.get_mut(n)? = c;
            n = n.checked_add(1)?;
            cur = self.parent_of(c);
        }
        let mut cur = Some(b);
        let mut steps = 0usize;
        while let Some(c) = cur {
            if above.get(..n)?.contains(&c) {
                return Some(c);
            }
            steps = steps.checked_add(1)?;
            if steps > above.len() {
                return None;
            }
            cur = self.parent_of(c);
        }
        None
    }

    /// Move `n` of `r` that is charged to `from` onto `to`, in one step that counts no job twice (STR5, OD394): the jobs from `to` up to, **not including**, the lowest job above
    /// both (their common ancestor) are charged, all or nothing and with the limits of those levels, and then the jobs from `from` up to it are credited. The common ancestor and
    /// everything above it, the machine's commit among them, are not touched by the direct move (they hold the page before and after; the stocked move's miss-fill charges the receiver's whole chain by a batch,
    /// as a charge's miss does, so for that moment a charger under a nearly full ancestor can be refused for the batch in flight, which no drain reaches: the move itself is never refused for it, since a
    /// refused fill goes on to the direct move), so `charge` then `credit` is not the same: it would count the
    /// shared ancestors twice for a moment and refuse a move near a limit that the move does not pass. `Exceeded` when a level below the common ancestor would pass its limit
    /// (after the drain every refusal makes, as `charge`'s), `NoSuchJob` for a job that is not live; nothing changes on an error. The harts' stock is used first, as a charge's
    /// is (`transfer_stocked`: no shared counter is written when the hart's cell covers the move); the counters below the common ancestor are written directly when it does not.
    pub fn transfer(
        &self,
        hart: usize,
        from: JobId,
        to: JobId,
        r: Resource,
        n: u64,
    ) -> Result<(), JobError> {
        self.transfer_core(hart, from, to, r, n).map_err(|(e, _)| e)
    }

    /// [`Ledger::transfer`] that also says which job refused (the slot index of the level below the common ancestor that would pass its limit; STR6).
    pub fn transfer_lvl(
        &self,
        hart: usize,
        from: JobId,
        to: JobId,
        r: Resource,
        n: u64,
    ) -> Result<(), (JobError, Option<u32>)> {
        self.transfer_core(hart, from, to, r, n)
    }

    #[inline(always)]
    fn transfer_core(
        &self,
        hart: usize,
        from: JobId,
        to: JobId,
        r: Resource,
        n: u64,
    ) -> Result<(), (JobError, Option<u32>)> {
        if !self.exists(from) || !self.exists(to) {
            return Err((JobError::NoSuchJob, None));
        }
        if n == 0 || from == to {
            return Ok(());
        }
        let stop = self
            .common_ancestor(from.index(), to.index())
            .ok_or((JobError::NoSuchJob, None))?;
        if self.transfer_stocked(hart, from, to, r, n) {
            return Ok(());
        }
        // (the negative control: the receiver's whole chain is charged and the sender's whole chain credited, as a `charge` then a `credit` would)
        let stop = if cfg!(feature = "fault-ledger-transfer-charges-all") {
            u32::MAX
        } else {
            stop
        };
        let k = counter(r);
        let mut drained: Option<u32> = None;
        loop {
            self.touch(hart);
            let at = match self.chain_charge_to(to.index(), Some(stop), k, n) {
                Ok(()) => break,
                Err(at) => at,
            };
            let Some(s) = stock_index(r) else {
                return Err((JobError::Exceeded, Some(at)));
            };
            if cfg!(feature = "fault-ledger-no-drain")
                || drained.is_some_and(|d| self.within(at, d))
            {
                return Err((JobError::Exceeded, Some(at)));
            }
            self.drain(hart, Scope::Subtree(at, Some(s)));
            drained = Some(at);
        }
        self.touch(hart);
        self.chain_credit_to(from.index(), Some(stop), k, n);
        Ok(())
    }

    /// The move through the harts' stock (OD224 (2): a store's fault writes no shared counter when it can help it): a cell of this hart that names `to` holds charge already
    /// on `to`'s chain (counters up to the root), so taking `n` from it makes `n` of `to`'s usage and leaves every counter as it was, and `n` put in the cell of `from` (or
    /// credited from it, as any credit) takes the same from `from`'s usage; a job's usage is its counter less the cells below it, so each level's usage changes exactly as
    /// the direct move's does, the common ancestor's and those above it with no change at all. A cell that does not cover the move is filled as a charge's miss fills it
    /// (`n + batch` on `to`'s chain, the batch into the cell: refused at a limit, it is the direct move's turn, after its drain). False: the move is not made; the caller
    /// goes on to the counters.
    #[inline(never)]
    fn transfer_stocked(&self, hart: usize, from: JobId, to: JobId, r: Resource, n: u64) -> bool {
        // (the negative control `fault-ledger-transfer-charges-all` is the direct move's alone)
        if cfg!(feature = "fault-ledger-transfer-charges-all") || hart >= self.harts() {
            return false;
        }
        let Some(s) = stock_index(r) else {
            return false;
        };
        let b = self.batch.get(s).copied().unwrap_or(1);
        if self.take(hart, to.index(), s, n) {
            // (the sender's side: into its cell, or, past the cap, the counters)
            if !cfg!(feature = "fault-ledger-transfer-stock-leaks") {
                self.stock(hart, from.index(), s, n, false);
            }
            return true;
        }
        if n < b {
            self.touch(hart);
            // (n < b, a batch fits 32 bits: no overflow)
            if self
                .chain_charge(to.index(), counter(r), n.saturating_add(b))
                .is_ok()
            {
                self.stock(hart, to.index(), s, b, true);
                if !cfg!(feature = "fault-ledger-transfer-stock-leaks") {
                    self.stock(hart, from.index(), s, n, false);
                }
                return true;
            }
        }
        false
    }

    /// Give back `n` of `r` that a charge to `id` took, on `hart` (J2: once, by the caller's bookkeeping): into the hart's cell for the job when it
    /// is stocked (past twice the batch the cell keeps a batch and the rest goes to the counters), else to the counters.
    pub fn credit(&self, hart: usize, id: JobId, r: Resource, n: u64) {
        if n == 0 {
            return;
        }
        model_assert!(self.exists(id), "a credit to a job that is gone");
        let i = id.index();
        let k = counter(r);
        match stock_index(r) {
            Some(s) if hart < self.harts() => self.stock(hart, i, s, n, false),
            _ => {
                self.touch(hart);
                self.chain_credit(i, k, n);
            }
        }
    }

    /// Charge `n` of device resource `r` to `id` and every ancestor, all or nothing (exact: not stocked).
    pub fn charge_io(&self, id: JobId, r: IoResource, n: u64) -> Result<(), JobError> {
        if !self.exists(id) {
            return Err(JobError::NoSuchJob);
        }
        self.chain_charge(id.index(), io_counter(r), n)
            .map_err(|_| JobError::Exceeded)
    }

    /// Give back what `charge_io` took.
    pub fn credit_io(&self, id: JobId, r: IoResource, n: u64) {
        if n > 0 {
            self.chain_credit(id.index(), io_counter(r), n);
        }
    }

    /// Fill slot `id` (free; chosen by the caller, which owns the slots) as a child of `parent` with `limits`, charging one job to the parent and
    /// every ancestor (`Exceeded` when one is at its limit on jobs; nothing changes then). `NoSuchJob` for a parent that is not live,
    /// `TooManyJobs` for a slot outside the table or already live.
    pub fn create(
        &self,
        hart: usize,
        id: JobId,
        parent: JobId,
        limits: &Limits,
    ) -> Result<(), JobError> {
        if !self.exists(parent) {
            return Err(JobError::NoSuchJob);
        }
        let Some(rec) = self.rec(id.index()) else {
            return Err(JobError::TooManyJobs);
        };
        if rec.head.live.load(Ordering::Acquire) || id == JobId::ROOT {
            return Err(JobError::TooManyJobs);
        }
        self.touch(hart);
        self.chain_charge(parent.index(), JOBS, 1)
            .map_err(|_| JobError::Exceeded)?;
        for u in &rec.counts.used {
            model_assert!(u.load(Ordering::Acquire) == 0, "a free slot with usage");
        }
        model_assert!(
            rec.counts.held.load(Ordering::Acquire) == 0,
            "a free slot with stock"
        );
        self.store_limits(rec, limits);
        rec.head
            .parent
            .store(parent.index().saturating_add(1), Ordering::Release);
        rec.head.live.store(true, Ordering::Release);
        Ok(())
    }

    /// Store `limits` in `rec`; true when a stocked limit went down.
    fn store_limits(&self, rec: &Rec, limits: &Limits) -> bool {
        let mut lowered = false;
        for r in RESOURCES {
            let k = counter(r);
            if let Some(l) = rec.head.limit.get(k) {
                let new = limits.effective(r);
                let old = l.swap(new, Ordering::SeqCst);
                lowered |= stock_index(r).is_some() && new < old;
            }
        }
        for (r, new) in [
            (IoResource::MappedPages, limits.io_pages),
            (IoResource::Vectors, limits.io_vectors),
        ] {
            if let Some(l) = rec.head.limit.get(io_counter(r)) {
                l.store(new, Ordering::SeqCst);
            }
        }
        lowered
    }

    /// Change `id`'s limits (usage above a new limit is not an error: later charges are refused until it is back under). A stocked limit lowered
    /// drains the stock of the job and every job below it, and while a counter of the chain is above its limit no credit is put in stock below it.
    /// The caller serialises the changes of one job's limits (LGS3: under the job's lock), as each limit is stored on its own.
    pub fn set_limits(&self, hart: usize, id: JobId, limits: &Limits) -> Result<(), JobError> {
        let rec = self.live_rec(id).ok_or(JobError::NoSuchJob)?;
        let i = id.index();
        // (the limits, then the mark, then a fence, then the drain: a fill that `recheck` did not see marked is seen by the drain; a clear that read
        // the mark before this marking fails)
        if self.store_limits(rec, limits) {
            self.mark(i);
            fence(Ordering::SeqCst);
            self.drain(hart, Scope::Subtree(i, None));
        }
        self.clear_over(i);
        Ok(())
    }

    /// Empty every cell, on every hart, of `id` and the jobs below it (what a lowered limit does; a debug or administrative drain).
    pub fn drain_job(&self, hart: usize, id: JobId) {
        self.drain(hart, Scope::Subtree(id.index(), None));
    }

    /// Empty every cell of hart `of` (a hart going offline), from `hart`.
    pub fn drain_hart(&self, hart: usize, of: usize) {
        self.drain(hart, Scope::Hart(of));
    }

    /// Job `id`'s last use is gone (no charge to it can start): its cells are emptied on every hart (waiting out any another hart is crediting),
    /// its record freed, one job credited to its parent and every ancestor, and its head reset (JBO1) in the same step. Its usage is 0 by then
    /// (debug-asserted on the counters once the cells are drained: the one check of it, for `Jobs::release` too). The root is never freed.
    pub fn free(&self, hart: usize, id: JobId, heads: Option<&crate::jobhead::JobHeads>) {
        if id == JobId::ROOT {
            return;
        }
        let i = id.index();
        let Some(rec) = self.live_rec(id) else { return };
        self.drain(hart, Scope::Job(i));
        // (the check that the job uses nothing, exact here and only here: its stock is on the counters and nothing more can reach them, as `drain`
        // waited out every cell that named it; `usage` before the drain could count stock in motion as usage, T355)
        for (k, u) in rec.counts.used.iter().enumerate() {
            let left = u.load(Ordering::SeqCst);
            model_assert!(
                left == 0,
                "a freed job still has usage: {left} on counter {k}"
            );
        }
        model_assert!(
            rec.counts.held.load(Ordering::SeqCst) == 0,
            "a freed job still has stock"
        );
        if rec.head.mark.fetch_and(!1, Ordering::SeqCst) & 1 != 0 {
            self.over.fetch_sub(1, Ordering::SeqCst);
        }
        let parent = self.parent_of(i);
        rec.head.live.store(false, Ordering::Release);
        rec.head.parent.store(0, Ordering::Release);
        if let Some(h) = heads {
            h.reset(id);
        }
        if let Some(p) = parent {
            self.touch(hart);
            self.chain_credit(p, JOBS, 1);
        }
    }

    /// The counter of `r` for `id`: its usage and everything below it, **plus** the stock held for them (0 for a job that is not live).
    pub fn counted(&self, id: JobId, r: Resource) -> u64 {
        let k = counter(r);
        self.live_rec(id)
            .and_then(|rec| rec.counts.used.get(k))
            .map_or(0, |u| u.load(orderings(k).1))
    }

    /// The job's own effective limit on `r` as the counters hold it (`Limits::effective`; `UNLIMITED` for a job that is not live).
    pub fn limit(&self, id: JobId, r: Resource) -> u64 {
        self.live_rec(id)
            .and_then(|rec| rec.head.limit.get(counter(r)))
            .map_or(crate::job::UNLIMITED, |l| l.load(Ordering::Acquire))
    }

    /// The job's own limit on device resource `r` (`UNLIMITED` for none, or for a job that is not live).
    pub fn io_limit(&self, id: JobId, r: IoResource) -> u64 {
        self.live_rec(id)
            .and_then(|rec| rec.head.limit.get(io_counter(r)))
            .map_or(crate::job::UNLIMITED, |l| l.load(Ordering::Acquire))
    }

    /// The stock of `r` held on every hart for `id` and the jobs below it.
    pub fn stocked(&self, id: JobId, r: Resource) -> u64 {
        let Some(s) = stock_index(r) else { return 0 };
        let i = id.index();
        let mut sum = 0u64;
        for h in 0..self.stocks.count() {
            let Some(stock) = self.stocks.stock(h) else {
                continue;
            };
            for cell in stock.cells(self.cells) {
                let w = cell.load(Ordering::SeqCst);
                if self.covers(Scope::Subtree(i, Some(s)), w) {
                    sum = sum.saturating_add(amount_of(w));
                }
            }
        }
        sum
    }

    /// What `id` and everything below it use (the JOB topic): each counter less the stock held for them, so exact when nothing runs at the same time.
    /// The counter and the cells are read one after the other, and "nothing runs" includes another hart emptying one of these cells (another job's
    /// charge that evicts it, an ancestor's drain): what it moves between the two reads is counted as usage, and a cell filled between them (a
    /// miss's batch) is subtracted from a counter reading that does not include it. Not a figure to assert on while other harts charge or drain.
    pub fn usage(&self, id: JobId) -> Option<Usage> {
        let rec = self.live_rec(id)?;
        let mut v = [0u64; RESOURCES.len()];
        for (slot, r) in v.iter_mut().zip(RESOURCES) {
            let k = counter(r);
            let counted = rec.counts.used.get(k).map_or(0, |u| u.load(orderings(k).1));
            let held = if cfg!(feature = "fault-ledger-report-no-stock") {
                0
            } else {
                self.stocked(id, r)
            };
            *slot = counted.saturating_sub(held);
        }
        let [processes, threads, pages, jobs, objects, ipc_bytes, kernel_bytes, large_pages] = v;
        Some(Usage {
            processes,
            threads,
            pages,
            jobs,
            objects,
            ipc_bytes,
            kernel_bytes,
            large_pages,
        })
    }

    /// What `id` and everything below it use of `r`: the counter less the stock held for it (the one resource of [`Ledger::usage`], for a caller that reads
    /// one: `None` for a job that is not live).
    pub fn used(&self, id: JobId, r: Resource) -> Option<u64> {
        self.live_rec(id)?;
        Some(self.counted(id, r).saturating_sub(self.stocked(id, r)))
    }

    /// What `id` and everything below it use of device resource `r`.
    pub fn io_usage(&self, id: JobId, r: IoResource) -> Option<u64> {
        let k = io_counter(r);
        self.live_rec(id)?
            .counts
            .used
            .get(k)
            .map(|u| u.load(Ordering::Acquire))
    }
}
