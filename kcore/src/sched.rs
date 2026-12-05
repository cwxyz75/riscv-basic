//! The scheduler core: thread states, the single block/wake path, sleeping, time
//! slices, and the scheduling-class interface (OS-ARCHITECTURE.md, section 8).
//!
//! Pure logic with a simulated clock (`tick`); the kernel binary drives it from
//! the timer interrupt and performs the actual context switches. The core keeps
//! mechanism (who is in which state, the wake token, timers, slices, validation of
//! the policy's choices); a [`SchedClass`] supplies policy (the run queues and which
//! thread is best).
//!
//! The core maintains one invariant after every operation: [`Sched::current`] is
//! *the thread that should be running now*. The kernel compares it with the thread
//! that is actually running and switches if they differ. A thread is in exactly one
//! place: running, in the class's run queue, blocked (possibly with a timer), or
//! exited. [`Sched::audit`] checks that.
//!
//! Wake/block semantics (SCHED-SMP-SPEC 3.7, INVARIANTS PK1; the wake token of C3 is gone): a thread **prepares**
//! to block ([`Sched::prepare_block_on`]: its [`crate::park::Park`] word becomes `Prepared`) before it registers in
//! any wait structure. A [`Sched::wake`] of a thread that is blocked makes it runnable; of one that is not blocked
//! but prepared, it marks the park word `Notified`, and the thread's next [`Sched::block_current`] consumes that
//! and does not block; of one that is neither (idle park word), it does nothing: **a wake is never remembered**.
//! ([`Sched::block_current`] and [`Sched::sleep_until`] prepare for a caller that has not: under one lock the two
//! are the same step.)
#![allow(
    clippy::arithmetic_side_effects,
    clippy::expect_used,
    clippy::indexing_slicing
)] // INVARIANT: the single-hart scheduler of the first stages, kept as the oracle of the differential tests (the kernel runs sched2 and sched_smp and calls this only from a self-test): its tables are indexed by hart and priority below their lengths, its thread map lookups are of threads it created, and its counters are bounded by the number of threads

use crate::park::Park;
use alloc::collections::{BTreeMap, BTreeSet, VecDeque};
use alloc::string::String;
use alloc::vec::Vec;

pub type Tid = u64;
/// The largest thread id (2^62 - 1, OD289): the counter refuses past it, so every id fits the PI lock word's owner bits (bits 0 to 61) and the
/// counter never wraps (CNT1).
pub const MAX_TID: Tid = (1 << 62) - 1;
pub type Prio = u8;

/// The idle thread's priority; nothing else uses it.
pub const PRIO_IDLE: Prio = 0;
/// Normal band: 1 to 31. Real-time band: 32 to 63, always above normal.
pub const PRIO_NORMAL_MAX: Prio = 31;
pub const PRIO_RT_MIN: Prio = 32;
pub const PRIO_MAX: Prio = 63;
/// Ticks a thread runs before yielding to an equal-priority peer.
pub const TIMESLICE_TICKS: u32 = 10;

/// Scheduling policy: the run queues. Selected at boot (OD5); the core owns every
/// piece of mechanism, so a class can only choose.
pub trait SchedClass {
    fn name(&self) -> &'static str;
    /// A thread became runnable and goes to the back of its level.
    fn enqueue_tail(&mut self, tid: Tid, prio: Prio);
    /// A thread was preempted and goes to the front of its level.
    fn enqueue_head(&mut self, tid: Tid, prio: Prio);
    /// Take the best runnable thread out of the queues.
    fn pick_next(&mut self) -> Option<Tid> {
        self.pick_next_where(&|_| true)
    }
    /// Take the best runnable thread for which `ok` holds (the threads that may run on one
    /// hart: affinity). Threads for which it does not hold stay queued, in order.
    fn pick_next_where(&mut self, ok: &dyn Fn(Tid) -> bool) -> Option<Tid>;
    /// Remove a specific thread (it is in the queues, or not).
    fn remove(&mut self, tid: Tid);
    fn contains(&self, tid: Tid) -> bool;
    fn len(&self) -> usize;
    /// Is a thread waiting that should run *instead of* a running thread of `running`?
    fn would_preempt(&self, running: Prio) -> bool {
        self.would_preempt_where(running, &|_| true)
    }
    /// Is a thread waiting that should share the CPU with a running thread of
    /// `running` when its time slice ends?
    fn would_rotate(&self, running: Prio) -> bool {
        self.would_rotate_where(running, &|_| true)
    }
    /// `would_preempt`, considering only the threads for which `ok` holds.
    fn would_preempt_where(&self, running: Prio, ok: &dyn Fn(Tid) -> bool) -> bool;
    /// `would_rotate`, considering only the threads for which `ok` holds.
    fn would_rotate_where(&self, running: Prio, ok: &dyn Fn(Tid) -> bool) -> bool;
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Fixed priority, round robin within a level (the default policy).
pub struct FixedPriority {
    levels: Vec<VecDeque<Tid>>,
}

impl FixedPriority {
    pub fn new() -> FixedPriority {
        FixedPriority {
            levels: (0..=PRIO_MAX as usize).map(|_| VecDeque::new()).collect(),
        }
    }

    fn best_level_where(&self, ok: &dyn Fn(Tid) -> bool) -> Option<Prio> {
        (0..=PRIO_MAX)
            .rev()
            .find(|&p| self.levels[p as usize].iter().any(|&t| ok(t)))
    }
}

impl Default for FixedPriority {
    fn default() -> Self {
        Self::new()
    }
}

impl SchedClass for FixedPriority {
    fn name(&self) -> &'static str {
        "fixed-priority"
    }
    fn enqueue_tail(&mut self, tid: Tid, prio: Prio) {
        self.levels[prio as usize].push_back(tid);
    }
    fn enqueue_head(&mut self, tid: Tid, prio: Prio) {
        self.levels[prio as usize].push_front(tid);
    }
    fn pick_next_where(&mut self, ok: &dyn Fn(Tid) -> bool) -> Option<Tid> {
        for level in self.levels.iter_mut().rev() {
            if let Some(i) = level.iter().position(|&t| ok(t)) {
                return level.remove(i);
            }
        }
        None
    }
    fn remove(&mut self, tid: Tid) {
        for level in &mut self.levels {
            level.retain(|&t| t != tid);
        }
    }
    fn contains(&self, tid: Tid) -> bool {
        self.levels.iter().any(|l| l.contains(&tid))
    }
    fn len(&self) -> usize {
        self.levels.iter().map(VecDeque::len).sum()
    }
    fn would_preempt_where(&self, running: Prio, ok: &dyn Fn(Tid) -> bool) -> bool {
        self.best_level_where(ok).is_some_and(|p| p > running)
    }
    fn would_rotate_where(&self, running: Prio, ok: &dyn Fn(Tid) -> bool) -> bool {
        self.best_level_where(ok).is_some_and(|p| p >= running)
    }
}

/// Plain round robin that ignores priorities: a second policy, to prove classes
/// are pluggable and that the conformance suite is about *every* policy.
#[derive(Default)]
pub struct RoundRobin {
    queue: VecDeque<Tid>,
}

impl RoundRobin {
    pub fn new() -> RoundRobin {
        RoundRobin::default()
    }
}

impl SchedClass for RoundRobin {
    fn name(&self) -> &'static str {
        "round-robin"
    }
    fn enqueue_tail(&mut self, tid: Tid, _prio: Prio) {
        self.queue.push_back(tid);
    }
    fn enqueue_head(&mut self, tid: Tid, _prio: Prio) {
        self.queue.push_front(tid);
    }
    fn pick_next_where(&mut self, ok: &dyn Fn(Tid) -> bool) -> Option<Tid> {
        let i = self.queue.iter().position(|&t| ok(t))?;
        self.queue.remove(i)
    }
    fn remove(&mut self, tid: Tid) {
        self.queue.retain(|&t| t != tid);
    }
    fn contains(&self, tid: Tid) -> bool {
        self.queue.contains(&tid)
    }
    fn len(&self) -> usize {
        self.queue.len()
    }
    fn would_preempt_where(&self, _running: Prio, _ok: &dyn Fn(Tid) -> bool) -> bool {
        false
    }
    fn would_rotate_where(&self, _running: Prio, ok: &dyn Fn(Tid) -> bool) -> bool {
        self.queue.iter().any(|&t| ok(t))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// Designated to run now (see the module comment).
    Running,
    /// In the class's run queue.
    Runnable,
    /// Waiting for a wake (and perhaps a timer).
    Blocked,
    Exited,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SchedError {
    NoSuchThread,
    BadPriority,
    /// The operation needs a current thread and there is none.
    NoCurrent,
    /// `adopt_current` while a thread is already running.
    HasCurrent,
    /// `reap` of a thread that has not exited.
    NotExited,
    /// A hart index outside the scheduler's harts.
    BadHart,
    /// Every thread id has been handed out (CNT1: the counter refuses at its end, never wraps).
    Exhausted,
}

struct Thread {
    prio: Prio,
    state: State,
    /// The park word (3.7): whether a wake counts for this thread.
    park: Park,
    timer: Option<u64>,
    /// Ticks left of its time slice when it next runs: a full slice, except for a
    /// thread that was preempted, which keeps what it had left (so a periodic
    /// higher-priority thread cannot keep resetting its peers' slices and starve
    /// the thread next in line).
    slice: u32,
    /// The only hart this thread may run on (`None`: any).
    affinity: Option<usize>,
    /// The hart it is designated to run on while `Running`.
    hart: Option<usize>,
}

/// The most harts the core handles (OD279: the pokes are a hart set sized from the count).
pub const MAX_SCHED_HARTS: usize = crate::harts::MAX_HARTS;

pub struct Sched<C: SchedClass> {
    class: C,
    threads: BTreeMap<Tid, Thread>,
    /// `cur[h]`: the thread designated to run on hart `h`. **Only hart `h` ever changes it**
    /// (S5, spec section 4): a wake or tick on another hart never re-designates it, it marks
    /// `resched_pending[h]` and pokes the hart, which calls [`Sched::reschedule_on`] itself.
    cur: Vec<Option<Tid>>,
    next_tid: Tid,
    now: u64,
    timers: BTreeSet<(u64, Tid)>,
    slice_left: Vec<u32>,
    resched_pending: Vec<bool>,
    /// Harts that were marked since the last [`Sched::take_pokes`].
    pokes: crate::harts::HartSet,
    /// How many times the class returned something the core had to reject.
    pub bad_picks: u32,
}

impl<C: SchedClass> Sched<C> {
    /// A scheduler for one hart (the original interface; hart 0).
    pub fn new(class: C) -> Sched<C> {
        Sched::with_harts(class, 1)
    }

    /// For tests (CNT1): the next thread gets id `n`, so the end of the counter is reached in a few creations.
    pub fn fast_forward_tid(&mut self, n: Tid) {
        self.next_tid = n.max(1);
    }

    /// A scheduler for `harts` harts (1 to [`MAX_SCHED_HARTS`]).
    pub fn with_harts(class: C, harts: usize) -> Sched<C> {
        assert!((1..=MAX_SCHED_HARTS).contains(&harts), "1 to 4096 harts");
        Sched {
            class,
            threads: BTreeMap::new(),
            cur: alloc::vec![None; harts],
            next_tid: 1,
            now: 0,
            timers: BTreeSet::new(),
            slice_left: alloc::vec![TIMESLICE_TICKS; harts],
            resched_pending: alloc::vec![false; harts],
            pokes: crate::harts::HartSet::new(harts),
            bad_picks: 0,
        }
    }

    pub fn harts(&self) -> usize {
        self.cur.len()
    }
    pub fn class(&self) -> &C {
        &self.class
    }
    pub fn now(&self) -> u64 {
        self.now
    }
    /// The thread that should be running on hart 0 now (the single-hart interface).
    pub fn current(&self) -> Option<Tid> {
        self.cur[0]
    }
    /// The thread designated to run on `hart` now.
    pub fn current_on(&self, hart: usize) -> Option<Tid> {
        self.cur[hart]
    }
    /// Is a reschedule pending for `hart` (another hart saw something better to run there)?
    pub fn resched_pending(&self, hart: usize) -> bool {
        self.resched_pending[hart]
    }
    /// The harts to send a reschedule IPI to (a set by hart index), clearing it.
    /// Forget that hart `hart` was marked: the poke for it was not (and will not be) sent because the hart is not
    /// part of the scheduler yet. Without this the mark would suppress every later poke until the hart called
    /// `reschedule_on` itself (T65).
    pub fn clear_resched_pending(&mut self, hart: usize) {
        self.resched_pending[hart] = false;
    }

    pub fn take_pokes(&mut self) -> crate::harts::HartSet {
        let n = self.pokes.harts();
        core::mem::replace(&mut self.pokes, crate::harts::HartSet::new(n))
    }
    pub fn state(&self, tid: Tid) -> Option<State> {
        self.threads.get(&tid).map(|t| t.state)
    }
    pub fn priority(&self, tid: Tid) -> Option<Prio> {
        self.threads.get(&tid).map(|t| t.prio)
    }
    pub fn affinity(&self, tid: Tid) -> Option<usize> {
        self.threads.get(&tid)?.affinity
    }
    pub fn thread_count(&self) -> usize {
        self.threads.len()
    }
    /// The tick at which a blocked thread's timer fires.
    pub fn timer_of(&self, tid: Tid) -> Option<u64> {
        self.threads.get(&tid)?.timer
    }

    fn fresh(
        &mut self,
        prio: Prio,
        state: State,
        affinity: Option<usize>,
    ) -> Result<Tid, SchedError> {
        if prio > PRIO_MAX {
            return Err(SchedError::BadPriority);
        }
        if affinity.is_some_and(|h| h >= self.cur.len()) {
            return Err(SchedError::BadHart);
        }
        // (CNT1, OD289: ids stop at `MAX_TID`, so the counter never stops on an id it has handed out)
        let tid = self.next_tid;
        if tid > MAX_TID {
            return Err(SchedError::Exhausted);
        }
        self.next_tid = tid.saturating_add(1); // (tid <= MAX_TID: no saturation)
        self.threads.insert(
            tid,
            Thread {
                prio,
                state,
                park: Park::new(),
                timer: None,
                slice: TIMESLICE_TICKS,
                affinity,
                hart: None,
            },
        );
        Ok(tid)
    }

    /// May `tid` run on `hart`?
    fn allowed(&self, tid: Tid, hart: usize) -> bool {
        self.threads
            .get(&tid)
            .is_some_and(|t| t.affinity.is_none_or(|a| a == hart))
    }

    /// Adopt the code that is already running (the boot thread) as a thread (hart 0).
    pub fn adopt_current(&mut self, prio: Prio) -> Result<Tid, SchedError> {
        self.adopt_current_on(0, prio, None)
    }

    /// Adopt the code running on `hart` as a thread, optionally pinned.
    pub fn adopt_current_on(
        &mut self,
        hart: usize,
        prio: Prio,
        affinity: Option<usize>,
    ) -> Result<Tid, SchedError> {
        if self.cur[hart].is_some() {
            return Err(SchedError::HasCurrent);
        }
        let tid = self.fresh(prio, State::Running, affinity)?;
        self.threads.get_mut(&tid).expect("fresh").hart = Some(hart);
        self.cur[hart] = Some(tid);
        self.slice_left[hart] = TIMESLICE_TICKS;
        Ok(tid)
    }

    /// A new runnable thread. It may preempt the current one at once (hart 0 is the caller).
    pub fn spawn(&mut self, prio: Prio) -> Result<Tid, SchedError> {
        self.spawn_on(0, prio, None)
    }

    /// A new runnable thread created by code running on `caller`, allowed to run only on
    /// `affinity` if given.
    pub fn spawn_on(
        &mut self,
        caller: usize,
        prio: Prio,
        affinity: Option<usize>,
    ) -> Result<Tid, SchedError> {
        let tid = self.fresh(prio, State::Runnable, affinity)?;
        self.class.enqueue_tail(tid, prio);
        self.resched_all(caller);
        Ok(tid)
    }

    /// After something became runnable (or a priority changed): for every hart whose current
    /// thread something better is waiting for, preempt now if it is the caller's own hart, else
    /// mark it pending and poke it.
    fn resched_all(&mut self, caller: usize) {
        for h in 0..self.cur.len() {
            let better = match self.cur[h] {
                None => true,
                Some(c) => {
                    let prio = self.threads[&c].prio;
                    self.class
                        .would_preempt_where(prio, &|t| self.allowed_ro(t, h))
                }
            };
            if !better {
                continue;
            }
            if h == caller {
                self.reschedule_on(h);
            } else if !self.resched_pending[h] {
                self.resched_pending[h] = true;
                self.pokes.insert(h);
            }
        }
    }

    /// `allowed` for use inside closures that already borrow `self.class`.
    fn allowed_ro(&self, tid: Tid, hart: usize) -> bool {
        self.allowed(tid, hart)
    }

    /// Hart `hart` (the caller) makes its own designation right: choose a thread if there is
    /// none, and preempt if a better one is waiting. Clears this hart's pending mark.
    pub fn reschedule_on(&mut self, hart: usize) {
        self.resched_pending[hart] = false;
        match self.cur[hart] {
            None => self.dispatch(hart),
            Some(c) => {
                let prio = self.threads[&c].prio;
                let better = {
                    let this: &Sched<C> = self;
                    this.class
                        .would_preempt_where(prio, &|t| this.allowed_ro(t, hart))
                };
                if better {
                    let t = self.threads.get_mut(&c).expect("current exists");
                    t.state = State::Runnable;
                    t.hart = None;
                    t.slice = self.slice_left[hart].max(1);
                    self.class.enqueue_head(c, prio);
                    self.cur[hart] = None;
                    self.dispatch(hart);
                    // the preempted thread is queued again: another hart may be the place for it
                    self.resched_others(hart);
                }
            }
        }
    }

    /// Pick the next thread for `hart` from the class, rejecting anything that is not a
    /// runnable thread (the guard against a faulty policy).
    fn dispatch(&mut self, hart: usize) {
        debug_assert!(self.cur[hart].is_none());
        loop {
            let picked = {
                let threads = &self.threads;
                self.class.pick_next_where(&|t| {
                    threads
                        .get(&t)
                        .is_none_or(|th| th.affinity.is_none_or(|a| a == hart))
                })
            };
            let Some(tid) = picked else { return };
            match self.threads.get_mut(&tid) {
                Some(t) if t.state == State::Runnable => {
                    t.state = State::Running;
                    t.hart = Some(hart);
                    self.slice_left[hart] = core::mem::replace(&mut t.slice, TIMESLICE_TICKS);
                    self.cur[hart] = Some(tid);
                    return;
                }
                _ => self.bad_picks += 1,
            }
        }
    }

    /// Block the current thread until woken, unless a wake token is waiting (then
    /// it is consumed and the thread keeps running). Returns whether it blocked.
    pub fn block_current(&mut self) -> Result<bool, SchedError> {
        self.block_current_on(0)
    }

    pub fn block_current_on(&mut self, hart: usize) -> Result<bool, SchedError> {
        let c = self.cur[hart].ok_or(SchedError::NoCurrent)?;
        let t = self.threads.get_mut(&c).expect("current exists");
        if t.park.take_notified() {
            return Ok(false);
        }
        // (a caller that did not prepare is prepared here: one lock covers both)
        t.park.prepare();
        t.state = State::Blocked;
        t.hart = None;
        self.cur[hart] = None;
        self.dispatch(hart);
        Ok(true)
    }

    /// The current thread is about to wait (step 1 of 3.7): from now on a wake counts. Call it **before**
    /// registering in any wait structure; end the wait with [`Sched::block_current`] or, if the condition turned out
    /// true, [`Sched::cancel_block_on`].
    pub fn prepare_block_on(&mut self, hart: usize) -> Result<(), SchedError> {
        let c = self.cur[hart].ok_or(SchedError::NoCurrent)?;
        self.threads.get(&c).expect("current exists").park.prepare();
        Ok(())
    }

    /// The condition was already true: not waiting after all (a wake that arrived meanwhile is dropped).
    pub fn cancel_block_on(&mut self, hart: usize) -> Result<(), SchedError> {
        let c = self.cur[hart].ok_or(SchedError::NoCurrent)?;
        self.threads.get(&c).expect("current exists").park.cancel();
        Ok(())
    }

    /// The park word of a thread (tests and the audit).
    pub fn park_state(&self, tid: Tid) -> Option<crate::park::ParkState> {
        self.threads.get(&tid).map(|t| t.park.state())
    }

    /// Sleep until tick `deadline` or an earlier wake. A deadline that has passed
    /// does not block (and leaves nothing prepared).
    pub fn sleep_until(&mut self, deadline: u64) -> Result<bool, SchedError> {
        self.sleep_until_on(0, deadline)
    }

    pub fn sleep_until_on(&mut self, hart: usize, deadline: u64) -> Result<bool, SchedError> {
        let c = self.cur[hart].ok_or(SchedError::NoCurrent)?;
        let park = &self.threads.get(&c).expect("current exists").park;
        if park.take_notified() {
            return Ok(false); // a wake already arrived after `prepare_block`: the wait is over before it began
        }
        park.prepare();
        if deadline <= self.now {
            park.cancel();
            return Ok(false);
        }
        self.threads.get_mut(&c).expect("current exists").timer = Some(deadline);
        self.timers.insert((deadline, c));
        self.block_current_on(hart)
    }

    /// Wake a thread (see the module comment: nothing is remembered); hart 0 is the caller.
    pub fn wake(&mut self, tid: Tid) -> Result<(), SchedError> {
        self.wake_on(0, tid)
    }

    pub fn wake_on(&mut self, caller: usize, tid: Tid) -> Result<(), SchedError> {
        self.wake_counted_on(caller, tid).map(|_| ())
    }

    /// `wake_on`, saying whether the wake **counted**: the thread was blocked (now runnable) or prepared (now
    /// notified). False: it was neither, and nothing was done (a wake is never remembered).
    pub fn wake_counted_on(&mut self, caller: usize, tid: Tid) -> Result<bool, SchedError> {
        let t = self.threads.get_mut(&tid).ok_or(SchedError::NoSuchThread)?;
        match t.state {
            State::Blocked => {
                if let Some(deadline) = t.timer.take() {
                    self.timers.remove(&(deadline, tid));
                }
                t.park.cancel();
                t.state = State::Runnable;
                let prio = t.prio;
                self.class.enqueue_tail(tid, prio);
                self.resched_all(caller);
                Ok(true)
            }
            // counts only if the thread is prepared; otherwise nothing is left behind
            State::Running | State::Runnable => Ok(t.park.notify()),
            State::Exited => Ok(false),
        }
    }

    /// The current thread gives up the rest of its slice.
    pub fn yield_current(&mut self) -> Result<(), SchedError> {
        self.yield_current_on(0)
    }

    pub fn yield_current_on(&mut self, hart: usize) -> Result<(), SchedError> {
        let c = self.cur[hart].ok_or(SchedError::NoCurrent)?;
        let t = self.threads.get_mut(&c).expect("current exists");
        t.state = State::Runnable;
        t.hart = None;
        let prio = t.prio;
        self.class.enqueue_tail(c, prio);
        self.cur[hart] = None;
        self.dispatch(hart);
        // (a thread queued for another hart may now have something to run on)
        self.resched_others(hart);
        Ok(())
    }

    /// The current thread is finished for good.
    pub fn exit_current(&mut self) -> Result<(), SchedError> {
        self.exit_current_on(0)
    }

    pub fn exit_current_on(&mut self, hart: usize) -> Result<(), SchedError> {
        let c = self.cur[hart].ok_or(SchedError::NoCurrent)?;
        let t = self.threads.get_mut(&c).expect("current exists");
        t.state = State::Exited;
        t.hart = None;
        t.park.cancel();
        self.cur[hart] = None;
        self.dispatch(hart);
        Ok(())
    }

    /// Re-check every hart but `caller` (used after the caller put a thread back in the queue).
    fn resched_others(&mut self, caller: usize) {
        for h in 0..self.cur.len() {
            if h == caller {
                continue;
            }
            let better = match self.cur[h] {
                None => true,
                Some(c) => {
                    let prio = self.threads[&c].prio;
                    self.class
                        .would_preempt_where(prio, &|t| self.allowed_ro(t, h))
                }
            };
            if better && !self.resched_pending[h] {
                self.resched_pending[h] = true;
                self.pokes.insert(h);
            }
        }
    }

    /// Forget an exited thread's record (its stack is the caller's to free).
    pub fn reap(&mut self, tid: Tid) -> Result<(), SchedError> {
        match self.threads.get(&tid) {
            Some(t) if t.state == State::Exited => {
                self.threads.remove(&tid);
                Ok(())
            }
            Some(_) => Err(SchedError::NotExited),
            None => Err(SchedError::NoSuchThread),
        }
    }

    pub fn set_priority(&mut self, tid: Tid, prio: Prio) -> Result<(), SchedError> {
        self.set_priority_on(0, tid, prio)
    }

    pub fn set_priority_on(
        &mut self,
        caller: usize,
        tid: Tid,
        prio: Prio,
    ) -> Result<(), SchedError> {
        if prio > PRIO_MAX {
            return Err(SchedError::BadPriority);
        }
        let t = self.threads.get_mut(&tid).ok_or(SchedError::NoSuchThread)?;
        let old = core::mem::replace(&mut t.prio, prio);
        match t.state {
            State::Runnable if old != prio => {
                self.class.remove(tid);
                self.class.enqueue_tail(tid, prio);
                self.resched_all(caller);
            }
            State::Running => self.resched_all(caller),
            _ => {}
        }
        Ok(())
    }

    /// One timer tick on hart 0 of a one-hart scheduler: advance the clock by one, fire timers,
    /// account the time slice.
    pub fn tick(&mut self) {
        // the tick is charged to the thread that ran it, even if a timer wake below preempts it (T127: charging whoever
        // is current afterwards let a thread woken at every tick make the one it preempted immortal)
        let ran = self.cur[0];
        self.advance_to(self.now + 1, 0);
        match ran {
            Some(c) if self.cur[0] != Some(c) => {
                self.charge_preempted(c, 0);
                self.reschedule_on(0);
            }
            _ => self.tick_slice(0),
        }
    }

    /// A thread that was preempted during this very tick used up one tick of its slice: with the slice gone and an equal or
    /// better thread waiting it goes to the back of its level.
    fn charge_preempted(&mut self, c: Tid, hart: usize) {
        let prio = self.threads[&c].prio;
        if self.threads[&c].state != State::Runnable {
            return;
        }
        let left = self.threads[&c].slice.saturating_sub(1);
        if left > 0 {
            self.threads.get_mut(&c).expect("exists").slice = left;
            return;
        }
        let rotate = {
            let this: &Sched<C> = self;
            this.class
                .would_rotate_where(prio, &|t| this.allowed_ro(t, hart))
        };
        self.threads.get_mut(&c).expect("exists").slice = TIMESLICE_TICKS;
        if rotate {
            self.class.remove(c);
            self.class.enqueue_tail(c, prio);
        }
    }

    /// Advance the clock to `now` (never backwards) and fire the timers that are due; `caller`
    /// is the hart doing it (it reschedules itself at once; others are marked and poked).
    pub fn advance_to(&mut self, now: u64, caller: usize) {
        if now > self.now {
            self.now = now;
        }
        let due: Vec<(u64, Tid)> = self.timers.range(..(self.now + 1, 0)).copied().collect();
        for (deadline, tid) in due {
            self.timers.remove(&(deadline, tid));
            if let Some(t) = self.threads.get_mut(&tid) {
                t.timer = None;
                if t.state == State::Blocked {
                    t.park.cancel();
                    t.state = State::Runnable;
                    let prio = t.prio;
                    self.class.enqueue_tail(tid, prio);
                }
            }
        }
        self.resched_all(caller);
    }

    /// Hart `hart`'s own timer tick: account the time slice of its current thread, rotating it
    /// to the back of its level when the slice is over and an equal or better thread waits.
    pub fn tick_slice(&mut self, hart: usize) {
        if let Some(c) = self.cur[hart] {
            self.slice_left[hart] = self.slice_left[hart].saturating_sub(1);
            if self.slice_left[hart] == 0 {
                let prio = self.threads[&c].prio;
                let rotate = {
                    let this: &Sched<C> = self;
                    this.class
                        .would_rotate_where(prio, &|t| this.allowed_ro(t, hart))
                };
                if rotate {
                    let t = self.threads.get_mut(&c).expect("current exists");
                    t.state = State::Runnable;
                    t.hart = None;
                    self.class.enqueue_tail(c, prio);
                    self.cur[hart] = None;
                    self.dispatch(hart);
                    self.resched_others(hart);
                } else {
                    self.slice_left[hart] = TIMESLICE_TICKS;
                }
            }
        }
        self.reschedule_on(hart);
    }

    /// Check the "exactly one place" rule, the per-hart rules and the timer bookkeeping.
    #[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under (an invariant check of the tests)
    pub fn audit(&self) -> Result<(), String> {
        let mut running = 0;
        for (&tid, t) in &self.threads {
            let queued = self.class.contains(tid);
            let timed = self.timers.iter().filter(|&&(_, x)| x == tid).count();
            match t.state {
                State::Running => {
                    running += 1;
                    let Some(h) = t.hart else {
                        return Err(alloc::format!("thread {tid} is Running on no hart"));
                    };
                    if self.cur[h] != Some(tid) {
                        return Err(alloc::format!(
                            "thread {tid} is Running on hart {h} but that hart's current is {:?}",
                            self.cur[h]
                        ));
                    }
                    if queued {
                        return Err(alloc::format!("running thread {tid} is also queued"));
                    }
                    if t.affinity.is_some_and(|a| a != h) {
                        return Err(alloc::format!(
                            "thread {tid} is pinned to {:?} but runs on hart {h}",
                            t.affinity
                        ));
                    }
                }
                State::Runnable if !queued => {
                    return Err(alloc::format!("runnable thread {tid} is in no queue"))
                }
                State::Blocked | State::Exited if queued => {
                    return Err(alloc::format!(
                        "{:?} thread {tid} is in a run queue",
                        t.state
                    ))
                }
                _ => {}
            }
            if t.state != State::Running && t.hart.is_some() {
                return Err(alloc::format!("thread {tid} ({:?}) has a hart", t.state));
            }
            if t.state != State::Blocked && (timed != 0 || t.timer.is_some()) {
                return Err(alloc::format!("thread {tid} ({:?}) has a timer", t.state));
            }
            if t.state == State::Blocked && t.timer.is_some() != (timed == 1) {
                return Err(alloc::format!(
                    "thread {tid}: timer record disagrees with the timer set"
                ));
            }
            // PK: a blocked thread is prepared; a notification belongs to a thread that is running or runnable
            if t.state == State::Blocked && t.park.state() != crate::park::ParkState::Prepared {
                return Err(alloc::format!("blocked thread {tid} is not prepared"));
            }
            if t.state == State::Blocked && t.park.state() == crate::park::ParkState::Notified {
                return Err(alloc::format!("blocked thread {tid} was notified"));
            }
            if t.state == State::Exited && t.park.state() != crate::park::ParkState::Idle {
                return Err(alloc::format!("exited thread {tid} has a park word set"));
            }
        }
        let designated: Vec<Tid> = self.cur.iter().flatten().copied().collect();
        if designated.len() != running {
            return Err(alloc::format!(
                "{running} running threads, {} designated",
                designated.len()
            ));
        }
        for (i, a) in designated.iter().enumerate() {
            if designated[..i].contains(a) {
                return Err(alloc::format!("thread {a} is designated on two harts"));
            }
        }
        let queued_total: usize = self
            .threads
            .values()
            .filter(|t| t.state == State::Runnable)
            .count();
        if queued_total != self.class.len() {
            return Err(alloc::format!(
                "{queued_total} runnable threads but {} queued entries",
                self.class.len()
            ));
        }
        // Every hart runs the best thread that may run there, or a reschedule is pending for it.
        for h in 0..self.cur.len() {
            if let Some(c) = self.cur[h] {
                let prio = self.threads[&c].prio;
                let better = self
                    .class
                    .would_preempt_where(prio, &|t| self.allowed(t, h));
                if better && !self.resched_pending[h] {
                    return Err(alloc::format!(
                        "hart {h} runs {c} (priority {prio}) while a better thread waits and no reschedule is pending"
                    ));
                }
            }
        }
        Ok(())
    }
}

/// A FIFO of threads waiting for something, on the park protocol: a thread prepares, queues itself and blocks; a
/// waker takes the longest-waiting thread whose wake **counts** (it is blocked, or prepared and not yet blocked). Not
/// the token-era `WaitQueue`: nothing is remembered for a thread that is not waiting. Used for kernel-thread waits
/// (join, the reaper, the self-tests); the user-visible waits register in the wait table instead.
#[derive(Default)]
pub struct Waiters {
    waiters: VecDeque<Tid>,
}

impl Waiters {
    pub fn new() -> Waiters {
        Waiters::default()
    }

    pub fn len(&self) -> usize {
        self.waiters.len()
    }

    pub fn is_empty(&self) -> bool {
        self.waiters.is_empty()
    }

    /// Test hook: queue `tid` without blocking it (the half-way state of a waiter that has prepared and queued but not
    /// yet blocked).
    #[doc(hidden)]
    pub fn test_enqueue(&mut self, tid: Tid) {
        self.waiters.push_back(tid);
    }

    /// Queue the thread running on `hart` and block it. False if a wake that arrived first let it through (it is
    /// then no longer queued).
    pub fn wait_on<C: SchedClass>(
        &mut self,
        sched: &mut Sched<C>,
        hart: usize,
    ) -> Result<bool, SchedError> {
        let me = sched.current_on(hart).ok_or(SchedError::NoCurrent)?;
        sched.prepare_block_on(hart)?;
        // a thread is queued at most once: a stale entry (it was woken some other way) must not swallow a later wake
        self.waiters.retain(|&t| t != me);
        self.waiters.push_back(me);
        let blocked = sched.block_current_on(hart)?;
        if !blocked {
            self.waiters.retain(|&t| t != me);
        }
        Ok(blocked)
    }

    /// `wait_on` with a deadline (absolute ticks). After waking, the caller tells a wake from the deadline by
    /// re-checking its condition and the clock; a deadline wake leaves a stale entry, which the next wake skips and
    /// the thread's next wait replaces.
    pub fn wait_until_on<C: SchedClass>(
        &mut self,
        sched: &mut Sched<C>,
        hart: usize,
        deadline: u64,
    ) -> Result<bool, SchedError> {
        let me = sched.current_on(hart).ok_or(SchedError::NoCurrent)?;
        sched.prepare_block_on(hart)?;
        self.waiters.retain(|&t| t != me);
        self.waiters.push_back(me);
        let blocked = sched.sleep_until_on(hart, deadline)?;
        if !blocked {
            self.waiters.retain(|&t| t != me);
        }
        Ok(blocked)
    }

    /// Wake the longest-waiting thread whose wake counts; stale entries (gone, or neither blocked nor prepared) are
    /// dropped. A prepared thread that has not blocked yet is notified, so it will not block: that is a wake.
    pub fn wake_one_on<C: SchedClass>(
        &mut self,
        sched: &mut Sched<C>,
        caller: usize,
    ) -> Option<Tid> {
        while let Some(tid) = self.waiters.pop_front() {
            if sched.wake_counted_on(caller, tid) == Ok(true) {
                return Some(tid);
            }
        }
        None
    }

    pub fn wake_all_on<C: SchedClass>(&mut self, sched: &mut Sched<C>, caller: usize) -> usize {
        let mut n = 0;
        while self.wake_one_on(sched, caller).is_some() {
            n += 1;
        }
        n
    }
}
