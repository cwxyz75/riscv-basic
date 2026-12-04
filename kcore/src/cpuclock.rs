//! CPU-time clocks (OF2, KERNEL-V1-SPEC 3.6 as amended 2026-12-03, SCHED-SMP-SPEC 4.10): what a timer on the CPU clock of a thread or of a process needs of the
//! scheduler, and what the scheduler needs of the timer table.
//!
//! **The clocks.** A thread's CPU clock is the CPU time its scheduler record keeps (`ThreadSched::cpu`, the figure `object_get_info`'s THREAD topic shows). A
//! process's CPU clock is the sum of what all its threads have run, live and ended: a record of the [`ClockTable`] (one per live process, named by a
//! [`ClockTag`] the process object and each of its threads' scheduler records carry), to which every charge of a thread of the process adds (one relaxed add at
//! the charge the scheduler makes anyway, on the switch and timer paths; no lock; the table is made once at boot, like `jobsched`'s, so no process can fail to
//! have its clock for want of memory, and nothing allocates when one is charged). The two clocks stop while their threads do not run: a blocked, sleeping or suspended thread accrues nothing, which is the whole
//! reason for a CPU clock.
//!
//! **How a hart notices.** The timer table (`crate::timer`) keeps, for each subject, the earliest deadline of its armed CPU timers and gives it to the
//! scheduler: `ThreadSched::cpu_alarm` for a thread, `ClockTable::alarm` for a process. The charge of a thread (`HartRq::charge`) tests it: a thread with no
//! CPU timer and no process clock pays one comparison (`NEVER`); one whose clock reaches its alarm raises its hart's *hit* flag. The hart's next event
//! (`HartRq::next_event`) is, while such a thread runs, the time its clock would reach the alarm if it ran on: for a thread, `now + (alarm - cpu)`; for a
//! process, `now + ceil((alarm - accrued) / k)` where `k` is the most threads of the process that can run at once (its live threads, at most the harts
//! online), because the process's clock runs `k` times as fast as the wall clock when `k` of its threads run: the hart arms for the earliest the alarm
//! can be reached, so the interrupt is never late for it and is, at worst, early (the hart then arms again for what is left, which shrinks at each
//! step). Nothing periodic is added (OD131). The timer interrupt that finds the hit flag runs `timer::TimerSet::expire_cpu` under the object lock.
//!
//! **The bound.** A CPU timer fires at the first timer interrupt on or after the moment its clock reaches the deadline. That moment is when the alarm event
//! the hart armed comes due, so the lateness is that of any timer interrupt (the interrupt latency: SCHED-SMP-SPEC 4.11's), plus, for a process, up to `k - 1`
//! times it in CPU time (the other threads run on meanwhile). A deadline already passed when the timer is set fires in the call. There is no slack on a CPU
//! clock: the alarm is exact.

use crate::sync::{AtomicU64, Ordering};
use alloc::vec::Vec;

/// No alarm: a thread or a process with no armed CPU timer.
pub const NEVER: u64 = u64::MAX;

/// What a timer is set on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Subject {
    /// The monotonic clock: no subject.
    None,
    /// The CPU clock of the thread with this scheduler id.
    Thread(u64),
    /// The CPU clock of the process whose record in the [`ClockTable`] this tag names.
    Process(ClockTag),
}

/// Names one process's record in the [`ClockTable`]: the slot and the generation of its use (0 is no clock). A tag whose slot has been reused is stale, and every
/// call that takes one answers as for a process that is gone.
pub type ClockTag = u32;

/// The bits of a tag that are the slot (the rest is the generation); a tag is 32 bits to keep the scheduler's per-thread record small (KT13).
const SLOT_BITS: u32 = 10;

/// The least time a process's alarm is armed ahead, when it is not reached yet (nanoseconds).
pub const MIN_STEP: u64 = 20_000;

/// How many processes' clocks the table holds (the process backstop is at most `limits::AS_HELD_MOST`, 64, today; T214 raises it and this must follow).
pub const MAX_PROC_CLOCKS: usize = 1 << SLOT_BITS;

struct Rec {
    /// The generation of the slot's use; bumped when the slot is handed out, so a tag of an earlier use is dropped.
    generation: AtomicU64,
    /// Handed out and not yet freed (1) or free (0).
    used: AtomicU64,
    /// What the threads of the process have run, nanoseconds, as charged by the scheduler (a thread's last interval is charged when it stops running or when a
    /// reader brings the accounts up to date). Only grows.
    accrued: AtomicU64,
    /// The earliest CPU time (on this clock) a timer waits for: [`NEVER`] if none.
    alarm: AtomicU64,
    /// The threads of the process that exist and have not ended.
    threads: AtomicU64,
}

/// The CPU clocks of every live process, one record each, all atomics (like `jobsched::JobSchedTable`).
pub struct ClockTable {
    recs: Vec<Rec>,
    /// How many records have an alarm (not [`NEVER`]): the scheduler brings every hart's accounts up to date at each arming only while this is not 0.
    armed: AtomicU64,
}

impl Default for ClockTable {
    fn default() -> Self {
        Self::new(MAX_PROC_CLOCKS)
    }
}

impl ClockTable {
    /// A table of `n` records, all free.
    pub fn new(n: usize) -> ClockTable {
        ClockTable {
            armed: AtomicU64::new(0),
            recs: (0..n)
                .map(|_| Rec {
                    generation: AtomicU64::new(0),
                    used: AtomicU64::new(0),
                    accrued: AtomicU64::new(0),
                    alarm: AtomicU64::new(NEVER),
                    threads: AtomicU64::new(0),
                })
                .collect(),
        }
    }

    /// The record `tag` names, if the slot is still in the use the tag is of.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: a shift and a mask of a 64-bit tag
    fn rec(&self, tag: ClockTag) -> Option<&Rec> {
        let r = self.recs.get((tag & ((1 << SLOT_BITS) - 1)) as usize)?;
        (tag != 0
            && r.generation.load(Ordering::Relaxed) == u64::from(tag >> SLOT_BITS)
            && r.used.load(Ordering::Relaxed) == 1)
            .then_some(r)
    }

    /// Hand out a free record, at zero with no alarm and no threads (`None` when every record is in use: that process has no CPU clock). The tag is never 0.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: the generation is masked to 22 bits and the slot index is below 1024 (see `MAX_PROC_CLOCKS`)
    pub fn alloc(&self) -> Option<ClockTag> {
        for (i, r) in self.recs.iter().enumerate() {
            if r.used
                .compare_exchange(0, 2, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
            {
                // (2: being made; nobody reads a record that is not 1, so the fields are set before it is shown)
                let g = (r.generation.load(Ordering::Relaxed) + 1) & 0x3f_ffff;
                let g = g.max(1);
                r.generation.store(g, Ordering::Relaxed);
                r.accrued.store(0, Ordering::Relaxed);
                r.alarm.store(NEVER, Ordering::Relaxed);
                r.threads.store(0, Ordering::Relaxed);
                r.used.store(1, Ordering::Release);
                return Some(((g as u32) << SLOT_BITS) | i as u32);
            }
        }
        None
    }

    /// The process is gone: its record is free again, and a tag of this use is stale.
    pub fn free(&self, tag: ClockTag) {
        if let Some(r) = self.rec(tag) {
            if r.alarm.swap(NEVER, Ordering::SeqCst) != NEVER {
                self.armed.fetch_sub(1, Ordering::Relaxed);
            }
            r.used.store(0, Ordering::Release);
        }
    }

    /// A thread of the process ran for `dt` nanoseconds. Returns whether the clock is now at or past its alarm. A stale or zero tag: no.
    pub fn charge(&self, tag: ClockTag, dt: u64) -> bool {
        let Some(r) = self.rec(tag) else { return false };
        let now = r.accrued.fetch_add(dt, Ordering::SeqCst).saturating_add(dt);
        now >= r.alarm.load(Ordering::SeqCst)
    }

    /// The CPU time the process has run, as charged so far (`None`: a stale tag).
    pub fn accrued(&self, tag: ClockTag) -> Option<u64> {
        self.rec(tag).map(|r| r.accrued.load(Ordering::Relaxed))
    }

    /// The earliest CPU time a timer waits for ([`NEVER`]: none, or a stale tag).
    pub fn alarm(&self, tag: ClockTag) -> u64 {
        self.rec(tag)
            .map_or(NEVER, |r| r.alarm.load(Ordering::Relaxed))
    }

    /// Set the alarm (the timer table, under the object lock, is the only writer). A charge adds to the total and then reads the alarm; this stores the alarm and
    /// the caller then reads the total again ([`ClockTable::reached`]): with both pairs sequentially consistent, a charge that missed the new alarm is seen by that
    /// read, so a deadline crossed meanwhile is never lost (a store buffer would otherwise let both miss).
    pub fn set_alarm(&self, tag: ClockTag, at: u64) {
        if let Some(r) = self.rec(tag) {
            let was = r.alarm.swap(at, Ordering::SeqCst);
            match (was == NEVER, at == NEVER) {
                (true, false) => {
                    self.armed.fetch_add(1, Ordering::Relaxed);
                }
                (false, true) => {
                    self.armed.fetch_sub(1, Ordering::Relaxed);
                }
                _ => {}
            }
        }
    }

    /// Whether some process's clock has an alarm.
    pub fn any_alarm(&self) -> bool {
        self.armed.load(Ordering::Relaxed) != 0
    }

    /// Whether the process's clock has reached `at` (read after [`ClockTable::set_alarm`]).
    pub fn reached(&self, tag: ClockTag, at: u64) -> bool {
        self.rec(tag)
            .is_some_and(|r| r.accrued.load(Ordering::SeqCst) >= at)
    }

    /// A thread of the process came into being.
    pub fn thread_started(&self, tag: ClockTag) {
        if let Some(r) = self.rec(tag) {
            r.threads.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// A thread of the process ended.
    pub fn thread_ended(&self, tag: ClockTag) {
        let Some(r) = self.rec(tag) else { return };
        let mut n = r.threads.load(Ordering::Relaxed);
        while n > 0 {
            match r.threads.compare_exchange_weak(
                n,
                n.saturating_sub(1),
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return,
                Err(seen) => n = seen,
            }
        }
    }

    /// How long, at the earliest, until the alarm is reached if `parallel` harts run the process's threads (`None`: no alarm). 0 when it is reached already.
    pub fn until_alarm(&self, tag: ClockTag, parallel: u64) -> Option<u64> {
        let r = self.rec(tag)?;
        let alarm = r.alarm.load(Ordering::Relaxed);
        if alarm == NEVER {
            return None;
        }
        let left = alarm.saturating_sub(r.accrued.load(Ordering::SeqCst));
        let k = r.threads.load(Ordering::Relaxed).min(parallel).max(1);
        // (a floor: when fewer threads run than the count says, each early interrupt finds 1/k of what is left, a tail of back-to-back interrupts; the floor ends it
        // and costs at most [`MIN_STEP`] of lateness when all k do run)
        Some(left.div_ceil(k).max(MIN_STEP).min(left))
    }
}

/// What the timer table needs of the scheduler (implemented by `KSched`; the model tests implement it over theirs). Reads and alarm writes are lock-free or take only
/// run-queue locks, which come after the object lock the table is under.
pub trait CpuSource: Sync {
    /// Bring the accounts of every running thread up to now (a reader of a CPU clock calls it first: a tickless hart with one runnable thread has no event that would).
    fn sync(&self);
    /// The CPU nanoseconds thread `tid` has run (as of the last `sync` or charge); `None` if the scheduler no longer has it.
    fn thread_cpu(&self, tid: u64) -> Option<u64>;
    /// The CPU nanoseconds the process with this clock has run (as of the last `sync` or charge); `None` for a stale tag.
    fn process_cpu(&self, tag: ClockTag) -> Option<u64>;
    /// Give thread `tid` the earliest CPU time a timer waits for ([`NEVER`]: none), and make the hart that may be running it look again.
    fn thread_alarm(&self, tid: u64, at: u64);
    /// The same for a process's clock: store it and make the harts that may run its threads look again.
    fn process_alarm(&self, tag: ClockTag, at: u64);
}
