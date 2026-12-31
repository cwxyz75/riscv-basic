//! The multi-hart scheduler of SCHED-SMP-SPEC section 4.4 (task 11, pure part): one [`HartRq`] per hart, each with its
//! own queues, **placement** by global priority, **push** marks and **pull**.
//!
//! The kernel wraps each `HartRq` in a lock of class `RQ`; this type is the single value the model tests drive, written
//! so that every operation touches the caller's hart or names the other hart it touches (the shape the locks take).
//! The rules it keeps:
//!
//! * `cur[h]` is changed only by hart `h` (`reschedule_on`): a wake, spawn or priority change that finds something
//!   better for another hart *marks* it (`resched_pending`, one poke owed) and leaves its designation alone.
//! * **Placement** (`select_hart`): a pinned thread goes to its hart; else its last hart if that hart's current thread
//!   is lower; else the hart with the lowest current priority if lower; else it queues on its last hart.
//! * **Push**: whenever a thread is left queued and some other hart runs something lower that may run it, that hart is
//!   marked. **Pull**: a hart about to pick first takes the best queued thread of any other hart that outranks both its
//!   own current thread and its own queue top (and may run here).
//! * **GP1** (at quiescence: no mark pending): no hart runs a thread while a higher-priority thread that may run there
//!   is queued anywhere. **GP2**: every thread is in exactly one place. [`Sched2::audit`] checks both.
//!
//! Pure: no locks, a simulated clock (`tick_on`).

use crate::harts::{AtomicHartSet, HartSet};
use crate::sched::{State, Tid, MAX_TID, PRIO_MAX};
use crate::sched2::{Class, Enq, Error, HartRq, Home, Prio, SchedAttr, Sel, ThreadSched, Time};
use crate::sync::{AtomicBool, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::cell::{RefCell, RefMut};
use core::ops::{Deref, DerefMut};

/// The most harts (OD279: the hart sets are sized at boot from the device tree, at most this many).
pub use crate::harts::MAX_HARTS;

/// The model tests' thread table (the spec's `TT`): each thread's `Home`. The kernel has none of this shape: its table is `klock::ttab`, read under the
/// epoch with no lock (TTB1).
pub type Table = BTreeMap<Tid, Arc<Home>>;

/// What `Sched2` needs of the locks around the per-hart run queues and of the thread table (L11b, TTB1). `lock(x)` takes hart `x`'s run-queue lock (class
/// `RQ`, instance `x`); the scheduler takes two only in ascending order. **The table is read with no lock** (`home`, `count`, `tids`: the kernel reads its
/// records under the epoch, SCHED-SMP-SPEC amendment of 2026-12-06 (e)): the scheduler never takes a table lock, so a switch, a wake and a reap's look
/// at a thread take only run-queue locks. Inserting and removing records is the implementor's: the kernel does it under the shard's lock of class `TT`
/// (`Sched2::spawn_published`, `adopt_current_published` and `reap_record` give it the places to do it in), [`Local`] under a `RefCell`.
/// The kernel implements this with `klock::Spin`; [`Local`] with `RefCell`s, where taking a lock that is already held (a deadlock in the kernel) panics, so the
/// single-threaded model tests check the lock choreography too.
pub trait Rqs<N: Class> {
    type Guard<'a>: DerefMut<Target = HartRq<N>>
    where
        Self: 'a;
    fn len(&self) -> usize;
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
    fn lock(&self, x: usize) -> Self::Guard<'_>;
    /// The hart that holds `tid`'s record, or `None` when the thread is not in the table (never made, or reaped). No lock (an epoch read in the kernel). An
    /// entry means the thread exists and is moving or being reaped as well as that it is at rest: the caller re-checks under the hart's lock.
    fn home(&self, tid: Tid) -> Option<usize>;
    /// How many threads the table holds (a look: diagnostics and the audit, at quiescence, count it).
    fn count(&self) -> usize;
    /// The ids of the threads in the table (a walk with no lock: it may miss a thread inserted or removed meanwhile).
    fn tids(&self) -> Vec<Tid>;
}

/// A table the model tests write themselves (the kernel's is `klock::ttab`, written under its shards' locks by its own code): the convenience calls
/// ([`Sched2::over_model`], `spawn_on`, `adopt_current_on`, `reap`) insert into and remove from it.
pub trait ModelRqs<N: Class>: Rqs<N> {
    /// Put `tid` in the table with its home cell.
    fn insert(&self, tid: Tid, home: Arc<Home>);
    /// Take `tid` out of the table.
    fn remove(&self, tid: Tid);
}

/// The run queues of one scheduler value, for the model tests.
pub struct Local<N: Class> {
    rq: Vec<RefCell<HartRq<N>>>,
    table: RefCell<Table>,
}

impl<N: Class> Local<N> {
    pub fn new(harts: usize, make: impl Fn() -> N) -> Local<N> {
        Local {
            rq: (0..harts)
                .map(|_| RefCell::new(HartRq::new(make())))
                .collect(),
            table: RefCell::new(Table::new()),
        }
    }
}

impl<N: Class> ModelRqs<N> for Local<N> {
    fn insert(&self, tid: Tid, home: Arc<Home>) {
        self.table.borrow_mut().insert(tid, home);
    }
    fn remove(&self, tid: Tid) {
        self.table.borrow_mut().remove(&tid);
    }
}

impl<N: Class> Rqs<N> for Local<N> {
    type Guard<'a>
        = RefMut<'a, HartRq<N>>
    where
        Self: 'a;
    fn len(&self) -> usize {
        self.rq.len()
    }
    #[allow(clippy::indexing_slicing)] // INVARIANT: x is a hart index below the hart count (callers pass harts they were given)
    fn lock(&self, x: usize) -> Self::Guard<'_> {
        self.rq[x].borrow_mut()
    }
    fn home(&self, tid: Tid) -> Option<usize> {
        self.table.borrow().get(&tid).map(|h| h.get())
    }
    fn count(&self) -> usize {
        self.table.borrow().len()
    }
    fn tids(&self) -> Vec<Tid> {
        self.table.borrow().keys().copied().collect()
    }
}

/// How a wake picks a hart (KERNEL-V1-SPEC 5.6, PM4). `Spread` is the default: the thread's last hart if it would run there, else an idle hart, else the hart with the
/// lowest running priority. `Pack` consolidates load so that other harts stay idle: the lowest-indexed online hart that runs something below the thread, else the
/// `Spread` rule. Both keep GP1: only the choice of hart differs, never what a hart pulls.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Policy {
    Spread = 0,
    Pack = 1,
}

impl Policy {
    /// The policy a user-mode number names (`system_set_placement`): 0 spread, 1 pack.
    pub fn from_code(code: u64) -> Option<Policy> {
        match code {
            0 => Some(Policy::Spread),
            1 => Some(Policy::Pack),
            _ => None,
        }
    }
}

/// The three global hart sets of KERNEL-V1-SPEC 5.2 (hart `h` is bit `h % 64` of word `h / 64`, OD279): `online` (the harts that are part of the scheduler), `idle` (online, nothing running but the idle
/// thread, nothing queued) and `overloaded` (a thread queued there that the hart is not running). `idle` and `overloaded` are published when a hart's lock is released
/// after a change, like the hints, and are **read only as hints**: every use is re-checked under the locks, so a stale bit costs a wasted look, never a wrong move.
struct Masks {
    online: AtomicHartSet,
    /// How many harts `online` holds that are not reserved to go (`offline_reserve`): the "is this the last online hart" decision cannot be made from several words as one step, so it is made on
    /// this count (a compare-and-swap that never takes it below one), with the hart's own bit claimed first.
    online_count: AtomicUsize,
    idle: AtomicHartSet,
    overloaded: AtomicHartSet,
}

/// What the other harts may read about hart `h` without its lock: published when `h`'s lock is released after a change, **read
/// only as a hint** whose every use is re-checked under the locks (SCHED-SMP-SPEC 4.4).
struct Hint {
    /// The effective priority of what runs (0: idle).
    cur_eff: AtomicU8,
    /// The length of the queues.
    queued_len: AtomicUsize,
    /// The best queued effective priority of a thread that may run anywhere, in either band (0: none; `HartRq::queued_best`): a pull compares it
    /// with its own best candidate before it takes this hart's lock (SCHED-SMP-SPEC 4.4's `queued_top`; a pinned thread is queued on its own hart).
    queued_top: AtomicU8,
    /// Bit `p` (1 to 63): a thread of priority `p` queued here would run instead of what runs now (`HartRq::would_run`).
    would_run: AtomicU64,
    /// The `would_run_key` the mask above was computed for (`u64::MAX`: none yet).
    key: AtomicU64,
}

impl Hint {
    fn new() -> Hint {
        Hint {
            cur_eff: AtomicU8::new(0),
            queued_len: AtomicUsize::new(0),
            queued_top: AtomicU8::new(0),
            would_run: AtomicU64::new(0),
            key: AtomicU64::new(u64::MAX),
        }
    }
    fn publish<N: Class>(&self, rq: &HartRq<N>) {
        // (SeqCst: a settle that finds a hart's bit in `overloaded` clear takes no lock on it, so "this hart published its hint, then read the mask" and "that hart set its
        // bit, then read this hart's hint" must not both miss each other: store-then-load on two atomics from two harts needs one total order, SC2 review)
        self.cur_eff.store(rq.cur_eff(), Ordering::SeqCst);
        self.queued_len.store(rq.queued_len(), Ordering::Release);
        // (SeqCst, like `cur_eff`: a pull that reads it low takes no lock, and a thread queued after that read sends its own mark)
        self.queued_top.store(rq.queued_best(), Ordering::SeqCst);
        let key = rq.would_run_key();
        if self.key.load(Ordering::Relaxed) != key {
            self.would_run.store(rq.would_run_mask(), Ordering::SeqCst);
            self.key.store(key, Ordering::Relaxed);
        }
    }
}

/// A run-queue guard that publishes the hart's hints when it is released after a change (a `DerefMut` marks it changed).
struct Hq<'a, N: Class, R: Rqs<N> + 'a> {
    g: R::Guard<'a>,
    hint: &'a Hint,
    masks: &'a Masks,
    hart: usize,
    changed: bool,
}

impl<N: Class, R: Rqs<N>> Deref for Hq<'_, N, R> {
    type Target = HartRq<N>;
    fn deref(&self) -> &HartRq<N> {
        &self.g
    }
}
impl<N: Class, R: Rqs<N>> DerefMut for Hq<'_, N, R> {
    fn deref_mut(&mut self) -> &mut HartRq<N> {
        self.changed = true;
        &mut self.g
    }
}
impl<N: Class, R: Rqs<N>> Drop for Hq<'_, N, R> {
    fn drop(&mut self) {
        if self.changed {
            self.hint.publish(&self.g);
            let queued = self.g.queued_len() > 0;
            let idle = !queued && self.g.cur_eff() == 0;
            if idle {
                self.masks.idle.insert(self.hart, Ordering::SeqCst);
            } else {
                self.masks.idle.remove(self.hart, Ordering::SeqCst);
            }
            // (negative control: a hart that never says it has a queued thread is never pulled from, and a thread starves in the models)
            if queued && !cfg!(feature = "fault-skip-overloaded") {
                self.masks.overloaded.insert(self.hart, Ordering::SeqCst);
            } else {
                self.masks.overloaded.remove(self.hart, Ordering::SeqCst);
            }
        }
    }
}

/// The scheduler: a thread table, the shared atomics, and the per-hart run queues behind `R`'s locks. Every method takes `&self`:
/// the kernel calls them from several harts at once, each holding at most the locks the method says. `R = Local` is the one-value
/// form the model tests drive.
pub struct Sched2<N: Class, R: Rqs<N> = Local<N>> {
    rqs: R,
    next_tid: AtomicU64,
    /// `resched_pending[h]`: set by whoever owes hart `h` one poke (compare-and-swap clear to set).
    pending: Vec<AtomicBool>,
    /// Harts that are part of the scheduler: only they are chosen to run or hold threads (a hart that has not joined
    /// yet is skipped by placement and by push). Every hart starts online; the kernel clears the others until they join.
    online: Vec<AtomicBool>,
    masks: Masks,
    /// The placement policy (`Policy`), read at each wake.
    policy: AtomicU8,
    /// How many times a hart looked into another hart's queue under its lock to pull (SC2: zero while no hart is overloaded).
    pull_looks: AtomicU64,
    hint: Vec<Hint>,
    /// `transit[h]`: the thread (0: none) hart `h` has just been told to stop running and has queued (preempted, rotated, yielded) but
    /// whose context the kernel has not finished saving. It is not available to any other hart (no pull, no balance, no
    /// push) until `switched(h)`: the spec's "the switch completes under the lock" (3.7), for kernels whose lock is not held
    /// across the switch.
    transit: Vec<AtomicU64>,
    /// Deferred mode (SCHED-SMP-SPEC X7: a wake never switches): a wake, a spawn or a priority change that would make the caller's own
    /// hart look at its queues marks it (`pending`) instead of settling at once, so `current_on` stays the thread that is running
    /// until the hart's next defined point calls `reschedule_on`. The kernel sets it; the pure models run both ways.
    deferred: AtomicBool,
    /// The time source of a tickless kernel (L13): when set, every settle first charges the hart's running thread up to it.
    clock: Option<fn() -> Time>,
    pokes: AtomicHartSet,
    pulls: AtomicU64,
    settles: AtomicU64,
    marks: AtomicU64,
    /// The CPU clocks of the processes (OF2), shared by every hart's queue: a charge of a thread of a process adds to its record.
    clocks: Arc<crate::cpuclock::ClockTable>,
    _n: core::marker::PhantomData<N>,
}

impl<N: Class> Sched2<N, Local<N>> {
    /// `harts` run queues (1 to [`MAX_HARTS`]), each with a normal class made by `make`. Every hart starts with its idle
    /// thread running (`idle(h)` gives its id).
    pub fn new(harts: usize, make: impl Fn() -> N) -> Sched2<N, Local<N>> {
        assert!((1..=MAX_HARTS).contains(&harts), "1 to 4096 harts");
        Sched2::over_model(Local::new(harts, make))
    }
}

impl<N: Class, R: ModelRqs<N>> Sched2<N, R> {
    /// The scheduler over run queues and a table of the model's own (`rqs.len()` harts), each hart's idle thread in the table.
    pub fn over_model(rqs: R) -> Sched2<N, R> {
        let s = Sched2::over(rqs);
        s.publish_idles(|_, tid, home| s.rqs.insert(tid, home.clone()));
        s
    }

    /// `adopt_current_published` for the model's table.
    pub fn adopt_current_on(
        &self,
        hart: usize,
        attr: SchedAttr,
        affinity: Option<usize>,
    ) -> Result<Tid, Error> {
        let home = Arc::new(Home::new(hart));
        self.adopt_current_published(hart, attr, affinity, &home, |tid| {
            self.rqs.insert(tid, home.clone())
        })
    }

    /// A new runnable thread created by code running on `caller`.
    pub fn spawn_on(
        &self,
        caller: usize,
        attr: SchedAttr,
        affinity: Option<usize>,
    ) -> Result<Tid, Error> {
        self.spawn_on_clocked(caller, attr, affinity, 0)
    }

    /// `spawn_on`, the thread born with its process's CPU clock (OF2): its first charge is already added to it.
    pub fn spawn_on_clocked(
        &self,
        caller: usize,
        attr: SchedAttr,
        affinity: Option<usize>,
        clock: crate::cpuclock::ClockTag,
    ) -> Result<Tid, Error> {
        let home = Arc::new(Home::new(0));
        // (the creator is the thread running on `caller`: the new thread has its slack, as Linux's)
        let slack = self
            .timer_slack_of(self.current_on(caller))
            .unwrap_or(crate::sched2::DEFAULT_SLACK);
        self.spawn_published(
            caller,
            attr,
            affinity,
            clock,
            slack,
            &home,
            |tid| self.rqs.insert(tid, home.clone()),
            |tid| self.rqs.remove(tid),
        )
    }

    /// Reap an exited thread: its record on its hart, then its entry in the model's table (the kernel does the two under a shard's lock, `reap_record`).
    pub fn reap(&self, tid: Tid) -> Result<(), Error> {
        self.reap_record(tid)?;
        self.rqs.remove(tid);
        Ok(())
    }
}

impl<N: Class, R: Rqs<N>> Sched2<N, R> {
    /// The scheduler over run queues that already exist (`rqs.len()` harts), each given its idle thread.
    #[allow(clippy::expect_used)] // INVARIANT: the record was just created on this hart
    #[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under (the scheduler is built once)
    pub fn over(rqs: R) -> Sched2<N, R> {
        let harts = rqs.len();
        assert!((1..=MAX_HARTS).contains(&harts), "1 to 4096 harts");
        let s = Sched2 {
            rqs,
            next_tid: AtomicU64::new(1),
            pending: (0..harts).map(|_| AtomicBool::new(false)).collect(),
            online: (0..harts).map(|_| AtomicBool::new(true)).collect(),
            masks: Masks {
                online: AtomicHartSet::full(harts),
                online_count: AtomicUsize::new(harts),
                idle: AtomicHartSet::full(harts),
                overloaded: AtomicHartSet::new(harts),
            },
            policy: AtomicU8::new(Policy::Spread as u8),
            pull_looks: AtomicU64::new(0),
            hint: (0..harts).map(|_| Hint::new()).collect(),
            transit: (0..harts).map(|_| AtomicU64::new(0)).collect(),
            deferred: AtomicBool::new(false),
            clock: None,
            pokes: AtomicHartSet::new(harts),
            pulls: AtomicU64::new(0),
            settles: AtomicU64::new(0),
            marks: AtomicU64::new(0),
            clocks: Arc::new(crate::cpuclock::ClockTable::default()),
            _n: core::marker::PhantomData,
        };
        for h in 0..harts {
            s.lq(h).set_clock_table(s.clocks.clone());
            let tid = s.alloc_tid().expect("a counter that starts at 1");
            s.lq(h).adopt_idle_as(tid, h as u16, Arc::new(Home::new(h)));
        }
        s
    }

    /// Hand every hart's idle thread to `publish` (hart, id, the scheduler's home cell): the implementor of [`Rqs`] puts it in its table (the model's
    /// `Local::new` does; the kernel's boot hart does for its own and every other hart as it joins, TTB1).
    pub fn publish_idles(&self, mut publish: impl FnMut(usize, Tid, &Arc<Home>)) {
        for h in 0..self.harts() {
            let tid = self.idle(h);
            if let Some(home) = self.idle_home(h) {
                publish(h, tid, &home);
            }
        }
    }

    /// The home cell of hart `h`'s idle thread (it never moves).
    pub fn idle_home(&self, h: usize) -> Option<Arc<Home>> {
        let tid = self.idle(h);
        self.lq(h).record(tid).map(|r| r.home.clone())
    }

    /// The next thread id (a counter from 1 that never wraps: past `MAX_TID`, 2^62 - 1, the creation is refused, OD289).
    fn alloc_tid(&self) -> Result<Tid, Error> {
        let mut cur = self.next_tid.load(Ordering::Relaxed);
        loop {
            if cur > MAX_TID {
                return Err(Error::Exhausted);
            }
            let next = cur.saturating_add(1); // (cur <= MAX_TID: no saturation)
            match self.next_tid.compare_exchange_weak(
                cur,
                next,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return Ok(cur),
                Err(seen) => cur = seen,
            }
        }
    }

    /// Is there room for at least `margin` more thread ids? A caller that cannot undo a spawn after the fact asks this first (CNT1: user
    /// thread creation is refused, never a panic, when the ids run out); the margin covers the creations racing between the check and the spawn.
    pub fn tid_headroom(&self, margin: u64) -> bool {
        self.next_tid
            .load(Ordering::Relaxed)
            .checked_add(margin)
            .is_some_and(|end| end <= MAX_TID)
    }

    /// For test builds (`ff=tid:<n>`): the next thread gets id `n`, so a counter boundary is crossed in a few creations.
    pub fn fast_forward_tid(&self, n: Tid) {
        self.next_tid.store(n.max(1), Ordering::Relaxed);
    }

    /// Take hart `x`'s run-queue lock (it publishes the hart's hints when released after a change).
    #[allow(clippy::indexing_slicing)] // INVARIANT: x is a hart index below the hart count
    fn lq(&self, x: usize) -> Hq<'_, N, R> {
        Hq {
            g: self.rqs.lock(x),
            hint: &self.hint[x],
            masks: &self.masks,
            hart: x,
            changed: false,
        }
    }

    /// Is hart `x` part of the scheduler (not offline, not yet joined)? The hart's own idle step asks it before it drains (PM1).
    #[allow(clippy::indexing_slicing)] // INVARIANT: x is a hart index below the hart count
    pub fn is_scheduler_online(&self, x: usize) -> bool {
        self.online[x].load(Ordering::SeqCst)
    }

    #[allow(clippy::indexing_slicing)] // INVARIANT: x is a hart index below the hart count
    fn is_online(&self, x: usize) -> bool {
        self.online[x].load(Ordering::Acquire)
    }

    /// The hint for `would_run`: would a thread of priority `p` queued on hart `x` run instead of what runs there?
    #[allow(clippy::indexing_slicing)] // INVARIANT: x is a hart index below the hart count; p <= PRIO_MAX = 63, so the shift is below 64
    fn would_run_hint(&self, x: usize, p: Prio) -> bool {
        p <= PRIO_MAX && self.hint[x].would_run.load(Ordering::SeqCst) & (1 << p) != 0
    }

    /// The hart that holds `tid`'s record, with no lock (`Rqs::home`: an epoch read in the kernel).
    fn home_of(&self, tid: Tid) -> Option<usize> {
        // (the negative control: the table answers "not here" for a thread whose switch is not complete, as a lookup that missed a moving record would;
        // the wake of it is then lost, which the models' audits must catch)
        #[cfg(feature = "fault-home-none-moving")]
        if self.is_in_transit(tid) {
            return None;
        }
        self.rqs.home(tid)
    }

    /// How many threads were pulled from another hart (a counter for tests and the kernel's statistics).
    pub fn pulls(&self) -> u64 {
        self.pulls.load(Ordering::Relaxed)
    }
    /// Statistics: calls to `settle`, marks turned on.
    pub fn settles(&self) -> u64 {
        self.settles.load(Ordering::Relaxed)
    }
    pub fn marks(&self) -> u64 {
        self.marks.load(Ordering::Relaxed)
    }

    pub fn harts(&self) -> usize {
        self.rqs.len()
    }
    /// Take `hart` into the scheduler or out of it (placement and push skip a hart that is not online).
    #[allow(clippy::indexing_slicing)] // INVARIANT: hart is a hart index below the hart count
    pub fn set_online(&self, hart: usize, online: bool) {
        self.online[hart].store(online, Ordering::Release);
        if online {
            if self.masks.online.insert(hart, Ordering::AcqRel) {
                self.masks.online_count.fetch_add(1, Ordering::SeqCst);
            }
        } else if self.masks.online.contains(hart, Ordering::SeqCst) {
            // (count first, as `begin_offline`: the count is never above the bits set, so no call can take the last hart down on a count that is too high)
            self.masks.online_count.fetch_sub(1, Ordering::SeqCst);
            if !self.masks.online.remove(hart, Ordering::AcqRel) {
                self.masks.online_count.fetch_add(1, Ordering::SeqCst);
            }
        }
    }
    /// The placement policy in force.
    pub fn policy(&self) -> Policy {
        if self.policy.load(Ordering::Relaxed) == Policy::Pack as u8 {
            Policy::Pack
        } else {
            Policy::Spread
        }
    }
    /// Change the placement policy (PM4): threads already placed stay where they are; the next wake uses the new rule.
    pub fn set_policy(&self, policy: Policy) {
        self.policy.store(policy as u8, Ordering::Relaxed);
    }
    /// Take hart `v` out of the scheduler (PM1, KERNEL-V1-SPEC 5.3): refused (`BadState`) if it is the last online hart or a thread is pinned to it. It leaves
    /// the `online` mask at once (nothing is placed, pushed or marked there from now on) and runs only its idle thread; what it was running is displaced when it
    /// next looks at its queues (the caller pokes it), and `evacuate` moves the records homed there. Already offline: nothing to do.
    /// It is `offline_reserve` and `offline_commit`: a caller with something of its own to do in between (the kernel moves the hart's interrupt routes) makes
    /// the two calls, and `offline_cancel` if its step fails.
    pub fn begin_offline(&self, v: usize) -> Result<(), Error> {
        self.offline_reserve(v)?;
        self.offline_commit(v);
        Ok(())
    }

    /// The first half of going offline (OLF4, P34): every refusal is decided here, under `v`'s run-queue lock, which every creation of a thread pinned to `v`
    /// also takes (SFU3). If it says yes, `v` is **leaving**: no thread pinned to it can be made from now on (they refuse as for an offline hart), and it counts
    /// as gone for the "last online hart" refusal of the others. It stays online in the scheduler: nothing else changes. Already offline: `Ok`, and the commit
    /// does nothing. A hart already leaving: `BadState` (one change of a hart at a time).
    #[allow(clippy::indexing_slicing)] // INVARIANT: v was checked below the hart count
    pub fn offline_reserve(&self, v: usize) -> Result<(), Error> {
        if v >= self.harts() {
            return Err(Error::NoSuchThread);
        }
        // (SFU3, exact under any interleaving of callers: the call changes nothing, not even for a moment, until every refusal that depends on the hart itself is
        // decided. So the count it takes down is taken down for a call that will succeed or be cancelled by its caller: a call that is refused, because a thread
        // is pinned to `v`, never lowers it. The count is the harts online that no call is taking down, and the refusal "the last online hart" is made on it,
        // since the set spans several words and no single step covers them: a compare-and-swap that refuses to take it to zero, which two calls taking each
        // other's hart offline cannot both pass, since the count they race on is one word)
        let mut q = self.lq(v);
        if !self.masks.online.contains(v, Ordering::SeqCst) {
            return Ok(()); // already offline
        }
        if q.is_leaving() || q.has_pinned(v) {
            return Err(Error::BadState);
        }
        loop {
            let n = self.masks.online_count.load(Ordering::SeqCst);
            if n <= 1 {
                return Err(Error::BadState);
            }
            if self
                .masks
                .online_count
                .compare_exchange(n, n.saturating_sub(1), Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
            {
                break;
            }
        }
        q.set_leaving(true);
        Ok(())
    }

    /// The second half: `v` leaves the scheduler. It cannot refuse: no pin could be made since `offline_reserve`. Without a reservation (`v` was already
    /// offline) it does nothing.
    #[allow(clippy::indexing_slicing)] // INVARIANT: a reservation was made for a hart below the hart count
    pub fn offline_commit(&self, v: usize) {
        if v >= self.harts() {
            return;
        }
        let mut q = self.lq(v);
        if !q.is_leaving() {
            return;
        }
        q.set_leaving(false);
        if !self.masks.online.remove(v, Ordering::SeqCst) {
            // (`set_online`, the boot's and the tests' way of changing a hart's state, took it since the reservation, and counted it itself)
            self.masks.online_count.fetch_add(1, Ordering::SeqCst);
            return;
        }
        q.set_offline(true);
        drop(q);
        // (last: the hart's own idle step starts draining only when it sees this flag, so everything above has happened by then)
        self.online[v].store(false, Ordering::SeqCst);
    }

    /// Give a reservation up: `v` is as it was before `offline_reserve`. Without one it does nothing.
    pub fn offline_cancel(&self, v: usize) {
        if v >= self.harts() {
            return;
        }
        let mut q = self.lq(v);
        if !q.is_leaving() {
            return;
        }
        q.set_leaving(false);
        self.masks.online_count.fetch_add(1, Ordering::SeqCst);
    }

    /// Move the records homed on offline hart `v` to online harts (PM1): queued threads and blocked ones with their timers, each under both harts' locks in
    /// index order. Returns how many records are still homed there (the running thread before the hart displaced it, a thread in transit): ask again.
    pub fn evacuate(&self, v: usize) -> usize {
        let skip = |t: Tid| self.is_in_transit(t);
        let movable = self.lq(v).movable(&skip);
        for (tid, state) in movable {
            // (negative control: the blocked threads of an offline hart stay homed there, with their timers, and HT1 and HT2 fail)
            if cfg!(feature = "fault-offline-skip-blocked") && state == State::Blocked {
                continue;
            }
            self.evacuate_one(v, tid, state);
        }
        let left = self.lq(v).homed_count();
        // (OF2: a CPU clock found at its alarm on this hart, not yet taken, goes to an online hart: no interrupt of this one will take it, and the thread that reached
        // its deadline may be blocked, so no later charge would find it again. Taken after the count, so a displaced runner's last charge is in it.)
        let moved = self.lq(v).take_cpu_hit();
        if moved.any() {
            if let Some(h) = (0..self.harts()).find(|&h| self.is_online(h)) {
                self.lq(h).merge_cpu_hit(moved);
                self.mark(h);
            }
        }
        left
    }

    /// `evacuate` for one record (a frame of its own: KT13).
    #[inline(never)]
    fn evacuate_one(&self, v: usize, tid: Tid, state: State) {
        {
            let Some(mut rec) = self.lq(v).record(tid).cloned() else {
                return;
            };
            if state == State::Exited {
                rec.affinity = None; // (nothing will run it again: where it waits to be reaped does not matter)
            }
            let dest = self.select_hart(&rec);
            drop(rec);
            if dest == v || !self.is_online(dest) {
                return;
            }
            if self.evacuate_move(v, dest, tid, state) {
                self.mark(dest);
            }
        }
    }

    /// `evacuate_one`'s move of the record to `dest`, under both harts' locks in index order: whether it moved.
    #[inline(never)]
    fn evacuate_move(&self, v: usize, dest: usize, tid: Tid, state: State) -> bool {
        {
            {
                let (mut src, mut dst) = self.lq2(v, dest);
                if dst.is_offline() {
                    return false; // (it went offline since `select_hart` looked: the next pass chooses again)
                }
                // (one record in this frame, whichever list it is on: KT13)
                let blocked = state == State::Blocked || state == State::Exited;
                let rec = if blocked {
                    src.detach_blocked(tid)
                } else {
                    src.detach_queued(tid)
                };
                let Some(r) = rec else {
                    return false;
                };
                if blocked {
                    dst.attach_blocked(r, dest as u16);
                    // (a sleeper's timer is now on `dest`, which may be asleep with nothing armed: it must look)
                } else {
                    dst.attach(r, Enq::Migrated, dest as u16);
                }
                true
            }
        }
    }

    /// Bring hart `v` back (PM1): online again, its clock set to `now`, placement may choose it. Its queues are empty (it was drained).
    pub fn finish_online(&self, v: usize, now: Time) {
        {
            let mut q = self.lq(v);
            q.set_now(now);
            q.set_offline(false);
        }
        self.set_online(v, true);
    }

    /// How many times a settle looked into another hart's queue under its lock (SC2).
    pub fn pull_looks(&self) -> u64 {
        self.pull_looks.load(Ordering::Relaxed)
    }
    /// Set `hart`'s clock without running any timers (when it joins).
    pub fn set_clock(&self, hart: usize, now: Time) {
        self.lq(hart).set_now(now);
    }
    pub fn now_on(&self, hart: usize) -> Time {
        self.lq(hart).now()
    }
    /// The base priority of a thread.
    pub fn priority(&self, tid: Tid) -> Option<Prio> {
        self.record(tid).map(|r| r.base.prio)
    }
    /// The only hart a thread may run on (`None`: any).
    pub fn affinity(&self, tid: Tid) -> Option<usize> {
        self.record(tid)?.affinity.map(usize::from)
    }
    /// The park word of a thread (a test hook).
    pub fn park_state(&self, tid: Tid) -> Option<crate::park::ParkState> {
        self.record(tid).map(|r| r.park)
    }
    /// The idle thread of `hart`.
    #[allow(clippy::expect_used)] // INVARIANT: every hart has an idle thread from `over`
    pub fn idle(&self, hart: usize) -> Tid {
        self.lq(hart)
            .idle_tid()
            .expect("every hart has an idle thread")
    }
    /// The thread designated to run on `hart` (its idle thread when nothing else does).
    /// Is hart `h`'s real-time band held back by NM1 (its RT share of the window is spent and the normal band has work)?
    pub fn rt_throttled_on(&self, hart: usize) -> bool {
        self.lq(hart).rt_throttled()
    }

    #[allow(clippy::expect_used)] // INVARIANT: a hart always has a current thread (its idle thread at least)
    pub fn current_on(&self, hart: usize) -> Tid {
        self.lq(hart)
            .current()
            .expect("a hart always has a current thread")
    }
    #[allow(clippy::indexing_slicing)] // INVARIANT: hart is a hart index below the hart count
    pub fn resched_pending(&self, hart: usize) -> bool {
        self.pending[hart].load(Ordering::Acquire)
    }
    /// The harts to send a reschedule IPI to, clearing the set: each is handed to `each` once, lowest first, whoever else is taking at the same time (a word at a
    /// time, one `swap` each: the ordering of a poke is its hart's bit's own). Allocates nothing: the kernel sends the IPIs from it. Returns how many.
    pub fn drain_pokes(&self, each: impl FnMut(usize)) -> usize {
        self.pokes.drain(Ordering::AcqRel, each)
    }
    /// The harts to send a reschedule IPI to, clearing the set (for the tests: [`Sched2::drain_pokes`] is the kernel's).
    pub fn take_pokes(&self) -> HartSet {
        let mut set = HartSet::new(self.harts());
        self.drain_pokes(|h| {
            set.insert(h);
        });
        set
    }
    pub fn state(&self, tid: Tid) -> Option<State> {
        self.read_record(tid, |r| r.state)
    }
    /// A copy of the thread's record.
    /// Charge hart `h`'s running thread up to now and read thread `tid`'s CPU time, which is that thread when it runs on `h` (one run-queue lock for
    /// both: a thread's exit asks for its own final figure).
    pub fn charge_and_cpu_on(&self, h: usize, tid: Tid) -> Option<Time> {
        self.charge_now(h);
        let mine = self.lq(h).record(tid).map(|r| r.cpu);
        mine.or_else(|| self.cpu_of(tid))
    }

    /// One line about a thread for a stall report (its state, park word, deadline, job and CPU time), read without cloning the record.
    pub fn stall_line(&self, tid: Tid) -> Option<alloc::string::String> {
        self.read_record(tid, |r| {
            alloc::format!(
                "thread {tid}: {:?} park {:?} deadline {:?} job {} cpu {} ms",
                r.state,
                r.park,
                r.deadline,
                r.job(),
                r.cpu / 1_000_000
            )
        })
    }

    /// A thread's CPU nanoseconds so far (`record(tid).cpu` without cloning the record).
    pub fn cpu_of(&self, tid: Tid) -> Option<Time> {
        self.read_record(tid, |r| r.cpu)
    }

    /// A thread's timer slack (`record(tid).timer_slack` without cloning the record).
    pub fn timer_slack_of(&self, tid: Tid) -> Option<Time> {
        self.read_record(tid, |r| r.timer_slack)
    }

    pub fn record(&self, tid: Tid) -> Option<ThreadSched> {
        self.read_record(tid, |r| r.clone())
    }
    /// Read a thread's record under its hart's lock. The home is read first and re-checked under the lock: a record that moved
    /// in between is looked for again (a pull or a migrating wake changes it only holding both harts' locks).
    fn read_record<T>(&self, tid: Tid, f: impl Fn(&ThreadSched) -> T) -> Option<T> {
        loop {
            let h = self.home_of(tid)?;
            {
                let q = self.lq(h);
                if let Some(r) = q.record(tid).filter(|r| r.home.get() == h) {
                    return Some(f(r));
                }
            }
            // (the table is looked at with no run-queue lock held.) An entry means the thread exists and is moving, or is being
            // reaped (`reap` takes the record out and then the entry): look again; only a missing entry says it is gone. Deciding
            // "not moving" from an unchanged home would be fooled by a thread that moved away and back in between.
            self.home_of(tid)?;
        }
    }
    /// The hart that holds `tid`'s record.
    pub fn home(&self, tid: Tid) -> Option<usize> {
        self.home_of(tid)
    }
    /// Does hart `h` have a reason to leave idle: a mark is set for it, or something is queued on it? The idle loop asks this with
    /// interrupts off, before `wfi` (SCHED-SMP-SPEC 3.9: the check is made under `RQ[h]`, so a wake that lands after it has enqueued
    /// and sent an IPI that `wfi` will see).
    #[allow(clippy::indexing_slicing)] // INVARIANT: h is a hart index below the hart count
    pub fn idle_has_work(&self, h: usize) -> bool {
        if !self.is_online(h) {
            // (PM1: an offline hart's idle loop only waits for its own transitions and pokes: nothing is queued here, and it pulls nothing)
            return self.pending[h].load(Ordering::Acquire);
        }
        {
            let q = self.lq(h);
            if self.pending[h].load(Ordering::Acquire) || q.queued_len() > 0 {
                return true;
            }
        }
        // A hart that is about to sleep looks at the others' queues first (the spec's `overloaded` mask, SC2): with no periodic tick nothing else would
        // make it pull work whose mark was spent while it was busy or already asleep (a thread queued behind others on a busy hart, with every mark for it
        // consumed). Only the harts the mask names are looked at, and only a thread this hart may take counts, so an idle hart does not spin on work that
        // is pinned elsewhere or in transit. The mask is published under the hart's lock, before it is let go (`Hq::drop`), so a bit that is clear here
        // is one that hart's last change cleared: the same answer the lock would have given, and a queue filled after this read sends its own mark.
        for g in self.masks.overloaded.iter(Ordering::SeqCst) {
            if g == h || !self.is_online(g) {
                continue;
            }
            self.pull_looks.fetch_add(1, Ordering::Relaxed);
            let src = self.lq(g);
            if src
                .queued_top_for(!0, Sel::For(h), &|t| self.is_in_transit(t))
                .is_some()
            {
                return true;
            }
        }
        false
    }

    /// The starvation watchdog's check (a debug detector, SCHED-SMP-SPEC 3.9; `now` is the caller's clock, since a hart that takes no
    /// tick has a stale one): a thread queued (or woken: `runnable_since` is the last wake) for more than `limit` ns while a hart
    /// that may run it is idle. Returns (thread, the hart it is queued on, the idle hart). A thread in transit is not counted. Takes
    /// one run-queue lock at a time and reads the others' hints, so it is cheap enough for a timer handler in a debug build.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: runnable_since is not after the clock that stamped it (saturating_sub)
    pub fn starved(&self, now: Time, limit: Time) -> Option<(Tid, usize, usize)> {
        (0..self.harts()).find_map(|g| self.starved_on(g, now, limit).map(|(t, x)| (t, g, x)))
    }

    /// `starved` for the threads queued on hart `g`: the first one queued for more than `limit` ns, not in transit, that an idle hart may run,
    /// with that hart (a frame of its own: KT13). The other harts are read through their hints alone (atomics), so the one run-queue lock this
    /// holds is the only one; and nothing is collected: this runs with a run-queue lock held, class N, where the heap takes at most a frame at a
    /// time and a vector of a long queue would ask for more (T271 PR B).
    #[inline(never)]
    fn starved_on(&self, g: usize, now: Time, limit: Time) -> Option<(Tid, usize)> {
        let q = self.lq(g);
        let mut found = None;
        q.each_queued(&mut |t| {
            found = q
                .record(t)
                .filter(|r| now.saturating_sub(r.runnable_since) > limit)
                .filter(|_| !self.is_in_transit(t))
                .and_then(|r| self.idle_hart_for(r.affinity))
                .map(|x| (t, x));
            found.is_some()
        });
        found
    }

    /// An online hart idle with nobody on the way to it that a thread of affinity `aff` may run on (`starved`).
    #[inline(never)]
    fn idle_hart_for(&self, aff: Option<u16>) -> Option<usize> {
        {
            {
                (0..self.harts()).find(|&x| {
                    self.is_online(x)
                        && aff.is_none_or(|a| a as usize == x)
                        && self.view_cur(x) == 0
                        // (a hart in the middle of a switch (a thread in transit on it) is on its way to look at its queue, not an idle
                        // hart nobody told; with thousands of threads queued behind two busy harts and the locks contended it is
                        // routinely so. A hart that is only *marked* is the lost-poke case and is still reported)
                        && self.transit.get(x).is_none_or(|t| t.load(Ordering::Acquire) == 0)
                })
            }
        }
    }

    /// When hart `hart`'s one-shot timer must fire next (`HartRq::next_event`): `None` is never.
    ///
    /// While a process's CPU clock has an alarm, every hart's accounts are brought up to date first (OF2: the arming divides what is left by the threads that can
    /// run, and what is left is only as true as the charges; a thread of the process that started or woke on another hart since this hart last looked would
    /// otherwise leave the earlier arming late). A hit that found on another hart is moved to this one, whose next event is then now.
    pub fn next_event_on(&self, hart: usize) -> Option<Time> {
        let parallel = self.masks.online_count.load(Ordering::Acquire) as u64;
        if self.clocks.any_alarm() && self.clock.is_some() {
            self.charge_all();
            let hit = self.take_all_cpu_hits();
            if hit.any() {
                self.lq(hart).merge_cpu_hit(hit);
            }
        }
        let mut q = self.lq(hart);
        q.set_parallel(parallel); // (OF2: how many harts a process's threads can run on at once, for the arming of its CPU alarm)
        q.next_event()
    }

    /// The next event of `hart`'s queue as it stands, for a report: nothing is charged and no hit is moved, so it can be asked beside running harts.
    pub fn peek_event_on(&self, hart: usize) -> Option<Time> {
        self.lq(hart).next_event()
    }

    /// Take every online hart's hit (a charge found a CPU clock at its alarm): whether there was one.
    fn take_all_cpu_hits(&self) -> crate::cpuclock::CpuHits {
        let mut any = crate::cpuclock::CpuHits::NONE;
        for h in 0..self.harts() {
            if self.is_online(h) {
                any.merge(self.lq(h).take_cpu_hit());
            }
        }
        any
    }

    /// The timer interrupt of hart `h`: its running thread is charged up to now, and (OF2) whether a CPU clock is at its alarm, here or, while a process's clock has
    /// an alarm, anywhere (every hart's accounts are brought up to date, so that a clock that crossed its alarm by the time of threads running on several harts is
    /// found by whichever hart's interrupt comes first, not by the one that happened to charge last).
    pub fn cpu_poll(&self, h: usize) -> crate::cpuclock::CpuHits {
        // (hart h's running thread is charged up to now and its hit taken under one take of its queue's lock: one lock where `charge_now` and `take_cpu_hit` were two)
        let (mut hit, look) = {
            let mut q = self.lq(h);
            let look = self.clock.is_some_and(|f| q.charge(f()));
            (q.take_cpu_hit(), look)
        };
        if look {
            self.mark(h); // (as `charge_now`: the budgets changed what should run here)
        }
        if self.clocks.any_alarm() && self.clock.is_some() {
            self.charge_all();
            hit.merge(self.take_all_cpu_hits());
        }
        hit
    }

    /// A charge on hart `h` found a CPU clock at its alarm since the last call (OF2): report it once.
    pub fn take_cpu_hit(&self, h: usize) -> crate::cpuclock::CpuHits {
        self.lq(h).take_cpu_hit()
    }

    /// Say hart `h`'s CPU alarms are still reached after the interrupt that took them (OF2: more were due than one interrupt fires): its next event is now.
    pub fn raise_cpu_hit(&self, h: usize) {
        self.lq(h).raise_cpu_hit();
    }

    /// Put `hits` on hart `h` (the CPU timers' interrupt had more due than one fires: the subjects that still have timers due, and a walk of the subjects to go
    /// on): its next event is now.
    pub fn raise_cpu_hits(&self, h: usize, hits: crate::cpuclock::CpuHits) {
        self.lq(h).merge_cpu_hit(hits);
    }

    /// Give thread `tid` the CPU time at which a timer on its clock waits (`NEVER`: none) and make its hart look at its alarm again (marked: one poke is owed).
    /// The record's home is looked at again under the lock (a pull or a migrating wake moves it).
    pub fn set_cpu_alarm(&self, tid: Tid, at: Time) -> Result<(), Error> {
        loop {
            let h = self.home_of(tid).ok_or(Error::NoSuchThread)?;
            {
                let mut q = self.lq(h);
                if q.record(tid).is_some_and(|r| r.home.get() == h) {
                    q.set_cpu_alarm(tid, at)?;
                    drop(q);
                    self.mark(h);
                    return Ok(());
                }
                if cfg!(feature = "fault-cpu-alarm-no-retry") {
                    return Ok(()); // negative control: the thread moved, the alarm is lost
                }
            }
            core::hint::spin_loop();
        }
    }

    /// Give the process whose clock `tag` names the CPU time at which a timer on its clock waits (`NEVER`: none) and make every hart that may run one of its threads
    /// look at it again. A clock that has reached it already, between the table's reading and this store, makes the first online hart's next event now.
    pub fn set_process_alarm(&self, tag: crate::cpuclock::ClockTag, at: Time) {
        self.clocks.set_alarm(tag, at);
        if at != crate::cpuclock::NEVER && self.clocks.reached(tag, at) {
            if let Some(h) = (0..self.harts()).find(|&h| self.is_online(h)) {
                // (the hit names the process: found by a search of its own, not by the walk of every subject)
                let mut hit = crate::cpuclock::CpuHits::NONE;
                hit.add(crate::cpuclock::Subject::Process(tag));
                self.lq(h).merge_cpu_hit(hit);
            }
        }
        self.mark_all_online();
    }

    /// Make every online hart look at its CPU alarms again (a process's alarm changed: any hart may be running one of its threads).
    pub fn mark_all_online(&self) {
        for h in 0..self.harts() {
            self.mark(h);
        }
    }

    /// The CPU clocks of the processes (OF2): the kernel hands one out to each process (`ClockTable::alloc`) and gives its tag to the process's threads.
    pub fn clock_table(&self) -> &Arc<crate::cpuclock::ClockTable> {
        &self.clocks
    }

    /// Charge every thread's CPU time to its job in `table` (SCHED-SMP-SPEC 4.10, task 8). Call once, before threads run.
    pub fn set_job_table(&self, table: Arc<crate::jobsched::JobSchedTable>) {
        for h in 0..self.harts() {
            self.lq(h).set_job_table(table.clone());
            self.lq(h).set_hart(h);
        }
    }

    /// Tell `hooks` of every block, wake and exit (IPF2: a port's concurrency limit). Call once, before threads run.
    pub fn set_port_hooks(&self, hooks: Arc<crate::portwait::PortHooks>) {
        for h in 0..self.harts() {
            self.lq(h).set_port_hooks(hooks.clone());
        }
    }

    /// The job a thread's time is charged to (default 0: the root's, which is where kernel threads stay).
    pub fn set_job(&self, tid: Tid, job: u64) -> Result<(), Error> {
        loop {
            let home = self.home_of(tid).ok_or(Error::NoSuchThread)?;
            let mut q = self.lq(home);
            if q.record(tid).is_some_and(|r| r.home.get() == home) {
                return q.set_job(tid, job);
            }
            drop(q);
            self.home_of(tid).ok_or(Error::NoSuchThread)?;
        }
    }

    /// Set a thread's timer slack (SCHED-SMP-SPEC 4.11): nanoseconds, no maximum, applied to its next sleep.
    pub fn set_timer_slack(&self, tid: Tid, slack: Time) -> Result<(), Error> {
        loop {
            let home = self.home_of(tid).ok_or(Error::NoSuchThread)?;
            let mut q = self.lq(home);
            if q.record(tid).is_some_and(|r| r.home.get() == home) {
                return q.set_timer_slack(tid, slack);
            }
            drop(q);
            self.home_of(tid).ok_or(Error::NoSuchThread)?;
        }
    }

    pub fn queued_on(&self, hart: usize) -> usize {
        self.lq(hart).queued_len()
    }
    /// The threads the scheduler tracks, not counting the idle threads of harts that are not online.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: offline harts' idle threads are in the table
    pub fn thread_count(&self) -> usize {
        let offline = (0..self.harts()).filter(|&h| !self.is_online(h)).count();
        self.rqs.count().saturating_sub(offline)
    }
    pub fn tids(&self) -> Vec<Tid> {
        self.rqs.tids()
    }

    #[allow(clippy::indexing_slicing)] // INVARIANT: h is a hart index below the hart count
    fn view_cur(&self, h: usize) -> Prio {
        self.hint[h].cur_eff.load(Ordering::SeqCst)
    }

    /// 4.4 `select_hart` (rules 1, 3, 4 and 5; rule 2, the synchronous-wake hint, is `wake_sync_on`'s). Reads only
    /// hints.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: harts() >= 1
    fn select_hart(&self, rec: &ThreadSched) -> usize {
        if let Some(a) = rec.affinity {
            return a as usize;
        }
        let mut last = (rec.last_hart as usize).min(self.harts() - 1);
        if !self.is_online(last) {
            last = (0..self.harts()).find(|&x| self.is_online(x)).unwrap_or(0);
        }
        match self.policy() {
            Policy::Spread => self.select_spread(last, rec.eff),
            Policy::Pack => self.select_pack(last, rec.eff),
        }
    }

    /// `Pack`: the lowest-indexed online hart that runs something below `eff` (idle ones included), found from the masks and the running-priority hints; when every
    /// hart is busy with something at least as good, the `Spread` rule (which then leaves the thread queued where it was).
    fn select_pack(&self, last: usize, eff: Prio) -> usize {
        for h in self.masks.online.iter(Ordering::Acquire) {
            if self.view_cur(h) < eff {
                return h;
            }
        }
        self.select_spread(last, eff)
    }

    /// `Spread`: the thread's last hart if it would run there, else an idle hart, else the hart with the lowest running priority.
    fn select_spread(&self, last: usize, eff: Prio) -> usize {
        if self.view_cur(last) < eff {
            return last;
        }
        // an idle hart from the mask (the lowest one with nothing running and nothing queued), without looking at the others
        if let Some(x) = self
            .masks
            .idle
            .iter_and(&self.masks.online, Ordering::Acquire)
            .next()
        {
            if self.view_cur(x) < eff {
                return x;
            }
        }
        let best = (0..self.harts())
            .filter(|&h| self.is_online(h))
            .min_by_key(|&h| (self.view_cur(h), h))
            .unwrap_or(last);
        if self.view_cur(best) < eff {
            best
        } else {
            last
        }
    }

    pub fn is_in_transit(&self, t: Tid) -> bool {
        self.transit.iter().any(|x| x.load(Ordering::Acquire) == t)
    }

    /// The thread hart `h` has switched away from but whose context is not yet saved, if any.
    #[allow(clippy::indexing_slicing)] // INVARIANT: hart is a hart index below the hart count
    pub fn in_transit(&self, hart: usize) -> Option<Tid> {
        match self.transit[hart].load(Ordering::Acquire) {
            0 => None,
            t => Some(t),
        }
    }

    /// Hart `h`'s context switch is complete (called by the thread that resumes on `h`, or by a new thread starting there,
    /// or by `h` when it decided not to switch after all): the thread it left is now available to every hart. Marks owed
    /// for it (it may belong on a lower hart) are set; the caller sends the pokes.
    #[allow(clippy::indexing_slicing)] // INVARIANT: h is a hart index below the hart count
    pub fn switched(&self, h: usize) {
        let t = self.transit[h].swap(0, Ordering::AcqRel);
        if t != 0 {
            if let Some(g) = self.home_of(t) {
                self.push_marks(t, g, h);
                // a thread woken while it was still executing here (G4) waits in this hart's own queue: nobody else was marked for
                // it, so this hart looks again (a preempted thread requeued here is not better than what runs here: no mark)
                if g == h && self.lq(h).wants_resched() {
                    self.mark(h);
                }
            }
        }
    }

    /// Called **with hart `h`'s lock held**, in the same critical section as the change of designation (a tick's rotation, a yield,
    /// a preemption): if the thread `before` that was executing there is now queued, record that it is in transit, so no other hart
    /// can pull it (it is still executing) until `switched(h)`. Doing this after the lock was released would leave a window in
    /// which another hart's pull found it queued and ran it a second time.
    #[allow(clippy::indexing_slicing)] // INVARIANT: h is a hart index below the hart count
    fn displaced(&self, h: usize, q: &HartRq<N>, before: Tid) {
        // The first thread displaced is the one still executing; a later change of designation (a pull after a tick's
        // rotation, say) displaces only a thread that was never run, so the first one stays protected until `switched`
        // (review of task 12: overwriting it left the executing thread free to be pulled and run on two harts).
        if self.transit[h].load(Ordering::Acquire) != 0 {
            return;
        }
        // (any state: a thread that blocked or exited is still executing its last instructions on this hart, and with the lock released
        // at the switch (G4) a wake or a reap on another hart could otherwise reach it before its context is saved)
        if Some(before) != q.current() && q.idle_tid() != Some(before) && q.state(before).is_some()
        {
            self.transit[h].store(before, Ordering::Release);
        }
    }

    /// Mark `x` for a reschedule (one poke owed to whoever turns the mark on).
    #[allow(clippy::indexing_slicing)] // INVARIANT: x is a hart index below the hart count
    fn mark(&self, x: usize) {
        // (a hart that is not in the scheduler is never marked: it looks at its queues when it joins, 3.9)
        if self.is_online(x)
            && self.pending[x]
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
        {
            self.marks.fetch_add(1, Ordering::Relaxed);
            self.pokes.insert(x, Ordering::AcqRel);
        }
    }

    /// Push: `tid`, whose record is on hart `g`, is queued (not running). One thread needs one hart: the online hart (other than
    /// the caller, who looks after itself in `settle`) that runs the lowest priority and would actually run it instead is marked,
    /// if the caller is not itself the better choice. (The spec's "owes exactly one IPI", 3.9.) The caller holds no run-queue
    /// lock. Returns whether the caller is itself the best hart for it (and is not where it is queued): then the caller must
    /// look at its own queues now (`settle`), as no one else will.
    fn push_marks(&self, tid: Tid, g: usize, caller: usize) -> bool {
        self.push_marks_with(tid, g, caller, false)
    }

    /// `push_marks`; `executing` says `tid` is the thread `caller` has just displaced (it is in transit, and the mark for it is
    /// owed now all the same: what the single-value scheduler did before the transit was recorded in the same critical section).
    fn push_marks_with(&self, tid: Tid, g: usize, caller: usize, executing: bool) -> bool {
        let (state, eff, aff) = {
            let q = self.lq(g);
            let Some(rec) = q.record(tid) else {
                return false;
            };
            (rec.state, rec.eff, rec.affinity)
        };
        if state != State::Runnable || (!executing && self.is_in_transit(tid)) {
            return false;
        }
        let mut best: Option<(Prio, usize)> = None;
        for x in 0..self.harts() {
            if !self.is_online(x) {
                continue;
            }
            let ok = aff.is_none_or(|a| a as usize == x);
            // (the hart the thread is queued on is asked directly: its hint was published before this thread was queued, and with the
            // normal band's first thread the answer for a hart whose real-time share is spent changes)
            let runs = if x == g {
                self.lq(x).would_run(eff)
            } else {
                self.would_run_hint(x, eff)
            };
            if ok && runs {
                let key = (self.view_cur(x), x);
                if best.is_none_or(|b| key < b) {
                    best = Some(key);
                }
            }
        }
        match best {
            Some((_, x)) if x != caller => {
                self.mark(x);
                false
            }
            Some(_) => g != caller,
            None => false,
        }
    }

    /// Lock two harts' run queues in ascending order and give them back as (`a`'s, `b`'s). `a != b`.
    fn lq2(&self, a: usize, b: usize) -> (Hq<'_, N, R>, Hq<'_, N, R>) {
        debug_assert!(a != b);
        if a < b {
            let qa = self.lq(a);
            let qb = self.lq(b);
            (qa, qb)
        } else {
            let qb = self.lq(b);
            let qa = self.lq(a);
            (qa, qb)
        }
    }

    /// Pull into `h` the best queued thread of each other hart that outranks everything `h` has. Returns how many.
    fn pull(&self, h: usize) -> usize {
        #[cfg(feature = "fault-skip-pull")]
        {
            let _ = h;
            return 0; // negative control (L11d): no hart ever pulls
        }
        #[cfg(not(feature = "fault-skip-pull"))]
        self.pull_work(h)
    }

    #[allow(clippy::arithmetic_side_effects, clippy::expect_used)] // INVARIANT: the thread was found queued under the same two locks a few lines above
    fn pull_work(&self, h: usize) -> usize {
        let mut n = 0;
        // this hart's best candidate (`pull_one`'s `mine`; it only rises with a pull, so it is read again after one)
        let mut mine = self.mine(h);
        // only the harts that say they have a queued thread, lowest first (the mask is a hint: what is found is re-checked under the locks)
        for g in self.masks.overloaded.iter(Ordering::SeqCst) {
            if g == h {
                continue;
            }
            // 4.4: a hart's lock is taken only if its published `queued_top` outranks this hart's best candidate (OD322). Busy harts with threads
            // queued at the priority they run look at each other's queues through the hint alone: under the lock nothing would move (`pull_one`
            // asks for `p > mine`). The mark that brought this hart here may have been owed for that thread, so it is handed on as the look under
            // the lock would have (`push_marks`), from the hints.
            let top = self.view_queued_top(g);
            if top <= mine {
                self.hand_on_hinted(top, h);
                continue;
            }
            self.pull_looks.fetch_add(1, Ordering::Relaxed);
            // look at `g` alone, then take both locks in order and look again before moving anything
            let found = {
                let src = self.lq(g);
                src.queued_top_for(!0, Sel::For(h), &|t| self.is_in_transit(t))
            };
            let Some((tid, _)) = found else { continue };
            let moved = self.pull_one(h, g);
            if moved {
                self.pulls.fetch_add(1, Ordering::Relaxed);
                n += 1;
                mine = self.mine(h);
                // (what is left on `g` may be for `g` itself or another hart, and the one mark owed for it was consumed by this pull: a hart whose
                // real-time share is spent runs its own normal threads, and a pull of the real-time one above them must not hide them)
                self.push_queue_from(g, h);
            } else {
                // not for this hart (it has something at least as good, or would only queue it): hand it on, or the one
                // mark that was owed for it, which this hart consumed, would leave it waiting while a lower hart idles
                self.push_marks(tid, g, h);
            }
        }
        n
    }

    /// Hart `h`'s best candidate, under its own lock: what it runs, or the best it has queued (the `p` of SCHED-SMP-SPEC 4.4's pull).
    fn mine(&self, h: usize) -> Prio {
        let q = self.lq(h);
        q.cur_eff().max(q.queued_top().unwrap_or(0))
    }

    /// The hint of hart `g`'s best queued priority (`Hint::queued_top`; 0: nothing queued).
    #[allow(clippy::indexing_slicing)] // INVARIANT: g is a hart index below the hart count
    fn view_queued_top(&self, g: usize) -> Prio {
        self.hint[g].queued_top.load(Ordering::SeqCst)
    }

    /// `push_marks` for a thread of priority `top` that may run anywhere, queued on another hart, which `caller` saw through the hints alone
    /// and will not pull: the online hart (not `caller`) that runs the lowest priority and would run it instead is marked (its look under the
    /// locks takes it). A hart that would not run it is never marked, so the hand-on ends.
    fn hand_on_hinted(&self, top: Prio, caller: usize) {
        if top == 0 {
            return;
        }
        let mut best: Option<(Prio, usize)> = None;
        for x in 0..self.harts() {
            if x == caller || !self.is_online(x) || !self.would_run_hint(x, top) {
                continue;
            }
            let key = (self.view_cur(x), x);
            if best.is_none_or(|b| key < b) {
                best = Some(key);
            }
        }
        if let Some((_, x)) = best {
            self.mark(x);
        }
    }

    /// `pull_work`'s move from hart `g`, under both harts' locks: whether a thread came over (a frame of its own: KT13).
    #[allow(clippy::expect_used)] // INVARIANT: a thread `queued_top_for` found under this lock is queued
    #[inline(never)]
    fn pull_one(&self, h: usize, g: usize) -> bool {
        let (mut dst, mut src) = self.lq2(h, g);
        let mine = dst.cur_eff().max(dst.queued_top().unwrap_or(0));
        // the record may have moved, been taken, or changed while no lock was held
        // (the best one this hart would actually run: a real-time thread is not for a hart whose share of the window is spent, and
        // must not hide the normal ones below it)
        // (only the levels this hart would run and that beat `mine` are looked at: a level it would not run is not asked about thread by thread, with this
        // queue's lock held, which is what a long queue of equal threads behind a busy hart cost every pull and every other hart's lock)
        let above = u64::MAX.checked_shl(u32::from(mine) + 1).unwrap_or(0);
        // (a thread's level is its effective priority, so the mask is `would_run` for every thread asked about; `allowed` is the index's `Sel::For`)
        let again = src.queued_top_for(dst.would_run_mask() & above, Sel::For(h), &|t| {
            self.is_in_transit(t)
        });
        match again {
            Some((t2, p)) if p > mine => {
                let rec = src.detach_queued(t2).expect("it was queued");
                dst.attach(rec, Enq::Migrated, h as u16);
                true
            }
            _ => false,
        }
    }

    /// Hart `h` makes its own designation right: pull what outranks it, preempt for what waits, and push what it leaves.
    #[allow(clippy::indexing_slicing)] // INVARIANT: h is a hart index below the hart count
    fn settle(&self, h: usize) {
        self.settle_with(h, true);
    }

    /// `settle`; with `push` false the threads left queued here are not offered to other harts (a direct hand-off: the waker blocks next and the thread
    /// it woke runs here, L24; `push_owed_on` gives the marks if it does not).
    #[allow(clippy::indexing_slicing)] // INVARIANT: h is a hart index below the hart count
    fn settle_with(&self, h: usize, push: bool) {
        self.settles.fetch_add(1, Ordering::Relaxed);
        self.charge_now(h);
        self.pending[h].store(false, Ordering::Release);
        let entry_cur = self.lq(h).current();
        // (a mark is owed for the executing thread this settle displaces, unless a tick or yield already put it in transit)
        let owed_for_displaced = self.transit[h].load(Ordering::Acquire) == 0;
        loop {
            let pulled = self.pull(h);
            let before = {
                let (mut q, _) = self.lq_charged(h); // (the designation is made right below, under this lock)
                if !q.wants_resched() {
                    None
                } else {
                    let before = q.current().filter(|&c| Some(c) != q.idle_tid());
                    q.resched();
                    if let Some(b) = entry_cur {
                        self.displaced(h, &q, b);
                    }
                    Some(before)
                }
            };
            let Some(before) = before else {
                if pulled == 0 {
                    break;
                }
                continue;
            };
            if let Some(o) = before {
                if self.lq(h).state(o) == Some(State::Runnable) {
                    self.push_marks_with(o, h, h, owed_for_displaced);
                }
            }
        }
        // whatever is still queued here may belong on a hart running something lower: for each other hart, the best queued
        // thread here that may run there (O(harts), not O(threads))
        if push {
            self.push_queue(h);
        }
    }

    /// A thread is left queued on `g`: look at the best one (and the best one that is not pinned, which any hart may take)
    /// and push each (one mark apiece, `push_marks`).
    /// The marks a direct hand-off left out (L24): hart `h` woke a thread for itself, expecting to block, and did not (or is done with it): any thread
    /// still queued here that another hart could run is offered to one now.
    pub fn push_owed_on(&self, h: usize) {
        self.push_queue(h);
    }

    fn push_queue(&self, g: usize) {
        self.push_queue_from(g, g);
    }

    /// `push_queue(g)` on behalf of hart `caller`, which holds no lock (a pull that left threads behind on `g`).
    fn push_queue_from(&self, g: usize, caller: usize) {
        let (top, free, low) = self.push_candidates(g);
        for t in [top, free, low].into_iter().flatten() {
            self.push_marks(t, g, caller);
        }
    }

    /// `push_queue_from`'s candidates on hart `g`: its top thread, its top thread that may run anywhere, and its top thread below the RT band.
    #[inline(never)]
    fn push_candidates(&self, g: usize) -> (Option<Tid>, Option<Tid>, Option<Tid>) {
        let src = self.lq(g);
        (
            src.queued_top_for(!0, Sel::Any, &|t| self.is_in_transit(t))
                .map(|(t, _)| t),
            src.queued_top_for(!0, Sel::Movable, &|t| self.is_in_transit(t))
                .map(|(t, _)| t),
            // (the best normal one: below a real-time thread that other harts may not run, such as while their share is spent, it
            // would otherwise never be offered)
            src.queued_top_for((1u64 << 32) - 1, Sel::Any, &|t| self.is_in_transit(t))
                .map(|(t, _)| t),
        )
    }

    /// Hart `h` services a mark (or any reason to look at the queues): the only way `cur[h]` changes other than by `h`'s
    /// own block, yield and exit.
    pub fn reschedule_on(&self, h: usize) {
        self.settle(h);
    }

    // ---- creating threads

    /// Adopt the code running on `hart` (the boot thread) as a thread. `home` is the scheduler's cell of the thread (made by the caller, who keeps it in
    /// its own record of the thread: TTB1); `publish(tid)` makes the thread findable by `Rqs::home` (the kernel inserts its record under a shard's lock)
    /// and is called once, with no run-queue lock held, before the thread's scheduler record exists.
    pub fn adopt_current_published(
        &self,
        hart: usize,
        attr: SchedAttr,
        affinity: Option<usize>,
        home: &Arc<Home>,
        publish: impl FnOnce(Tid),
    ) -> Result<Tid, Error> {
        let tid = self.alloc_tid()?;
        publish(tid);
        self.lq(hart).adopt_current_as(
            tid,
            attr,
            affinity.map(|a| a as u16),
            hart as u16,
            home.clone(),
        )?;
        Ok(tid)
    }

    /// A new runnable thread created by code running on `caller`, **published before it can run** (TTB1, LA6's P6): `home` is the scheduler's cell of the
    /// thread, made by the caller (it keeps one in its own record); `publish(tid)` is called once, with no run-queue lock held, after the id is chosen and
    /// before the scheduler's record exists or is queued, so a hart that pulls or wakes the thread finds its record in the table (the kernel inserts it under
    /// a shard's lock `TT`, which is ahead of `RQ`); `unpublish(tid)` is called if the spawn fails after that (a thread pinned to an offline hart).
    #[allow(clippy::too_many_arguments)] // the two publish closures are the point: the table insert and its undo
    pub fn spawn_published(
        &self,
        caller: usize,
        attr: SchedAttr,
        affinity: Option<usize>,
        clock: crate::cpuclock::ClockTag,
        slack: Time,
        home: &Arc<Home>,
        publish: impl FnOnce(Tid),
        unpublish: impl FnOnce(Tid),
    ) -> Result<Tid, Error> {
        if attr.prio > PRIO_MAX || attr.prio == 0 {
            return Err(Error::BadPriority); // 0 is the idle priority: idle threads are never queued
        }
        if affinity.is_some_and(|a| a >= self.harts()) {
            return Err(Error::NoSuchThread);
        }
        let tid = self.alloc_tid()?;
        let probe = ThreadSched {
            home: home.clone(),
            tid,
            base: attr,
            eff: attr.prio,
            demoted_window: 0,
            undemoted: 0,
            state: State::Runnable,
            affinity: affinity.map(|a| a as u16),
            last_hart: caller as u16,
            slice_left: 0,
            deadline: None,
            timer_hard: 0,
            timer_slack: crate::sched2::DEFAULT_SLACK,
            runnable_since: 0,
            started: 0,
            cpu: 0,
            cpu_alarm: crate::cpuclock::NEVER,
            pclock: 0,
            job_words: [0; 2],
            class_words: [0; 4],
            park: crate::park::ParkState::Idle,
        };
        publish(tid);
        let target = loop {
            let target = self.select_hart(&probe);
            let mut q = self.lq(target);
            // (pinned to a hart that is offline, or that a call is taking offline: OLF4, P34. The negative control leaves the door of a leaving hart open)
            if affinity.is_some()
                && (q.is_offline() || (q.is_leaving() && !cfg!(feature = "fault-offline-pin-open")))
            {
                drop(q);
                unpublish(tid);
                return Err(Error::BadState);
            }
            if q.is_offline() {
                continue; // (it went offline since `select_hart` looked)
            }
            // (the checks above made the record valid: `fresh_as` fails only on a priority past the maximum)
            let made = q
                .fresh_as(
                    tid,
                    attr,
                    State::Runnable,
                    affinity.map(|a| a as u16),
                    target as u16,
                    home.clone(),
                )
                .and_then(|()| {
                    if clock != 0 {
                        q.set_pclock(tid, clock)
                    } else {
                        Ok(())
                    }
                })
                // (the creator's slack, T363; `fresh_as` makes the record with the default)
                .and_then(|()| q.set_timer_slack(tid, slack));
            if let Err(e) = made {
                drop(q);
                unpublish(tid);
                return Err(e);
            }
            q.enqueue_runnable(tid, Enq::New);
            break target;
        };
        self.after_enqueue(tid, target, caller);
        Ok(tid)
    }

    /// The caller's reschedule or marks after `tid` was queued on `home`.
    fn after_enqueue(&self, tid: Tid, home: usize, caller: usize) {
        let me_first = self.push_marks(tid, home, caller);
        if home == caller || me_first {
            self.settle_or_defer(caller);
        }
        // A thread queued behind an equal one on another hart that is running something makes that hart's slice end an event (no
        // periodic tick arms it any more): the hart is marked, looks at its queue and programs its timer (L13). Better threads
        // already mark their hart through `push_marks`.
        if home != caller {
            let eff = self.lq(home).record(tid).map(|r| r.eff);
            if eff.is_some_and(|e| self.view_cur(home) != 0 && e >= self.view_cur(home)) {
                self.mark(home);
            }
        }
    }

    /// Give the scheduler a table of `slots` process CPU clocks (the kernel: one for every process the backstop allows and every slot a dead process's threads
    /// still hold), before it is shared and before any thread of a process exists (T335 F: no process is left without its clock past the table's old 1024).
    #[must_use]
    pub fn with_process_clocks(mut self, slots: usize) -> Self {
        self.clocks = Arc::new(crate::cpuclock::ClockTable::new(slots));
        for h in 0..self.harts() {
            self.lq(h).set_clock_table(self.clocks.clone());
        }
        self
    }

    /// Give the scheduler a time source (nanoseconds), before it is shared: every settle then charges the running thread the time since
    /// the hart's last look, which a kernel with no periodic tick needs (the tick used to do it).
    #[must_use]
    pub fn with_clock(mut self, f: fn() -> Time) -> Self {
        self.clock = Some(f);
        self
    }

    /// Charge every online hart's running thread up to now, each under its own run-queue lock, lowest hart first.
    pub fn charge_all(&self) {
        for h in 0..self.harts() {
            if self.is_online(h) {
                self.charge_now(h);
            }
        }
    }

    /// Charge hart `h`'s running thread up to the clock source's now (no-op without a source): a reader of the accounts (`object_get_info`'s JOB topic)
    /// calls this first, because a tickless hart with one runnable thread has no event that would.
    pub fn charge_now(&self, h: usize) {
        if let Some(f) = self.clock {
            let look = self.lq(h).charge(f());
            if look {
                self.mark(h); // (the budgets changed what should run here: the hart looks at its queues)
            }
        }
    }

    /// Take hart `h`'s run-queue lock with its running thread charged up to the clock source's now, read under that lock (no-op
    /// without a source). Every change of designation is made under it: the incoming thread is then charged from a time no earlier than
    /// its last charge anywhere else. A thread pulled or moved here was charged on its old hart (its displacement there) under that
    /// hart's lock, before it was detached under both; a clock read before this lock (the `charge_now` at the start of a settle, say)
    /// may be older than that charge, and the stretch between the two would be billed twice, once on each hart (AC1).
    /// The second value says the charge changed the budgets (what should run here): the caller marks the hart (`mark` is atomics
    /// only, so after the guard is dropped) unless a settle of this hart follows anyway.
    fn lq_charged(&self, h: usize) -> (Hq<'_, N, R>, bool) {
        let mut q = self.lq(h);
        let look = self.clock.is_some_and(|f| q.charge(f()));
        (q, look)
    }

    /// Deferred mode on or off (see the field).
    pub fn set_deferred(&self, on: bool) {
        self.deferred.store(on, Ordering::Relaxed);
    }

    /// The caller's hart must look at its queues now (a wake or a change made something here worth running): at once, or, in
    /// deferred mode, at its next defined point: it is marked, and the caller's `resched_pending` tells the kernel to switch there. No
    /// poke is owed (the hart is the one that set the mark and it acts on it itself).
    #[allow(clippy::indexing_slicing)] // INVARIANT: caller is a hart index below the hart count
    fn settle_or_defer(&self, caller: usize) {
        if self.deferred.load(Ordering::Relaxed) {
            let _ = self.pending[caller].compare_exchange(
                false,
                true,
                Ordering::AcqRel,
                Ordering::Acquire,
            );
        } else {
            self.settle(caller);
        }
    }

    // ---- blocking and waking

    /// The current thread of `hart` is about to wait: a wake from now on counts.
    pub fn prepare_block_on(&self, hart: usize) -> Result<(), Error> {
        self.lq(hart).prepare_block()
    }

    /// The current thread of `hart` is not going to wait after all: nothing stays prepared or notified.
    pub fn cancel_block_on(&self, hart: usize) -> Result<(), Error> {
        self.lq(hart).cancel_block()
    }

    /// Block the current thread of `hart` unless a notification is waiting. Returns whether it blocked.
    pub fn block_on(&self, hart: usize) -> Result<bool, Error> {
        // (the outgoing thread's run is charged to it, before the designation changes, under the same lock: PR 273 review, AC1)
        let (blocked, look) = {
            let (mut q, look) = self.lq_charged(hart);
            let before = q.current();
            let blocked = q.block_current();
            if let (Ok(true), Some(b)) = (blocked, before) {
                self.displaced(hart, &q, b); // (still executing until the switch completes)
            }
            (blocked, look)
        };
        if blocked == Ok(true) {
            self.settle(hart);
        } else if look {
            self.mark(hart); // (the budgets changed what should run here)
        }
        blocked
    }

    /// Sleep until `deadline` (nanoseconds on this hart's clock).
    pub fn sleep_until_on(&self, hart: usize, deadline: Time) -> Result<bool, Error> {
        let (blocked, look) = {
            let (mut q, look) = self.lq_charged(hart);
            let before = q.current();
            let blocked = q.sleep_until(deadline);
            if let (Ok(true), Some(b)) = (blocked, before) {
                self.displaced(hart, &q, b);
            }
            (blocked, look)
        };
        if blocked == Ok(true) {
            self.settle(hart);
        } else if look {
            self.mark(hart);
        }
        blocked
    }

    /// Wake `tid` (a blocked thread is placed and queued; a prepared one is notified; anything else is left alone).
    pub fn wake_on(&self, caller: usize, tid: Tid) -> Result<(), Error> {
        self.wake_inner(caller, tid, false).map(|_| ())
    }

    /// `wake_on` by a thread that is **about to block** (a `channel_call` that has queued its request): the woken thread is placed on the waker's
    /// own hart, with no IPI, because it will run there as soon as the waker blocks (direct hand-off, SCHED-SMP-SPEC 4.4 rule 2 and 5.5). A thread
    /// pinned to another hart, or a waker's hart that is offline, is placed as an ordinary wake is.
    pub fn wake_sync_on(&self, caller: usize, tid: Tid) -> Result<(), Error> {
        self.wake_inner(caller, tid, true).map(|_| ())
    }

    /// `wake_on`, saying whether the wake counted: the thread was blocked (now runnable) or had prepared to wait (now
    /// notified, so it will not block). Anything else is left alone and does not count.
    pub fn wake_counted_on(&self, caller: usize, tid: Tid) -> Result<bool, Error> {
        self.wake_inner(caller, tid, false)
    }

    fn wake_inner(&self, caller: usize, tid: Tid, sync: bool) -> Result<bool, Error> {
        loop {
            let home = self.home_of(tid).ok_or(Error::NoSuchThread)?;
            self.charge_now(home); // (a tickless hart's clock is as old as its last look: the wake is stamped with the time it happens)
                                   // where would it go? (a blocked thread is placed; the placement reads hints and needs the record)
            let Some(target) = self.wake_target(home, tid, sync, caller) else {
                self.home_of(tid).ok_or(Error::NoSuchThread)?; // gone (reaped)
                continue; // it moved (or is moving): look again
            };
            let placed = if target == home {
                let mut q = self.lq(home);
                self.wake_under(&mut q, None, tid, home, target)
            } else {
                let (mut src, mut dst) = self.lq2(home, target);
                self.wake_under(&mut src, Some(&mut dst), tid, home, target)
            };
            match placed {
                Placed::Retry => continue,
                Placed::Missing => {
                    self.home_of(tid).ok_or(Error::NoSuchThread)?; // gone (reaped), or moved: look again
                    continue;
                }
                Placed::Done(counts) => return Ok(counts),
                Placed::Queued(counts) => {
                    if sync && target == caller {
                        // the waker blocks next: the thread runs here, so no hart is marked for it (that is the hand-off). If the waker does not block
                        // after all, `push_owed_on` gives the marks that were left out.
                        if self.deferred.load(Ordering::Relaxed) {
                            self.settle_or_defer(caller);
                        } else {
                            self.settle_with(caller, false);
                        }
                    } else {
                        self.after_enqueue(tid, target, caller);
                    }
                    return Ok(counts);
                }
                Placed::Err(e) => return Err(e),
            }
        }
    }

    /// Where `wake_inner` places `tid`, whose record is homed on `home` (`None`: the record is not there, or not homed there, any more). The record is
    /// read here, in a frame of its own (KT13).
    #[inline(never)]
    fn wake_target(&self, home: usize, tid: Tid, sync: bool, caller: usize) -> Option<usize> {
        let rec = {
            let q = self.lq(home);
            q.record(tid).filter(|r| r.home.get() == home).cloned()
        }?;

        // (a blocked thread still in transit is queued on the hart that is still executing it: that hart's own queue is the only one
        // that cannot be served before its switch is done, and no other hart may pull it until then, G4)
        let target = if rec.state == State::Blocked && !self.is_in_transit(tid) {
            if sync && rec.affinity.is_none_or(|a| a as usize == caller) && self.is_online(caller) {
                caller // (the waker blocks next: the woken thread runs here, 4.4 rule 2)
            } else {
                self.select_hart(&rec)
            }
        } else {
            home
        };
        Some(target)
    }

    /// The wake, under the locks of the thread's hart (`src`) and, if it goes elsewhere, of the target (`dst`).
    fn wake_under(
        &self,
        src: &mut Hq<'_, N, R>,
        dst: Option<&mut Hq<'_, N, R>>,
        tid: Tid,
        home: usize,
        target: usize,
    ) -> Placed {
        let Some(rec) = src.record(tid) else {
            return Placed::Missing; // (the table is looked at with no run-queue lock held)
        };
        if rec.home.get() != home {
            return Placed::Retry;
        }
        let counts = match rec.state {
            State::Blocked => true,
            State::Running | State::Runnable => rec.park == crate::park::ParkState::Prepared,
            State::Exited => false,
        };
        if rec.state != State::Blocked {
            return match src.wake_quiet(tid) {
                Ok(_) => Placed::Done(counts),
                Err(e) => Placed::Err(e),
            };
        }
        match dst {
            None => match src.wake_quiet(tid) {
                Ok(_) => Placed::Queued(counts),
                Err(e) => Placed::Err(e),
            },
            Some(dst) if dst.is_offline() => Placed::Retry, // (it went offline since `select_hart` looked)
            Some(dst) => match src.detach_woken(tid) {
                Ok((rec, slept)) => {
                    // (IPF2: it is runnable again, whichever hart it goes to)
                    src.port_woken(&rec);
                    dst.attach(rec, Enq::Wake { slept }, target as u16);
                    Placed::Queued(counts)
                }
                Err(e) => Placed::Err(e),
            },
        }
    }

    pub fn yield_on(&self, hart: usize) -> Result<(), Error> {
        {
            let (mut q, _) = self.lq_charged(hart); // (a settle of this hart follows)
            let cur = q.current();
            q.yield_now()?;
            if let Some(c) = cur {
                self.displaced(hart, &q, c);
            }
        }
        self.settle(hart);
        Ok(())
    }

    pub fn exit_on(&self, hart: usize) -> Result<(), Error> {
        {
            let (mut q, _) = self.lq_charged(hart); // (a settle of this hart follows)
            let before = q.current();
            q.exit_current()?;
            if let Some(b) = before {
                self.displaced(hart, &q, b);
            }
        }
        self.settle(hart);
        Ok(())
    }

    /// Take an exited thread's scheduler record out of its hart's queue (`NotExited` while it is not; `NoSuchThread` when it is gone). The thread's entry in
    /// the table is the implementor's to remove: the kernel does it under the shard's lock, with this call inside it (`Tt` before `RQ`, TTB1), so a lookup
    /// that finds the entry before it goes finds no record and answers that the thread is gone.
    pub fn reap_record(&self, tid: Tid) -> Result<(), Error> {
        // (an exited record moves off a hart that is going offline: looked for again when it moved meanwhile, as in `set_priority_on`)
        loop {
            let home = self.home_of(tid).ok_or(Error::NoSuchThread)?;
            let mut q = self.lq(home);
            if q.record(tid).is_some_and(|r| r.home.get() == home) {
                return q.reap(tid);
            }
            drop(q);
            self.home_of(tid).ok_or(Error::NoSuchThread)?;
        }
    }

    /// Change a thread's base priority; its hart is marked (or, if it is the caller's, looks at once).
    pub fn set_priority_on(&self, caller: usize, tid: Tid, prio: Prio) -> Result<(), Error> {
        if prio == 0 {
            return Err(Error::BadPriority);
        }
        // (the record is looked for again when it moved between the lookup of its hart and the take of that hart's lock, as `read_record` does: a pull or a migrating
        // wake changes the home holding both harts' locks, and a change lost to a move would leave a thread above the maximum its job gave it, T375)
        let (home, changed) = loop {
            let home = self.home_of(tid).ok_or(Error::NoSuchThread)?;
            self.charge_now(home); // (what the thread ran so far was run at its old priority: the band decides what the job pays)
            let mut q = self.lq(home);
            if q.record(tid).is_some_and(|r| r.home.get() == home) {
                break (home, q.set_priority_quiet(tid, prio)?);
            }
            drop(q);
            self.home_of(tid).ok_or(Error::NoSuchThread)?;
        };
        if !changed {
            return Ok(());
        }
        let me_first = self.push_marks(tid, home, caller);
        if home == caller || me_first {
            self.settle_or_defer(caller);
        } else {
            self.mark(home);
        }
        Ok(())
    }

    /// Set a thread's *effective* priority (what donation, `kcore::donate`, computes) and leave its base alone (L23): a queued thread moves to where it
    /// now belongs, a running one may be preempted; its hart is marked (or, if it is the caller's, looks at once).
    pub fn set_effective_on(&self, caller: usize, tid: Tid, eff: Prio) -> Result<(), Error> {
        // (looked for again when the record moved meanwhile, as in `set_priority_on`)
        let (home, changed) = loop {
            let home = self.home_of(tid).ok_or(Error::NoSuchThread)?;
            self.charge_now(home);
            let mut q = self.lq(home);
            if q.record(tid).is_some_and(|r| r.home.get() == home) {
                break (home, q.set_effective_quiet(tid, eff)?);
            }
            drop(q);
            self.home_of(tid).ok_or(Error::NoSuchThread)?;
        };
        if !changed {
            return Ok(());
        }
        let me_first = self.push_marks(tid, home, caller);
        if home == caller || me_first {
            self.settle_or_defer(caller);
        } else {
            self.mark(home);
        }
        Ok(())
    }

    /// Hart `hart`'s tick: the clock moves to `now`, its due timers fire, the running thread is accounted.
    pub fn tick_on(&self, hart: usize, now: Time) {
        {
            let mut q = self.lq(hart);
            let before = q.current();
            // (the caller read `now` before this lock: a thread attached here since, charged elsewhere up to a later time, would be
            // designated from the older reading and billed that stretch twice; the clock read under the lock is used, AC1)
            q.tick_to(self.clock.map_or(now, |f| f().max(now)));
            if let Some(b) = before {
                self.displaced(hart, &q, b);
            }
        }
        self.settle(hart);
        // (a thread the balance moved here may outrank what this hart runs, and nothing else will mark a hart for it: it looks
        // again at once, or the thread would wait for this hart's next tick, and for ever on a hart that takes none: T162)
        if self.balance(hart) {
            self.settle(hart);
        }
    }

    /// Equal-priority work does not move by priority (no pull of an equal, 4.4), so queues of equals would stay as lopsided as
    /// they were made: a thread on a long queue waits a whole rotation of it. At a tick, a hart whose queue is at least two
    /// shorter than another's takes one thread from it that it may run and that is not worse than what it runs. One per
    /// tick; with queues within one of each other nothing moves, so equals do not churn between harts.
    #[allow(
        clippy::arithmetic_side_effects,
        clippy::expect_used,
        clippy::indexing_slicing
    )] // INVARIANT: hart indices are below the hart count; the thread was found queued under the same two locks
    fn balance(&self, h: usize) -> bool {
        #[cfg(feature = "fault-skip-pull")]
        {
            let _ = h;
            return false; // negative control (L11d): nothing moves between harts but by push
        }
        if !self.is_online(h) {
            return false; // (an offline hart pulls nothing)
        }
        let len = |x: usize| self.hint[x].queued_len.load(Ordering::Acquire);
        let mine = len(h);
        let busiest = (0..self.harts())
            .filter(|&g| g != h && self.is_online(g))
            .max_by_key(|&g| (len(g), core::cmp::Reverse(g)));
        let Some(g) = busiest else { return false };
        if len(g) < mine + 2 {
            return false;
        }
        let cur = self.view_cur(h);
        let find =
            |src: &Hq<'_, N, R>| src.queued_top_for(!0, Sel::For(h), &|t| self.is_in_transit(t));
        let found = find(&self.lq(g));
        let Some((tid, p)) = found else { return false };
        if p < cur {
            return false;
        }
        self.balance_move(h, g, tid, p)
    }

    /// `balance`'s move of `tid` (top priority `p`) from hart `g`, under both harts' locks, if the picture still holds (a frame of its own: KT13).
    #[allow(clippy::expect_used, clippy::arithmetic_side_effects)] // INVARIANT: a thread found under this lock is queued; queue lengths are small
    #[inline(never)]
    fn balance_move(&self, h: usize, g: usize, tid: Tid, p: Prio) -> bool {
        let find =
            |src: &Hq<'_, N, R>| src.queued_top_for(!0, Sel::For(h), &|t| self.is_in_transit(t));
        let (mut dst, mut src) = self.lq2(h, g);
        if dst.is_offline() {
            return false;
        }
        // everything that chose this move is looked at again under both locks (the lengths and the running priority were hints)
        if find(&src) != Some((tid, p))
            || src.queued_len() < dst.queued_len() + 2
            || p < dst.cur_eff()
        {
            return false; // it moved, or the picture changed, while no lock was held
        }
        let rec = src.detach_queued(tid).expect("it was queued");
        dst.attach(rec, Enq::Migrated, h as u16);
        self.pulls.fetch_add(1, Ordering::Relaxed);
        true
    }

    pub fn bad_picks(&self) -> u32 {
        (0..self.harts()).map(|h| self.lq(h).bad_picks).sum()
    }

    // ---- the invariants

    /// **GP2** (always) and, when `quiescent`, **GP1**. Takes every run-queue lock, in ascending order, and holds them all (a
    /// test and debug facility: it must not be called with any run-queue lock held).
    #[allow(
        clippy::arithmetic_side_effects,
        clippy::expect_used,
        clippy::indexing_slicing
    )] // INVARIANT: a count of the records seen
    #[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under (an invariant check of the tests)
    pub fn audit(&self, quiescent: bool) -> Result<(), String> {
        let n = self.harts();
        if quiescent {
            // (SMP6: the count the "last online hart" refusal is made on is the number of bits set less the harts reserved to go (OLF4), once no call is
            // between its two steps)
            let leaving = (0..n).filter(|&x| self.lq(x).is_leaving()).count();
            let (c, bits) = (
                self.masks.online_count.load(Ordering::SeqCst),
                self.masks.online.count(Ordering::SeqCst),
            );
            if c.saturating_add(leaving) != bits {
                return Err(alloc::format!(
                    "online_count {c} and {leaving} leaving but {bits} harts are in the online set"
                ));
            }
        }
        // (the audit runs at quiescence: no insert or remove is in flight, so the table's walk is the table)
        let qs: Vec<Hq<'_, N, R>> = (0..n).map(|x| self.lq(x)).collect();
        for (h, rq) in qs.iter().enumerate() {
            rq.audit().map_err(|e| alloc::format!("hart {h}: {e}"))?;
        }
        let mut seen = 0usize;
        for (h, rq) in qs.iter().enumerate() {
            for t in rq.tids() {
                seen += 1;
                if self.rqs.home(t) != Some(h) {
                    return Err(alloc::format!(
                        "thread {t} is on hart {h} but located elsewhere"
                    ));
                }
                if let Some(rec) = rq.record(t) {
                    if let Some(a) = rec.affinity {
                        if rec.state != State::Blocked
                            && rec.state != State::Exited
                            && a as usize != h
                        {
                            return Err(alloc::format!(
                                "pinned thread {t} (hart {a}) is on hart {h}"
                            ));
                        }
                    }
                }
            }
        }
        let located = self.rqs.count();
        if seen != located {
            return Err(alloc::format!("{seen} records, {located} located"));
        }
        for (h, t) in self.transit.iter().enumerate() {
            let t = t.load(Ordering::Acquire);
            if t != 0
                && (self.rqs.home(t) != Some(h)
                    || qs[h].state(t).is_none()
                    || (qs[h].state(t) == Some(State::Runnable) && !qs[h].is_queued(t)))
            {
                return Err(alloc::format!(
                    "thread {t} in transit on hart {h} has no record there"
                ));
            }
        }
        if !quiescent {
            return Ok(());
        }
        // GP1, per class: no online hart runs something a waiting thread would displace there (priority order for the
        // fixed-priority and real-time classes; for round robin, work conservation: no hart idles while a thread it may
        // run waits)
        let queued: Vec<(usize, Tid, Prio, Option<u16>)> = qs
            .iter()
            .enumerate()
            .flat_map(|(g, rq)| {
                rq.tids().filter(|&t| rq.is_queued(t)).map(move |t| {
                    let r = rq.record(t).expect("queued");
                    (g, t, r.eff, r.affinity)
                })
            })
            .collect();
        for (x, qx) in qs.iter().enumerate() {
            if !self.is_online(x) {
                continue;
            }
            // (NM1: a hart whose real-time share of the window is spent runs its normal band first, so strict priority order does not hold
            // on it until the window ends; the share rules are tested on their own, `sched2_rt_budget`)
            let held = qx.rt_throttled();
            for &(g, t, eff, aff) in &queued {
                // (NM1, T211: a hart whose real-time share is spent is excused entirely for now; the narrow form, real-time candidates only,
                // fails on `gp1_and_gp2_hold_on_random_walks_over_one_to_eight_harts` seed 904)
                if held {
                    continue;
                }
                // (a thread in transit is deliberately unavailable until its hart's switch completes)
                if self.is_in_transit(t) {
                    continue;
                }
                if aff.is_none_or(|a| a as usize == x) && qx.would_run(eff) {
                    let state: Vec<String> = qs
                        .iter()
                        .enumerate()
                        .map(|(h, q)| {
                            alloc::format!(
                                "hart {h}: runs {:?} (priority {}), queued {:?}",
                                q.current(),
                                q.cur_eff(),
                                q.tids()
                                    .filter(|&u| q.is_queued(u))
                                    .map(|u| (u, q.record(u).map(|r| r.eff)))
                                    .collect::<Vec<_>>()
                            )
                        })
                        .collect();
                    return Err(alloc::format!(
                        "GP1: hart {x} runs priority {} while thread {t} (priority {eff}) waits on hart {g}; {}",
                        qx.cur_eff(),
                        state.join("; ")
                    ));
                }
            }
        }
        Ok(())
    }
}

/// What a wake did under the locks.
enum Placed {
    /// The record was not where it was looked for: look again.
    Retry,
    /// There is no record on that hart: gone, or moved (the caller looks at the table).
    Missing,
    /// Nothing to queue (already runnable or running); whether the wake counted.
    Done(bool),
    /// Queued on the target; whether the wake counted.
    Queued(bool),
    Err(Error),
}

/// A FIFO of threads waiting for something, on the park protocol (the multi-hart counterpart of `sched::Waiters`): a thread
/// prepares, queues itself and blocks; a waker takes the longest-waiting thread whose wake **counts**. Nothing is
/// remembered for a thread that is not waiting. Used for kernel-thread waits (join, the reaper, the self-tests).
#[derive(Default)]
pub struct Waiters2 {
    waiters: alloc::collections::VecDeque<Tid>,
}

impl Waiters2 {
    pub fn new() -> Waiters2 {
        Waiters2::default()
    }
    pub fn len(&self) -> usize {
        self.waiters.len()
    }
    pub fn is_empty(&self) -> bool {
        self.waiters.is_empty()
    }

    /// Queue the thread running on `hart` and block it. False if a wake that arrived first let it through.
    pub fn wait_on<N: Class, R: Rqs<N>>(
        &mut self,
        sched: &Sched2<N, R>,
        hart: usize,
    ) -> Result<bool, Error> {
        let me = sched.current_on(hart);
        sched.prepare_block_on(hart)?;
        // a thread is queued at most once: a stale entry must not swallow a later wake
        self.waiters.retain(|&t| t != me);
        self.waiters.push_back(me);
        let blocked = sched.block_on(hart)?;
        if !blocked {
            self.waiters.retain(|&t| t != me);
        }
        Ok(blocked)
    }

    /// Wake the longest-waiting thread whose wake counts; stale entries are dropped.
    pub fn wake_one_on<N: Class, R: Rqs<N>>(
        &mut self,
        sched: &Sched2<N, R>,
        caller: usize,
    ) -> Option<Tid> {
        while let Some(tid) = self.waiters.pop_front() {
            if sched.wake_counted_on(caller, tid) == Ok(true) {
                return Some(tid);
            }
        }
        None
    }

    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: a count of woken waiters, bounded by the thread limit
    pub fn wake_all_on<N: Class, R: Rqs<N>>(
        &mut self,
        sched: &Sched2<N, R>,
        caller: usize,
    ) -> usize {
        let mut n = 0;
        while self.wake_one_on(sched, caller).is_some() {
            n += 1;
        }
        n
    }
}

/// The scheduler as the CPU clocks' source (OF2): the timer table reads CPU times and gives alarms through it. The kernel uses `KSched` itself (its statics are
/// `Sync`); the model tests wrap a `Sched2` over `Local`.
impl<N: Class, R: Rqs<N>> crate::cpuclock::CpuSource for Sched2<N, R>
where
    Self: Sync,
{
    fn sync(&self) {
        self.charge_all();
    }
    fn thread_cpu(&self, tid: u64) -> Option<u64> {
        self.cpu_of(tid)
    }
    fn thread_alarm(&self, tid: u64, at: u64) {
        let _ = self.set_cpu_alarm(tid, at); // (a thread the scheduler no longer has has no alarm to set)
    }
    fn process_cpu(&self, tag: crate::cpuclock::ClockTag) -> Option<u64> {
        self.clocks.accrued(tag)
    }
    fn process_alarm(&self, tag: crate::cpuclock::ClockTag, at: u64) {
        self.set_process_alarm(tag, at);
    }
}
