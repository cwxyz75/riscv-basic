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

/// The accounting records of every job slot (KLIM1: a view of the job directory's slots, `JobSlot::sched`).
pub struct JobSchedTable {
    dir: alloc::sync::Arc<dyn JobDir>,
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

    /// The accounting records of the slots of `dir` (the ledger's, `Jobs::dir`).
    pub fn on(dir: alloc::sync::Arc<dyn JobDir>) -> JobSchedTable {
        JobSchedTable { dir }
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
            r.cpu.store(0, Ordering::Relaxed);
            r.rt.store(0, Ordering::Relaxed);
        }
    }

    /// A thread of `job` ran for `ran` nanoseconds that ended at `now`; `rt_base`: its **base** priority is in the real-time band
    /// (time run on a donated priority is not the job's, 4.5). The part of the interval before the window that `now` is in belongs
    /// to the window that is over and is not counted in `rt_used`.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: nanosecond counts far below u64::MAX within a boot; the window id is clamped
    pub fn charge(&self, tag: u64, ran: Time, rt_base: bool, now: Time) {
        let Some(r) = self.rec(tag_slot(tag)) else {
            return;
        };
        if Self::gen_of(r) != tag_gen(tag) {
            return; // the job this thread belonged to is gone and the slot is someone else's
        }
        r.cpu.fetch_add(ran, Ordering::Relaxed);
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

    /// Mirror every live job's RT budget from its limits (after `job_set_sched`, which clamps the jobs below): the whole table in one step, for the tests.
    pub fn sync_budgets(&self, jobs: &crate::job::Jobs) {
        jobs.for_each_live(|id| self.sync_budget(jobs, id));
    }

    /// One step of [`JobSchedTable::sync_budgets`] (KLIM1, KW1): `crate::job::JOB_WALK_BUDGET` slots from `*cursor`, which moves on. True while slots
    /// remain: the caller passes its preemption point between steps.
    pub fn sync_budgets_step(&self, jobs: &crate::job::Jobs, cursor: &mut u32) -> bool {
        jobs.live_step(cursor, crate::job::JOB_WALK_BUDGET, |id| {
            self.sync_budget(jobs, id);
        })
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

    /// The job's total CPU time, nanoseconds (its own threads only; a subtree is summed by the caller).
    pub fn cpu(&self, job: u32) -> u64 {
        self.rec(job).map_or(0, |r| r.cpu.load(Ordering::Relaxed))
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
