//! CPU-time clocks (OF2, KERNEL-V1-SPEC 3.6 as amended 2026-12-03, SCHED-SMP-SPEC 4.10): what a timer on the CPU clock of a thread or of a process needs of the
//! scheduler, and what the scheduler needs of the timer table.
//!
//! **The clocks.** A thread's CPU clock is the CPU time its scheduler record keeps (`ThreadSched::cpu`, the figure `object_get_info`'s THREAD topic shows). A
//! process's CPU clock is the sum of what all its threads have run, live and ended: a record of the [`ClockTable`] (one per live process, named by a
//! [`ClockTag`] the process object and each of its threads' scheduler records carry), to which every charge of a thread of the process adds (one relaxed add at
//! the charge the scheduler makes anyway, on the switch and timer paths; no lock; the table is made once at boot, sized for every process the backstop allows (and for the
//! slots a dead process's threads still hold), like `jobsched`'s, so no process can fail to have its clock for want of memory, and nothing allocates when one is
//! charged or handed out: a free list of slots, not a scan). The two clocks stop while their threads do not run: a blocked, sleeping or suspended thread accrues nothing, which is the whole
//! reason for a CPU clock.
//!
//! **How a hart notices.** The timer table (`crate::timer`) keeps, for each subject, the earliest deadline of its armed CPU timers and gives it to the
//! scheduler: `ThreadSched::cpu_alarm` for a thread, `ClockTable::alarm` for a process. The charge of a thread (`HartRq::charge`) tests it: a thread with no
//! CPU timer and no process clock pays one comparison (`NEVER`); one whose clock reaches its alarm raises its hart's *hit* flag. The hart's next event
//! (`HartRq::next_event`) is, while such a thread runs, the time its clock would reach the alarm if it ran on: for a thread, `now + (alarm - cpu)`; for a
//! process, `now + ceil((alarm - accrued) / k)` where `k` is the most threads of the process that can run at once (its live threads, at most the harts
//! online), because the process's clock runs `k` times as fast as the wall clock when `k` of its threads run: the hart arms for the earliest the alarm
//! can be reached, so the interrupt is never late for it and is, at worst, early (the hart then arms again for what is left, which shrinks at each
//! step). Nothing periodic is added (OD131). The timer interrupt that finds the hit flag runs `timer::TimerSet::expire_cpu` under the timers' lock.
//!
//! **The bound.** A CPU timer fires at the first timer interrupt on or after the moment its clock reaches the deadline. That moment is when the alarm event
//! the hart armed comes due, so the lateness is that of any timer interrupt (the interrupt latency: SCHED-SMP-SPEC 4.11's), plus, for a process, up to `k - 1`
//! times it in CPU time (the other threads run on meanwhile). A deadline already passed when the timer is set fires in the call. There is no slack on a CPU
//! clock: the alarm is exact.

use crate::sync::{fence, AtomicU32, AtomicU64, Ordering};
use falloc::Reserved;

/// No alarm: a thread or a process with no armed CPU timer.
pub const NEVER: u64 = u64::MAX;

/// What a timer is set on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Subject {
    /// The monotonic clock: no subject.
    None,
    /// The CPU clock of the thread with this scheduler id.
    Thread(u64),
    /// The CPU clock of the process whose record in the [`ClockTable`] this tag names.
    Process(ClockTag),
}

/// Whose alarm a hart's charge found passed (K19, P17): at most two subjects (the running thread and its process), and `all` when a third came or when the
/// cause is not a charge (an alarm set past an already reached clock, a hart going offline): the timer interrupt then walks the CPU list's subjects (KLIM2: at most `timer::SCAN_SUBJECTS` of them in one interrupt, so no interrupt's work grows with the timers), and `walk` says the walk an earlier
/// interrupt began is to go on from where it stopped. No allocation: two words and two flags.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CpuHits {
    subs: [Option<Subject>; 2],
    all: bool,
    walk: bool,
}

impl CpuHits {
    /// No hit.
    pub const NONE: CpuHits = CpuHits {
        subs: [None; 2],
        all: false,
        walk: false,
    };

    /// The walk of the CPU list's subjects goes on from where it stopped (no new cause: the cursor is not rewound).
    pub const fn walk_on() -> CpuHits {
        CpuHits {
            subs: [None; 2],
            all: false,
            walk: true,
        }
    }

    /// A hit of no subject in particular: every subject is looked at, a budget at a time (a walk, `timer::SCAN_SUBJECTS`).
    pub const fn all() -> CpuHits {
        CpuHits {
            subs: [None; 2],
            all: true,
            walk: false,
        }
    }

    /// Is there a hit at all?
    pub fn any(&self) -> bool {
        self.all || self.walk || self.subs.iter().any(Option::is_some)
    }

    /// Does the hit name no subject, so that every subject must be looked at (a new cause: a walk of every subject is wanted after the one going on)?
    pub fn scan_all(&self) -> bool {
        self.all
    }

    /// Is an earlier walk of the subjects to go on?
    pub fn walking(&self) -> bool {
        self.walk
    }

    /// Say the walk goes on.
    pub fn set_walk(&mut self) {
        self.walk = true;
    }

    /// The subjects named (at most two).
    pub fn subjects(&self) -> impl Iterator<Item = Subject> + '_ {
        self.subs.iter().flatten().copied()
    }

    /// Record a subject whose alarm passed (a third sets `all`).
    pub fn add(&mut self, s: Subject) {
        if self.subs.iter().flatten().any(|&x| x == s) {
            return;
        }
        match self.subs.iter_mut().find(|x| x.is_none()) {
            Some(slot) => *slot = Some(s),
            None => self.all = true,
        }
    }

    /// Fold another hart's hit in.
    pub fn merge(&mut self, o: CpuHits) {
        self.all |= o.all;
        self.walk |= o.walk;
        for s in o.subs.into_iter().flatten() {
            self.add(s);
        }
    }
}

/// Names one process's record in the [`ClockTable`]: the slot and the generation of its use (0 is no clock). A tag whose slot has been reused is stale, and every
/// call that takes one answers as for a process that is gone.
pub type ClockTag = u32;

/// The bits of a tag that are the slot (the rest is the generation: 10 bits); a tag is 32 bits to keep the scheduler's per-thread record small (KT13). 2^22 slots:
/// the process backstop's most (`limits::Backstops`, T335 F, KLIM3). A slot is held while any scheduler record or the process carries its tag, so a generation wrapping
/// after 1024 uses of one slot cannot meet a tag of an earlier use.
const SLOT_BITS: u32 = 22;
/// The mask of a tag's slot.
pub const SLOT_MASK: u32 = (1 << SLOT_BITS) - 1;
/// The generation's mask (the bits above the slot).
const GEN_MASK: u64 = (1 << (32 - SLOT_BITS)) - 1;

/// The least time a process's alarm is armed ahead, when it is not reached yet (nanoseconds).
pub const MIN_STEP: u64 = 20_000;

/// The most records a table holds: one for each slot a tag can name.
pub const MAX_PROC_CLOCKS: usize = 1 << SLOT_BITS;
/// The tag a process object carries once its clock was freed (the record is gone while the object lives on until its teardown ends): never issued, since no table
/// has the slot it would name (`ClockTable::new` stops one short of 2^22 records), so it names nothing.
pub const RELEASED: ClockTag = u32::MAX;
/// The end of the free list.
const NONE: u32 = u32::MAX;

/// The state of a record's slot in the low two bits of `Rec::state`: free, in use, or being made.
const FREE: u64 = 0;
const LIVE: u64 = 1;
const MAKING: u64 = 2;
/// The process is gone but a thread of it still has a scheduler record carrying the tag (it can still be charged): the slot is held until the last record is
/// reaped, so that a slot handed out again never receives the charge of a dead process's thread.
const CLOCK_DYING: u64 = 3;
/// In `Rec::refs`: `free` was called (the slot is released when the count of scheduler records reaches 0).
const FREED: u64 = 1 << 32;

/// The ordering of the pairs a deadline crossed between two harts depends on (the charge's add and read of the alarm, the alarm's store and the read of the
/// total): sequentially consistent, or, under the negative control `fault-cpuclock-relaxed`, relaxed (the loom test must then fail).
const fn sc() -> Ordering {
    if cfg!(feature = "fault-cpuclock-relaxed") {
        Ordering::Relaxed
    } else {
        Ordering::SeqCst
    }
}

/// The full fence between a store and the load of the other side's variable (the store-buffering shape of a deadline crossed between a charge and an arming);
/// absent under the negative control.
fn full_fence() {
    if !cfg!(feature = "fault-cpuclock-relaxed") {
        fence(Ordering::SeqCst);
    }
}

struct Rec {
    /// The generation of the slot's use (from bit 2) and its state (`FREE`, `LIVE`, `MAKING`, the low two bits) in one word, so that a tag of an earlier use
    /// never matches a later use (one load decides it, there is no window between a generation and a flag). The generation is bumped when the slot is handed
    /// out.
    state: AtomicU64,
    /// The scheduler records that carry this record's tag (low 32 bits: every charge of such a record may reach this record) and [`FREED`].
    refs: AtomicU64,
    /// What the threads of the process have run, nanoseconds, as charged by the scheduler (a thread's last interval is charged when it stops running or when a
    /// reader brings the accounts up to date). Only grows.
    accrued: AtomicU64,
    /// The earliest CPU time (on this clock) a timer waits for: [`NEVER`] if none.
    alarm: AtomicU64,
    /// The threads of the process that exist and have not ended.
    threads: AtomicU64,
    /// The next free slot while this one is on the free list (`NONE`: the last); meaningful only there.
    next: AtomicU32,
}

/// The CPU clocks of every live process, one record each, all atomics (like `jobsched::JobSchedTable`).
pub struct ClockTable {
    /// The records, in blocks of the stated order (OD227 point 7: no allocation of one run past it, whatever the number of processes the backstop allows).
    recs: crate::chunkvec::ChunkVec<Rec>,
    /// The free list of slots, a stack: the top slot in the low 32 bits (`NONE`: empty) and a count of changes in the high 32, so that a pop whose view of the top
    /// went stale (the top was taken, and put back by a free, meanwhile) fails its compare and starts again. Taken and put back by any hart, no lock.
    free_head: AtomicU64,
    /// How many records have an alarm (not [`NEVER`]): the scheduler brings every hart's accounts up to date at each arming only while this is not 0.
    armed: AtomicU64,
}

/// The records of the table a scheduler starts with (the host tests'; the kernel sizes its own from the process backstop: `Sched2::with_process_clocks`).
pub const DEFAULT_PROC_CLOCKS: usize = 1024;

impl Default for ClockTable {
    fn default() -> Self {
        Self::new(DEFAULT_PROC_CLOCKS)
    }
}

impl ClockTable {
    /// A table of `n` records (at most [`MAX_PROC_CLOCKS`]), all free, on the free list in order.
    #[allow(clippy::arithmetic_side_effects, clippy::cast_possible_truncation)] // INVARIANT: n is at most 2^22, so an index plus one fits 32 bits
    pub fn try_new(n: usize) -> Result<ClockTable, crate::fmap::NoMem> {
        let n = n.min(MAX_PROC_CLOCKS - 1);
        let mut recs = crate::chunkvec::ChunkVec::try_with_capacity(n)?;
        for i in 0..n {
            recs.try_push(Rec {
                state: AtomicU64::new(0),
                refs: AtomicU64::new(0),
                accrued: AtomicU64::new(0),
                alarm: AtomicU64::new(NEVER),
                threads: AtomicU64::new(0),
                next: AtomicU32::new(if i + 1 < n { (i + 1) as u32 } else { NONE }),
            })
            .reserved(); // (the room was made by `try_with_capacity`)
        }
        Ok(ClockTable {
            armed: AtomicU64::new(0),
            free_head: AtomicU64::new(if n == 0 { u64::from(NONE) } else { 0 }),
            recs,
        })
    }

    /// [`ClockTable::try_new`] where out of memory is a failure to start (boot and the tests: as `Vec::with_capacity`'s abort).
    #[allow(clippy::panic)] // INVARIANT: as `Vec::with_capacity`, which aborts: the table is made at boot, or in a test
    pub fn new(n: usize) -> ClockTable {
        match ClockTable::try_new(n) {
            Ok(t) => t,
            Err(_) => panic!("ClockTable::new({n}): out of memory"),
        }
    }

    /// How many records the table has.
    pub fn slots(&self) -> usize {
        self.recs.len()
    }

    /// What a change of the free list adds to its count: 1, or, under the negative control `fault-clock-pop-aba`, nothing (a pop then cannot tell that the top
    /// it read was taken and put back; the loom test must fail).
    const fn bump() -> u64 {
        if cfg!(feature = "fault-clock-pop-aba") {
            0
        } else {
            1
        }
    }

    /// Take the top slot off the free list (`None`: empty).
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: the count wraps in 32 bits by masking
    fn pop_free(&self) -> Option<u32> {
        loop {
            let h = self.free_head.load(Ordering::Acquire);
            let top = h as u32;
            if top == NONE {
                return None;
            }
            // (a slot that was popped and pushed since the load has a different count in `h`, so the compare below fails)
            let next = self.recs.get(top as usize)?.next.load(Ordering::Acquire);
            let new = (((h >> 32) + Self::bump()) & 0xffff_ffff) << 32 | u64::from(next);
            if self
                .free_head
                .compare_exchange_weak(h, new, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                return Some(top);
            }
        }
    }

    /// Put slot `i`, whose record is free, on the free list.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: the count wraps in 32 bits by masking
    fn push_free(&self, i: u32) {
        let Some(r) = self.recs.get(i as usize) else {
            return;
        };
        loop {
            let h = self.free_head.load(Ordering::Acquire);
            r.next.store(h as u32, Ordering::Release);
            let new = (((h >> 32) + Self::bump()) & 0xffff_ffff) << 32 | u64::from(i);
            if self
                .free_head
                .compare_exchange_weak(h, new, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                return;
            }
        }
    }

    /// The record `tag` names, if the slot is still in the use the tag is of.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: a shift and a mask of a 64-bit tag
    fn rec(&self, tag: ClockTag) -> Option<&Rec> {
        let r = self.recs.get((tag & SLOT_MASK) as usize)?;
        (tag != 0 && r.state.load(Ordering::Acquire) == (u64::from(tag >> SLOT_BITS) << 2 | LIVE))
            .then_some(r)
    }

    /// The record `tag` names while a scheduler record can still charge it (in use, or freed but held for them).
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: a shift and a mask of a 64-bit tag
    fn rec_charged(&self, tag: ClockTag) -> Option<&Rec> {
        let r = self.recs.get((tag & SLOT_MASK) as usize)?;
        let s = r.state.load(Ordering::Acquire);
        (tag != 0 && s >> 2 == u64::from(tag >> SLOT_BITS) && matches!(s & 3, LIVE | CLOCK_DYING))
            .then_some(r)
    }

    /// Hand out a free record, at zero with no alarm and no threads (`None` when every record is in use: that process has no CPU clock; the table is sized so
    /// that this is not so while the process backstop holds). The tag is never 0.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: the generation is masked to 10 bits and the slot index is below 2^22 (see `MAX_PROC_CLOCKS`)
    pub fn alloc(&self) -> Option<ClockTag> {
        // (the slot popped is this caller's alone until its record is shown LIVE: nobody reads a record that is not LIVE, so the fields are set before it is)
        let i = self.pop_free()?;
        let r = self.recs.get(i as usize)?;
        let s = r.state.load(Ordering::Relaxed);
        let g = (((s >> 2) + 1) & GEN_MASK).max(1);
        r.state.store(g << 2 | MAKING, Ordering::Relaxed);
        r.accrued.store(0, Ordering::Relaxed);
        r.alarm.store(NEVER, Ordering::Relaxed);
        r.threads.store(0, Ordering::Relaxed);
        r.refs.store(0, Ordering::Relaxed);
        r.state.store(g << 2 | LIVE, Ordering::Release);
        Some(((g as u32) << SLOT_BITS) | i)
    }

    /// The process is gone: a tag of this use is stale for every call but the charges of scheduler records that still carry it, and the record is free again
    /// once the last of them is reaped (now, if there is none). The timer table that sets the alarm runs under the timers' lock the caller holds.
    pub fn free(&self, tag: ClockTag) {
        let Some(r) = self.rec(tag) else { return };
        if r.alarm.swap(NEVER, sc()) != NEVER {
            self.armed.fetch_sub(1, Ordering::SeqCst);
        }
        let s = r.state.load(Ordering::Relaxed);
        r.state.store(s & !3 | CLOCK_DYING, Ordering::Release);
        if r.refs.fetch_or(FREED, Ordering::AcqRel) & (FREED - 1) == 0 {
            r.state.store(s & !3 | FREE, Ordering::Release);
            self.push_free(tag & SLOT_MASK);
        }
    }

    /// A scheduler record now carries `tag` (a thread of the process was made).
    pub fn thread_ref(&self, tag: ClockTag) {
        if let Some(r) = self.rec(tag) {
            r.refs.fetch_add(1, Ordering::AcqRel);
        }
    }

    /// A scheduler record that carried `tag` is gone (reaped): the last one of a freed record releases the slot.
    pub fn thread_unref(&self, tag: ClockTag) {
        let Some(r) = self.rec_charged(tag) else {
            return;
        };
        if r.refs.fetch_sub(1, Ordering::AcqRel) == FREED | 1 {
            let s = r.state.load(Ordering::Relaxed);
            r.state.store(s & !3 | FREE, Ordering::Release);
            self.push_free(tag & SLOT_MASK);
        }
    }

    /// A thread of the process ran for `dt` nanoseconds. Returns whether the clock is now at or past its alarm. A stale or zero tag: no.
    ///
    /// While no process clock has an alarm this is one relaxed add (the total is exact all the same: it is what `object_get_info` reads, and the add is the
    /// only way a thread's time reaches the process). While one has, the add and the read of the alarm are sequentially consistent, which with the alarm's
    /// store and the read of the total that follows it ([`ClockTable::set_alarm`], [`ClockTable::reached`]) means a deadline crossed between the two is seen by
    /// one of them. The one window left is a relaxed charge racing the first arming: it is closed by the arming itself, which makes every hart look again
    /// (an inter-hart interrupt) and reads the total when it arms the hardware timer, long after that add has landed.
    pub fn charge(&self, tag: ClockTag, dt: u64) -> bool {
        let Some(r) = self.rec_charged(tag) else {
            return false;
        };
        if self.armed.load(Ordering::Relaxed) == 0 {
            r.accrued.fetch_add(dt, Ordering::Relaxed);
            return false;
        }
        let now = r.accrued.fetch_add(dt, sc()).saturating_add(dt);
        full_fence();
        now >= r.alarm.load(sc())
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

    /// Set the alarm (the timer table, under its lock, is the only writer). A charge adds to the total and then reads the alarm; this stores the alarm and
    /// the caller then reads the total again ([`ClockTable::reached`]): with both pairs sequentially consistent, a charge that missed the new alarm is seen by that
    /// read, so a deadline crossed meanwhile is never lost (a store buffer would otherwise let both miss).
    pub fn set_alarm(&self, tag: ClockTag, at: u64) {
        if let Some(r) = self.rec(tag) {
            let was = r.alarm.swap(at, sc());
            full_fence();
            match (was == NEVER, at == NEVER) {
                (true, false) => {
                    self.armed.fetch_add(1, Ordering::SeqCst);
                }
                (false, true) => {
                    self.armed.fetch_sub(1, Ordering::SeqCst);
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
        self.rec(tag).is_some_and(|r| r.accrued.load(sc()) >= at)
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
        let left = alarm.saturating_sub(r.accrued.load(Ordering::Relaxed));
        let k = r.threads.load(Ordering::Relaxed).min(parallel).max(1);
        // (a floor: when fewer threads run than the count says, each early interrupt finds 1/k of what is left, a tail of back-to-back interrupts; the floor ends it
        // and costs at most [`MIN_STEP`] of lateness when all k do run)
        Some(left.div_ceil(k).max(MIN_STEP).min(left))
    }
}

/// What the timer table needs of the scheduler (implemented by `KSched`; the model tests implement it over theirs). Reads and alarm writes are lock-free or take only
/// run-queue locks, which come after the timers' lock the table is under.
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
