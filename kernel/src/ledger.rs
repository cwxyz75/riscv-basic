//! The frame ledger (T294, OD187, OD192, KERNEL-V1-SPEC 4.7): every frame in use has an owner, and every owner is charged to a job or is
//! the kernel's own reserve. This module reads both sides and says whether they agree.
//!
//! **The physical side** (`in_use`): the frames the database has handed out and not been given back, less the ones in the harts'
//! frame caches (free). They are held by the VMOs (plain, hidden, dying, detached, and DMA), the page tables of the processes and the
//! kernel's own table, the kernel stacks' pages, the heap (grown pages, slabs, pool) and the IOMMU's structures; one more term, the
//! `baseline`, is what boot left that none of those count (read once, before the first process runs).
//!
//! **The charged side** (the root job's usage, which holds every job's): `Pages` is the frames the VMOs hold, the DMA VMOs' pages, what
//! the address spaces have prepaid (no frame yet), the page-table estimate each process was charged (an upper bound of the tables it
//! holds: exact charging comes with T297), and four pages for each user thread (its kernel stack).
//!
//! Three identities, each exact when nothing moves (a snapshot read while another hart works can be torn, so the audit takes the first of
//! a few snapshots that agree; a real violation does not go away between them):
//!
//! * **L1, no frame without an owner**: `in_use == vmo + dma + tables + kstack + heap + iommu + baseline`.
//! * **L2, no frame without a payer**: `pages_used == vmo + dma + prepaid + table_charge + 4 * threads`.
//! * **L3, a table is never bigger than its charge**: for each process, the table frames it holds are at most the pages it was charged for them.
//!
//! The kernel's heap is in bytes, not frames, and its high-water and retained capacity make an absolute bound meaningless; what each kind of
//! record holds is charged (`kcore::job::THREAD_RECORD_BYTES` and the like) and the suite's `kernel_records_are_charged_for_what_they_hold`
//! measures each kind against its charge.
#![allow(dead_code)]

use crate::kmem::{self, DirectMap};
use crate::user;
use core::sync::atomic::{AtomicI64, Ordering};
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
    pub pages_used: u64,
    pub prepaid: u64,
    pub table_charge: u64,
    pub threads: u64,
    pub kernel_bytes: u64,
    pub processes: u64,
    /// Processes whose tables are bigger than what they were charged for (L3), and by how many frames in all.
    pub table_over: u64,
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
        pages_used: 0,
        prepaid: 0,
        table_charge: 0,
        threads: 0,
        kernel_bytes: 0,
        processes: 0,
        table_over: 0,
    };
}

/// The frames boot left that no term counts (set once by [`init`]).
static BASELINE_FRAMES: AtomicI64 = AtomicI64::new(0);

/// Read the processes' side of the books.
#[inline(never)]
fn read_processes(t: &mut Terms, s: &ksys::UserState) {
    for p in s.procs.values() {
        let frames = PageTable::from_root(p.aspace.root()).table_frames(&DirectMap, true);
        let charged: u64 = p.table_charge.values().sum();
        t.user_tables += frames;
        t.table_charge += charged;
        if frames > charged {
            t.table_over += frames - charged;
        }
        t.processes += 1;
    }
}

/// Read the frame database and the job books.
#[inline(never)]
fn read_books(t: &mut Terms) {
    let k = kmem::get();
    let total = k.mm.db.total() as u64;
    let free = k.mm.db.free_count() as u64;
    t.vmo = k.vmos.frames_held();
    t.dma = k.vmos.dma_frames();
    t.prepaid = k.jobs.prepaid();
    let u = k.jobs.usage(JobId::ROOT).unwrap_or_default();
    t.pages_used = u.get(Resource::Pages);
    t.threads = u.get(Resource::Threads);
    t.kernel_bytes = u.get(Resource::KernelBytes);
    t.in_use = total - free - kmem::cached_frames() as u64;
}

/// Read every term once.
pub fn read() -> Terms {
    let mut t = Terms::ZERO;
    user::locked_state(|s| {
        read_processes(&mut t, s);
        read_books(&mut t);
    });
    t.kernel_tables = kmem::kernel_table().table_frames(&DirectMap, false);
    t.kstack = crate::kstack::leaf_frames_held() as u64;
    t.heap = crate::heap::leaf_frames_held() as u64;
    t.iommu = crate::iommu::directory_frames() as u64;
    t
}

/// Take the baselines: what boot left that no term counts. Called once, on the boot hart, after the kernel's own tests and before the first
/// process is made.
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: frame counts below 2^40 as i64
pub fn init() {
    let t = read();
    BASELINE_FRAMES.store(t.in_use as i64 - owned(&t), Ordering::Relaxed);
}

/// Frames the terms account for (everything but the baseline).
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: sums of frame counts below 2^40
fn owned(t: &Terms) -> i64 {
    (t.vmo + t.dma + t.user_tables + t.kernel_tables + t.kstack + t.heap + t.iommu) as i64
}

/// The identities of the module comment against one reading: `Ok`, or the number of the one that does not hold.
pub fn check(t: &Terms) -> Result<(), u64> {
    if l1(t) != 0 {
        return Err(1);
    }
    if l2(t) != 0 {
        return Err(2);
    }
    if t.table_over != 0 {
        return Err(3);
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
    t.pages_used as i64
        - (t.vmo + t.dma + t.prepaid + t.table_charge + t.threads * ksys::KSTACK_PAGES) as i64
}

/// Say what one reading found, to the console (a function for each identity, so that no frame of this module is large).
fn report(t: &Terms, code: u64) {
    match code {
        1 => report_l1(t),
        2 => report_l2(t),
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
        "ledger:   kernel stacks {}, heap {}, IOMMU {}",
        t.kstack, t.heap, t.iommu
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
        "ledger:   VMOs {}, DMA {}, prepaid {}",
        t.vmo, t.dma, t.prepaid
    );
    let _ = writeln!(
        c,
        "ledger:   table estimates {}, {} threads of {} pages",
        t.table_charge,
        t.threads,
        ksys::KSTACK_PAGES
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

/// How many snapshots the audit takes before it gives up.
const TRIES: usize = 100;

/// Read until one reading balances (another hart may be in the middle of a call: a reading taken then can be torn, a state that is wrong
/// stays wrong); when none does, the last reading goes to the console and the number of the identity it breaks (1 to 3) is the answer.
/// Takes the object lock for each reading, so it is not called with that lock held.
pub fn audit() -> Result<(), u64> {
    let mut last = (Terms::ZERO, 0);
    for i in 0..TRIES {
        let t = read();
        match check(&t) {
            Ok(()) => return Ok(()),
            Err(code) => last = (t, code),
        }
        for _ in 0..(i * 1000) {
            core::hint::spin_loop();
        }
    }
    report(&last.0, last.1);
    Err(last.1)
}

/// `debug_stat` 230: audit the ledger; 0 when it balances, else the number of the identity that does not (the reading goes to the console).
pub fn stat() -> u64 {
    audit().err().unwrap_or(0)
}
