//! Per-job CPU accounting (SCHED-SMP-SPEC 4.10, task 8): what each job's threads ran, in nanoseconds, and how much of that was
//! real-time-band time in the current 100 ms window (`rt_used`, the number 4.5's budget is compared with; enforcement is task 25).
//!
//! One record per job slot, all atomics: a hart charges the running thread's job on the switch and timer paths **without a lock**
//! (the scheduler's own lock is the hart's run queue). `cpu` only grows. `rt_used` is packed with the window it belongs to in one word, so that
//! a charge at a window boundary is a single compare-and-swap: two harts charging the same job across the boundary cannot lose an
//! addition or keep one from the old window (the window id has 28 bits, 310 days at 100 ms; a longer boot saturates it, which only
//! stops the used figure from restarting).

use crate::job::MAX_JOBS;
use crate::sched2::{Time, RT_WINDOW};
use crate::sync::{AtomicU64, Ordering};
use alloc::vec::Vec;

const USED_BITS: u32 = 36; // up to 68 s of RT time in a window. A job's budget is at most one window (100 ms, `job::RT_WINDOW_NS`), however many harts it runs on (4096 at most, OD279: 410 s if every one ran RT the whole window), and `used` saturates, so a figure past 68 s still reads as over the budget
const USED_MASK: u64 = (1 << USED_BITS) - 1;
const WINDOW_MAX: u64 = (1 << (64 - USED_BITS)) - 1;

struct JobSched {
    /// Bumped when the slot is reused: a thread of the earlier job that is charged late carries the old generation and is dropped.
    generation: AtomicU64,
    /// The job's RT budget per window, mirrored from its limits (`set_budget`); a full window until told otherwise.
    budget: AtomicU64,
    cpu: AtomicU64,
    /// `window << USED_BITS | used`.
    rt: AtomicU64,
}

/// The accounting records of every job slot.
pub struct JobSchedTable {
    recs: Vec<JobSched>,
}

impl Default for JobSchedTable {
    fn default() -> Self {
        Self::new()
    }
}

impl JobSchedTable {
    pub fn new() -> JobSchedTable {
        JobSchedTable {
            recs: (0..MAX_JOBS)
                .map(|_| JobSched {
                    generation: AtomicU64::new(0),
                    budget: AtomicU64::new(RT_WINDOW),
                    cpu: AtomicU64::new(0),
                    rt: AtomicU64::new(0),
                })
                .collect(),
        }
    }

    fn rec(&self, job: u32) -> Option<&JobSched> {
        self.recs.get(job as usize)
    }

    /// What a thread of the job in slot `job` keeps as its `ThreadSched.job`: the slot and the slot's generation now (8 bits of slot,
    /// `MAX_JOBS` is 256). A charge whose tag is not the slot's current one belongs to a job that has gone and is dropped.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: the generation is masked to 24 bits and the slot is below 256
    pub fn tag(&self, job: u32) -> u32 {
        let g = self.rec(job).map_or(0, |r| {
            r.generation.load(Ordering::Relaxed) as u32 & 0xff_ffff
        });
        (g << 8) | (job & 0xff)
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
    pub fn charge(&self, tag: u32, ran: Time, rt_base: bool, now: Time) {
        let Some(r) = self.rec(tag & 0xff) else {
            return;
        };
        if r.generation.load(Ordering::Relaxed) as u32 & 0xff_ffff != tag >> 8 {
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

    /// Mirror every live job's RT budget from its limits (after `job_set_sched`, which clamps the jobs below).
    pub fn sync_budgets(&self, jobs: &crate::job::Jobs) {
        jobs.for_each_live(|id| self.sync_budget(jobs, id));
    }

    /// Has the job a thread of tag `tag` belongs to used its RT budget in the window `now` is in? (A tag of a gone job: no.)
    pub fn exhausted(&self, tag: u32, now: Time) -> bool {
        let Some(r) = self.rec(tag & 0xff) else {
            return false;
        };
        if r.generation.load(Ordering::Relaxed) as u32 & 0xff_ffff != tag >> 8 {
            return false;
        }
        self.rt_used(tag & 0xff, now) >= r.budget.load(Ordering::Relaxed)
    }

    /// The RT time left in the job's budget for the window `now` is in (`None` for a tag of a gone job).
    pub fn rt_left(&self, tag: u32, now: Time) -> Option<u64> {
        let r = self.rec(tag & 0xff)?;
        if r.generation.load(Ordering::Relaxed) as u32 & 0xff_ffff != tag >> 8 {
            return None;
        }
        Some(
            r.budget
                .load(Ordering::Relaxed)
                .saturating_sub(self.rt_used(tag & 0xff, now)),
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
