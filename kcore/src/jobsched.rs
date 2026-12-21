//! Per-job CPU accounting (SCHED-SMP-SPEC 4.10, task 8): what each job's threads ran, in nanoseconds, and how much of that was
//! real-time-band time in the current 100 ms window (`rt_used`, the number 4.5's budget is compared with; enforcement is task 25).
//!
//! One record per job slot, all atomics: a hart charges the running thread's job on the switch and timer paths **without a lock**
//! (the scheduler's own lock is the hart's run queue). `cpu` only grows. `rt_used` is packed with the window it belongs to in one word, so that
//! a charge at a window boundary is a single compare-and-swap: two harts charging the same job across the boundary cannot lose an
//! addition or keep one from the old window (the window id has 28 bits, 310 days at 100 ms; a longer boot saturates it, which only
//! stops the used figure from restarting).

use crate::job::JobDir;
use crate::sched2::{Time, RT_WINDOW};
use crate::sync::{AtomicU64, Ordering};

const USED_BITS: u32 = 36; // up to 68 s of RT time in a window. A job's budget is at most one window (100 ms, `job::RT_WINDOW_NS`), however many harts it runs on (4096 at most, OD279: 410 s if every one ran RT the whole window), and `used` saturates, so a figure past 68 s still reads as over the budget
const USED_MASK: u64 = (1 << USED_BITS) - 1;
const WINDOW_MAX: u64 = (1 << (64 - USED_BITS)) - 1;

pub(crate) struct JobSched {
    /// Bumped when the slot is reused: a thread of the earlier job that is charged late carries the old generation and is dropped.
    generation: AtomicU64,
    /// The job's RT budget per window, mirrored from its limits (`set_budget`); a full window until told otherwise.
    budget: AtomicU64,
    /// The CPU time of the job's threads and of every job's below it that has been **flushed** to the records ([`CpuCells`]), ever (KLIM12): the JOB topic's
    /// `cpu_ns` is this plus the harts' pending cells, so it follows the harts, not the jobs. Never decreases (the time of a job that ended stays in the jobs
    /// above it); starts from 0 when the slot is used again.
    cpu: AtomicU64,
    /// `window << USED_BITS | used`.
    rt: AtomicU64,
}

impl JobSched {
    /// A fresh record: generation 0, a full window's budget, no time.
    pub(crate) fn new() -> JobSched {
        JobSched {
            generation: AtomicU64::new(0),
            budget: AtomicU64::new(RT_WINDOW),
            cpu: AtomicU64::new(0),
            rt: AtomicU64::new(0),
        }
    }
}

/// Pending CPU time, per hart (KLIM12, OD406: no shared word written on every charge). Each hart has [`CELLS`] words, each naming a job slot, the slot's
/// generation (its low 5 bits) and the nanoseconds that hart has run for that job and not yet added to the records. A charge is one compare-and-swap on a
/// word of **the hart's own** cache line; the climb up the job's ancestors (`JOB_DEPTH_MAX` adds on shared words) happens when a cell is evicted, is full
/// (2^30 ns, about a second) or its job ends, not on every charge. A reader sums the records and every cell whose job is at or below the job it reads
/// ([`CpuCells::pending_within`]): `harts x CELLS` loads and a climb of at most 16 for each cell in use. The table is `harts x CELLS x 8` bytes (64 bytes a hart),
/// made at boot with the ledger; a job's slot is no heavier for it.
///
/// **No ordering pair.** Every update of a cell is a compare-and-swap of that one word (the owner's add, an eviction, the death of a job or the reuse of its slot,
/// which take the cell's contents by swapping the word to empty), so a cell's contents go to the records once, whoever takes them. A reader's sum is exact when
/// nothing charges at the time, and while charges run it may count a flushed amount twice or miss it once (the ledger's `usage` has the same note): the figure is
/// a diagnostic. The records' adds are `Relaxed`: nothing is published through them.
pub struct CpuCells {
    dir: alloc::sync::Arc<dyn JobDir>,
    harts: usize,
    cells: alloc::boxed::Box<[AtomicU64]>,
}

/// Cells a hart keeps.
pub const CELLS: usize = 8;
const AMOUNT_BITS: u32 = 30;
const AMOUNT_MASK: u64 = (1 << AMOUNT_BITS) - 1;
const GEN_SHIFT: u32 = AMOUNT_BITS;
const GEN_MASK: u64 = 0x1f;
const SLOT_SHIFT: u32 = 35;
const NO_SLOT: u64 = (1 << 29) - 1;
const EMPTY: u64 = NO_SLOT << SLOT_SHIFT;

const fn cell(slot: u32, gen: u32, amount: u64) -> u64 {
    ((slot as u64) << SLOT_SHIFT) | ((gen as u64 & GEN_MASK) << GEN_SHIFT) | (amount & AMOUNT_MASK)
}

#[allow(
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    clippy::as_conversions
)] // INVARIANT: an amount is below 2^30 and a sum of two below 2^31; a cell index is below `CELLS`; slots and generations are bit fields of one word
impl CpuCells {
    /// Cells for `harts` harts (at least one) over the records of `dir`. The count is the harts counted when the ledger is made (1 at boot); a hart beyond it **shares** cell sets (`hart_cells` wraps): every cell is
    /// a compare-and-swap word, so sharing costs contention on the line, not accuracy, and the sizing is left (MAX_HARTS sets would be 256 KiB of boot memory for a diagnostic figure).
    pub fn new(dir: alloc::sync::Arc<dyn JobDir>, harts: usize) -> CpuCells {
        let harts = harts.max(1);
        CpuCells {
            dir,
            harts,
            cells: (0..harts.saturating_mul(CELLS))
                .map(|_| AtomicU64::new(EMPTY))
                .collect(),
        }
    }

    /// The bytes the cells take (boot memory).
    pub fn bytes(&self) -> usize {
        self.cells.len().saturating_mul(8)
    }

    fn rec(&self, slot: u32) -> Option<&JobSched> {
        self.dir.slot(slot).map(crate::job::JobSlot::sched)
    }

    fn parent_slot(&self, slot: u32) -> Option<u32> {
        self.dir.slot(slot).and_then(|s| s.head().parent_slot())
    }

    fn hart_cells(&self, hart: usize) -> &[AtomicU64] {
        let h = hart.checked_rem(self.harts).unwrap_or(0);
        self.cells.get(h * CELLS..(h + 1) * CELLS).unwrap_or(&[])
    }

    /// Add `amount` to the job in `slot` and every job above it, **if the record's generation is still `gen`** (low 5 bits): a flush of a job that has gone is dropped.
    /// A job that ends while the climb runs (`retire` moves its generation, then the head's parent is cleared) has its share go on up from the parent the free
    /// recorded (`unlink_parent`), so a cell that was taken before `retire` looked is not lost; a slot already used again takes none of it (the hops above the first are not checked again, as before: a diagnostic figure).
    fn flush(&self, slot: u32, gen: u32, amount: u64) {
        let mask = GEN_MASK as u32;
        let now = |r: &JobSched| r.generation.load(Ordering::Acquire) as u32 & mask;
        let Some(r) = self.rec(slot) else { return };
        if amount == 0 || now(r) != gen & mask {
            return;
        }
        r.cpu.fetch_add(amount, Ordering::Relaxed);
        let mut at = self.parent_slot(slot);
        if slot != 0 && now(r) != gen & mask {
            // (the job ended meanwhile: the parent just read may be the next job's, or none)
            let recorded = self
                .dir
                .slot(slot)
                .and_then(crate::job::JobSlot::unlink_parent);
            // (read first, the generation again after: the value is the ended job's only if the slot has not moved on since, which the second load shows)
            at = if now(r) == gen.wrapping_add(1) & mask {
                recorded
            } else {
                None
            };
        }
        self.climb_from(at, amount);
    }

    /// The adds, no check, from the job in `slot` up.
    fn climb(&self, slot: u32, amount: u64) {
        if let Some(r) = self.rec(slot) {
            r.cpu.fetch_add(amount, Ordering::Relaxed);
        }
        self.climb_from(self.parent_slot(slot), amount);
    }

    /// The adds to `at` and the jobs above it (at most `JOB_DEPTH_MAX - 1`).
    fn climb_from(&self, mut at: Option<u32>, amount: u64) {
        for _ in 1..crate::job::JOB_DEPTH_MAX {
            let Some(s) = at else { break };
            if let Some(r) = self.rec(s) {
                r.cpu.fetch_add(amount, Ordering::Relaxed);
            }
            at = self.parent_slot(s);
        }
    }

    /// The slot is made a job's (`Jobs::create`, before its parent is written): what an earlier job's cells held for it is dropped and its generation moves on, so a
    /// flush of the earlier job that is still climbing finds the slot another's.
    pub(crate) fn begin(&self, slot: u32) {
        if let Some(r) = self.rec(slot) {
            r.generation.fetch_add(1, Ordering::AcqRel);
        }
        self.forget(slot);
    }

    /// Hart `hart` ran for `ran` nanoseconds for the job in `slot` (generation `gen`): one compare-and-swap on one of the hart's own words, or, when none is
    /// to be had (a word taken by a swap meanwhile, four times over), the climb at once. Never waits.
    fn add(&self, hart: usize, slot: u32, gen: u32, ran: u64) {
        let mine = self.hart_cells(hart);
        if ran == 0 {
            return;
        }
        if ran > AMOUNT_MASK {
            return self.flush(slot, gen, ran);
        }
        let fresh = cell(slot, gen, ran);
        for _ in 0..4 {
            let mut free = None;
            let mut moved = false;
            for c in mine {
                let w = c.load(Ordering::Acquire);
                if w == EMPTY {
                    free = free.or(Some(c));
                    continue;
                }
                if w >> SLOT_SHIFT != u64::from(slot) {
                    continue;
                }
                let sum = (w & AMOUNT_MASK) + ran;
                let same_job = (w >> GEN_SHIFT) & GEN_MASK == u64::from(gen) & GEN_MASK;
                let (next, spill) = if !same_job {
                    (fresh, 0) // (a cell of an earlier job of the slot: dropped, as the record's generation says of it)
                } else if sum > AMOUNT_MASK {
                    (EMPTY, sum)
                } else {
                    (w + ran, 0)
                };
                if c.compare_exchange(w, next, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
                {
                    self.flush(slot, gen, spill);
                    return;
                }
                moved = true;
                break;
            }
            if moved {
                continue;
            }
            if let Some(c) = free {
                if c.compare_exchange(EMPTY, fresh, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
                {
                    return;
                }
                continue;
            }
            // (every cell is in use: the one this slot maps to is given up, its time going up its job's chain)
            let c = &mine[slot as usize % CELLS];
            let w = c.load(Ordering::Acquire);
            if w != EMPTY
                && c.compare_exchange(w, fresh, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
            {
                self.flush(
                    (w >> SLOT_SHIFT) as u32,
                    (w >> GEN_SHIFT) as u32,
                    w & AMOUNT_MASK,
                );
                return;
            }
        }
        self.flush(slot, gen, ran);
    }

    /// The job in `slot` ended: its generation moves on (so charges that come later are dropped) and what the harts hold for it goes up the chain, which is still
    /// whole (the caller clears the parent after this).
    pub(crate) fn retire(&self, slot: u32) {
        let Some(r) = self.rec(slot) else { return };
        let old = r.generation.fetch_add(1, Ordering::AcqRel) as u32;
        for c in &*self.cells {
            let w = c.load(Ordering::Acquire);
            if w >> SLOT_SHIFT == u64::from(slot)
                && c.compare_exchange(w, EMPTY, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
                && (w >> GEN_SHIFT) & GEN_MASK == u64::from(old) & GEN_MASK
            {
                self.climb(slot, w & AMOUNT_MASK);
            }
        }
    }

    /// The slot is used again: what any hart still holds for it is of an earlier job and is dropped.
    fn forget(&self, slot: u32) {
        for c in &*self.cells {
            let w = c.load(Ordering::Acquire);
            if w >> SLOT_SHIFT == u64::from(slot) {
                let _ = c.compare_exchange(w, EMPTY, Ordering::AcqRel, Ordering::Acquire);
            }
        }
    }

    /// What the harts hold, not yet in the records, for `job` and the jobs below it.
    fn pending_within(&self, job: u32) -> u64 {
        let mut sum = 0u64;
        for c in &*self.cells {
            let w = c.load(Ordering::Acquire);
            let s = w >> SLOT_SHIFT;
            if s == NO_SLOT {
                continue;
            }
            let Some(r) = self.rec(s as u32) else {
                continue;
            };
            if (r.generation.load(Ordering::Relaxed) as u32 as u64) & GEN_MASK
                != (w >> GEN_SHIFT) & GEN_MASK
            {
                continue; // a job that has gone
            }
            let mut at = Some(s as u32);
            for _ in 0..crate::job::JOB_DEPTH_MAX {
                let Some(x) = at else { break };
                if x == job {
                    sum = sum.saturating_add(w & AMOUNT_MASK);
                    break;
                }
                at = self.parent_slot(x);
            }
        }
        sum
    }
}

/// The accounting records of every job slot (KLIM1: a view of the job directory's slots, `JobSlot::sched`).
pub struct JobSchedTable {
    dir: alloc::sync::Arc<dyn JobDir>,
    cells: alloc::sync::Arc<CpuCells>,
}

#[cfg(feature = "std-cells")]
impl Default for JobSchedTable {
    fn default() -> Self {
        Self::new()
    }
}

/// A thread's tag of its job (`ThreadSched::job`): `generation << 32 | slot`.
const fn tag_slot(tag: u64) -> u32 {
    tag as u32
}

const fn tag_gen(tag: u64) -> u32 {
    (tag >> 32) as u32
}

impl JobSchedTable {
    /// A table over a host directory of its own (the tests that need no ledger).
    #[cfg(feature = "std-cells")]
    pub fn new() -> JobSchedTable {
        JobSchedTable::on(alloc::sync::Arc::new(
            crate::job::HostJobDir::with_capacity(crate::job::HostJobDir::DEFAULT_CAPACITY),
        ))
    }

    /// The accounting records of the slots of `dir`, with cells of their own for one hart (the tests that need no ledger: a job that ends is not told to the cells).
    pub fn on(dir: alloc::sync::Arc<dyn JobDir>) -> JobSchedTable {
        let cells = alloc::sync::Arc::new(CpuCells::new(dir.clone(), 1));
        JobSchedTable { dir, cells }
    }

    /// The accounting records of the ledger's slots with the ledger's cells ([`Jobs::cpu_cells`]): a job that ends hands what the harts hold for it up its chain.
    pub fn over(jobs: &crate::job::Jobs) -> JobSchedTable {
        JobSchedTable {
            dir: jobs.dir().clone(),
            cells: jobs.cpu_cells().clone(),
        }
    }

    fn rec(&self, job: u32) -> Option<&JobSched> {
        self.dir.slot(job).map(crate::job::JobSlot::sched)
    }

    /// The slot's generation now, the 32 bits a tag keeps.
    fn gen_of(r: &JobSched) -> u32 {
        r.generation.load(Ordering::Relaxed) as u32
    }

    /// What a thread of the job in slot `job` keeps as its `ThreadSched.job`: the slot's generation now above the slot (KLIM1: 32 bits each; the slot was 8
    /// bits when there were 256 jobs). A charge whose tag is not the slot's current one belongs to a job that has gone and is dropped.
    pub fn tag(&self, job: u32) -> u64 {
        let g = self.rec(job).map_or(0, Self::gen_of);
        (u64::from(g) << 32) | u64::from(job)
    }

    /// A job slot is (re)used: start from nothing (and charges tagged before this are dropped).
    pub fn reset(&self, job: u32) {
        if let Some(r) = self.rec(job) {
            r.generation.fetch_add(1, Ordering::Relaxed);
            self.cells.forget(job);
            r.cpu.store(0, Ordering::Relaxed);
            r.rt.store(0, Ordering::Relaxed);
        }
    }

    /// A thread of `job` ran for `ran` nanoseconds that ended at `now`; `rt_base`: its **base** priority is in the real-time band
    /// (time run on a donated priority is not the job's, 4.5). The part of the interval before the window that `now` is in belongs
    /// to the window that is over and is not counted in `rt_used`.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: nanosecond counts far below u64::MAX within a boot; the window id is clamped
    pub fn charge(&self, tag: u64, ran: Time, rt_base: bool, now: Time) {
        self.charge_on(0, tag, ran, rt_base, now);
    }

    /// [`JobSchedTable::charge`] by hart `hart` (KLIM12: its own cells take the time).
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: as `charge`
    pub fn charge_on(&self, hart: usize, tag: u64, ran: Time, rt_base: bool, now: Time) {
        let Some(r) = self.rec(tag_slot(tag)) else {
            return;
        };
        if Self::gen_of(r) != tag_gen(tag) {
            return; // the job this thread belonged to is gone and the slot is someone else's
        }
        self.cells.add(hart, tag_slot(tag), tag_gen(tag), ran);
        if !rt_base || ran == 0 {
            return;
        }
        let window = (now / RT_WINDOW).min(WINDOW_MAX);
        let inside = ran.min(now - now / RT_WINDOW * RT_WINDOW);
        let mut cur = r.rt.load(Ordering::Relaxed);
        loop {
            let (w, used) = (cur >> USED_BITS, cur & USED_MASK);
            if w > window {
                return; // a charge for a window that is already over (this hart's clock reads a little behind another's): dropped
            }
            // (the part before the boundary belongs to the window that is over: nothing reads it again)
            let kept = if w == window { used + inside } else { inside };
            let next = (window << USED_BITS) | kept.min(USED_MASK);
            match r
                .rt
                .compare_exchange_weak(cur, next, Ordering::Relaxed, Ordering::Relaxed)
            {
                Ok(_) => return,
                Err(seen) => cur = seen,
            }
        }
    }

    /// The job's RT budget per window changed (job creation, `job_set_sched`).
    pub fn set_budget(&self, job: u32, ns: u64) {
        if let Some(r) = self.rec(job) {
            r.budget.store(ns, Ordering::Relaxed);
        }
    }

    /// Mirror job `id`'s RT budget from its limits (after the job is made). Read and mirrored in one hold of the job's lock (OLF4), so of two
    /// calls that sync at once neither leaves an older value. One job's lock: a job's creation costs nothing of the other jobs.
    pub fn sync_budget(&self, jobs: &crate::job::Jobs, id: crate::job::JobId) {
        let _ = jobs.with_sched_locked(id, |s, _| self.set_budget(id.index(), s.rt_budget));
    }

    /// Has the job a thread of tag `tag` belongs to used its RT budget in the window `now` is in? (A tag of a gone job: no.)
    pub fn exhausted(&self, tag: u64, now: Time) -> bool {
        let Some(r) = self.rec(tag_slot(tag)) else {
            return false;
        };
        if Self::gen_of(r) != tag_gen(tag) {
            return false;
        }
        self.rt_used(tag_slot(tag), now) >= r.budget.load(Ordering::Relaxed)
    }

    /// The RT time left in the job's budget for the window `now` is in (`None` for a tag of a gone job).
    pub fn rt_left(&self, tag: u64, now: Time) -> Option<u64> {
        let r = self.rec(tag_slot(tag))?;
        if Self::gen_of(r) != tag_gen(tag) {
            return None;
        }
        Some(
            r.budget
                .load(Ordering::Relaxed)
                .saturating_sub(self.rt_used(tag_slot(tag), now)),
        )
    }

    /// The CPU time of the job's threads and of the jobs below it, nanoseconds, ever (KLIM12: one load; the JOB topic's `cpu_ns`).
    pub fn cpu(&self, job: u32) -> u64 {
        self.rec(job).map_or(0, |r| {
            r.cpu
                .load(Ordering::Relaxed)
                .saturating_add(self.cells.pending_within(job))
        })
    }

    /// RT-band nanoseconds the job's threads have run in the window that `now` is in.
    pub fn rt_used(&self, job: u32, now: Time) -> u64 {
        let Some(r) = self.rec(job) else { return 0 };
        let v = r.rt.load(Ordering::Relaxed);
        if v >> USED_BITS == (now / RT_WINDOW).min(WINDOW_MAX) {
            v & USED_MASK
        } else {
            0
        }
    }
}
