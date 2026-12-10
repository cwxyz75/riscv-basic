//! The timers (OF1, KERNEL-V1-SPEC 3.6 as amended 2026-12-03, SCHED-SMP-SPEC 4.11; OSP4): a timer's own state in its object, its deadline in the queue of one hart.
//!
//! **What a timer is.** A deadline with no thread attached: an absolute time on the monotonic clock (`clock` 0), an optional period, a slack. When it
//! passes, the timer's signal (`abi::signals::SIGNALED`, a level) goes up and stays up until the expiry count is taken (`take`), or the timer is set
//! or cancelled. A periodic timer does not fire again while it is signalled: the periods that pass meanwhile are **counted**, exactly, when the count
//! is taken (`count = floor((now - deadline) / period) + 1`, saturating; CNT1), so a storm of periods is one interrupt, never many.
//!
//! **Where the state lives (OSP4).** A timer's own state ([`Timer`]: armed, signalled, deadline, period, slack, its home hart, its arming's generation) is
//! in its object's body, under the object's lock (`OBJ`). Its entry in its home hart's queue ([`HartQueue`]: a binary heap ordered by *hard* expiry, the
//! deadline plus the slack, with the soft expiry beside it) is under that hart's `TIMERQ` (`klock::Class::Timerq`, instance = hart), behind
//! [`QueueLocks`]: the kernel's spinlocks, the host tests' mutexes. `timer_set`, `timer_cancel` and `timer_take` take the timer's `OBJ`, then
//! `TIMERQ` (the order: `OBJ` before `TIMERQ`), and every change to the arming bumps the timer's generation and writes it into the entry.
//!
//! **Expiry is two steps.** The tick takes its hart's `TIMERQ`, pops what is due (each entry's key goes to [`NEVER`]: it stays in the heap, the timer's for
//! life), copies out `(object, generation)`, publishes the hints and lets the lock go ([`Queues::pop`]). Only then, for each, it takes that timer's `OBJ`
//! and raises the signal **if the generation is still the one it popped** ([`Timer::raise`]); never under `TIMERQ`. So a timer that was set again,
//! cancelled or taken between the pop and the raise is not fired by the stale pop (its new arming has its own key), and a destroyed one is not found at
//! all (its object is gone, and its id's generation does not come back: the slot is retired by epoch). TM1: a destroyed or cancelled timer never fires.
//!
//! **Room is bounded and made once.** A timer has exactly one entry, on its home hart, from its creation to its destruction (an expiry does not remove it,
//! a move takes it out of one heap and puts it in another under the timer's `OBJ`, one `TIMERQ` at a time). Every hart keeps room for an entry of every
//! timer that exists ([`Queues::reserve_one`], the one call that can say NO_MEMORY, made when the timer is made), so set, cancel, take, expiry, a move
//! and destroy allocate nothing, and no stale entry is ever left behind: destroy takes the entry out.
//!
//! **CPU-clock timers (OF2)** have no wall-clock key (their entry's key is [`NEVER`]): the scheduler's alarm finds them through the CPU list
//! ([`CpuTimers`]), at most [`MAX_CPU_TIMERS`] records that mirror each one's subject, deadline and generation, in [`CPU_BUCKETS`] buckets by subject, each under
//! its own `CPUTIMERS`. A record is changed inside the hold of its timer's `OBJ`, so it follows the body; the timer interrupt takes only the buckets of the subjects
//! whose alarms passed (ORG2, K19).
//!
//! **Work per call is bounded** (KW1): `pop` takes at most a batch ([`BATCH`]); the rest stay due, the hart's hint says "now", and the next interrupt
//! takes the next batch. A move takes a budget of entries.

use crate::chunkvec::ChunkVec;
pub use crate::cpuclock::{ClockTag, CpuSource, Subject};
use crate::object::ObjId;
use crate::sync::{AtomicU64, AtomicUsize, Ordering};
use abi::status::Status;
use alloc::boxed::Box;
use alloc::sync::Arc;
use alloc::vec::Vec;

/// The most harts (OD279): the hints and the queues are sized from the machine's count, not from this.
pub use crate::harts::MAX_HARTS;
/// A time that never comes: an unarmed or already signalled timer's key, and a `timer_set` deadline that disarms.
pub const NEVER: u64 = u64::MAX;
/// The most timers one `pop` takes (KW1: a storm is taken in batches).
pub const BATCH: usize = 16;
/// The most slack a timer takes (as a thread's: SCHED-SMP-SPEC 4.11).
pub const MAX_SLACK: u64 = crate::sched2::MAX_SLACK;
/// The entry of "no entry".
const NO_ENT: u32 = u32::MAX;
/// The most timers armed on a CPU clock at once, in the whole system (OF2): a stand-in for a per-job quota like the other backstops (`abi::limits`), and what
/// bounds the work of a CPU expiry and of finding a subject's earliest deadline (KW1). `timer_set` on a CPU clock beyond it is QUOTA.
pub const MAX_CPU_TIMERS: usize = 256;

/// What the other harts and the tick may read about a hart's timers **without a lock**: the soft expiry of the first timer in its heap (the tick asks "is
/// anything due?" with one load) and its hard expiry (what `program_timer` arms the hardware for). Both are [`NEVER`] when nothing waits. Written under
/// the hart's `TIMERQ` whenever its heap's first entry changes, **read only as hints**: the lock is taken before anything is believed (a stale `soft` costs
/// a lock taken for nothing; a stale `hard` an interrupt that finds nothing due).
pub struct Hints {
    soft: Box<[AtomicU64]>,
    hard: Box<[AtomicU64]>,
}

impl Hints {
    /// Hints for no timers, for `harts` harts (the machine's count, from the device tree: sized once at boot, OD279).
    pub fn new(harts: usize) -> Hints {
        Hints {
            soft: (0..harts).map(|_| AtomicU64::new(NEVER)).collect(),
            hard: (0..harts).map(|_| AtomicU64::new(NEVER)).collect(),
        }
    }

    /// Is a timer of hart `hart` due at `now`? One load.
    pub fn due(&self, hart: usize, now: u64) -> bool {
        self.soft
            .get(hart)
            .is_some_and(|s| s.load(Ordering::Acquire) <= now)
    }

    /// When hart `hart`'s hardware timer must fire for its timers (`None`: never).
    pub fn hard(&self, hart: usize) -> Option<u64> {
        let h = self.hard.get(hart)?.load(Ordering::Acquire);
        (h != NEVER).then_some(h)
    }

    fn store(&self, hart: usize, soft: u64, hard: u64) {
        if let (Some(a), Some(b)) = (self.soft.get(hart), self.hard.get(hart)) {
            a.store(soft, Ordering::Release);
            b.store(hard, Ordering::Release);
        }
    }

    fn load(&self, hart: usize) -> (Option<u64>, Option<u64>) {
        (
            self.soft.get(hart).map(|a| a.load(Ordering::Acquire)),
            self.hard.get(hart).map(|a| a.load(Ordering::Acquire)),
        )
    }
}

// ---- a timer's own state, in its object (under its OBJ) ----

/// A timer's own state: the body of the timer object (`kcore::ipc::TimerObj`), read and changed only under the object's lock.
#[derive(Clone, Copy)]
pub struct Timer {
    /// The deadline is waiting to pass (a one-shot is unarmed from the moment it fires; a periodic timer stays armed).
    armed: bool,
    /// An expiry has been seen and not taken: the signal is up.
    pending: bool,
    clock: u64,
    /// What a timer on a CPU clock is set on ([`Subject::None`] on the monotonic clock).
    subject: Subject,
    /// The next expiry not yet counted (soft). For a periodic timer, the first of the periods that `take` has not counted.
    deadline: u64,
    period: u64,
    slack: u64,
    /// The hart whose queue holds the timer's entry.
    hart: u32,
    /// The entry in that hart's queue ([`NO_ENT`] until `enter`).
    ent: u32,
    /// The arming's generation: bumped by every change to the arming (set, cancel, take), and written into the entry, so a pop of an older arming
    /// raises nothing.
    gen: u64,
}

impl Timer {
    /// A new timer, homed on `hart`, with `slack`, unarmed. It has no entry until [`Timer::enter`].
    pub fn new(hart: usize, slack: u64) -> Timer {
        Timer {
            armed: false,
            pending: false,
            clock: abi::timer::CLOCK_MONOTONIC,
            subject: Subject::None,
            deadline: NEVER,
            period: 0,
            slack: slack.min(MAX_SLACK),
            hart: u32::try_from(hart).unwrap_or(0),
            ent: NO_ENT,
            gen: 0,
        }
    }

    /// The hard expiry that orders the heap: [`NEVER`] for a timer that is not waiting for its deadline (a timer on a CPU clock has no wall-clock expiry:
    /// the scheduler's alarm finds it, `TimerSet::expire_cpu`).
    fn key(&self) -> u64 {
        if self.armed && !self.pending && self.clock == abi::timer::CLOCK_MONOTONIC {
            self.deadline.saturating_add(self.slack)
        } else {
            NEVER
        }
    }

    /// The soft expiry beside the key.
    fn soft(&self) -> u64 {
        if self.key() == NEVER {
            NEVER
        } else {
            self.deadline
        }
    }

    /// The expirations not yet taken at `now` (the count `take` would return).
    fn count_at(&self, now: u64) -> u64 {
        let due = self.pending || (self.armed && self.deadline <= now);
        if !due {
            return 0;
        }
        if self.period == 0 || !self.armed {
            return 1;
        }
        // (a periodic timer: the periods that have started since `deadline`, the first included; a `deadline` still ahead of `now` was fired by a clock that
        // read later than ours, so it counts as the one expiry it is)
        match now.checked_sub(self.deadline) {
            Some(elapsed) => elapsed
                .checked_div(self.period)
                .unwrap_or(0)
                .saturating_add(1),
            None => 1,
        }
    }

    /// Is the signal up (an expiry seen and not taken)? What the object's signal word shows.
    pub fn signaled(&self) -> bool {
        self.pending
    }

    /// The hart whose queue holds the timer.
    pub fn hart(&self) -> usize {
        self.hart as usize
    }

    /// The arming's generation.
    pub fn generation(&self) -> u64 {
        self.gen
    }

    /// What `object_get_info` shows of the timer at `now` (`now` on the timer's own clock: `TimerSet::clock_time`).
    pub fn reading(&self, now: u64) -> Reading {
        Reading {
            clock: self.clock,
            deadline: self.deadline,
            period: self.period,
            slack: self.slack,
            armed: self.armed,
            expirations: self.count_at(now),
        }
    }

    /// The timer's entry, made when its object is (under its `OBJ`, then its home hart's `TIMERQ`): room was reserved by [`Queues::reserve_one`].
    pub fn enter(&mut self, qs: &Queues, obj: ObjId) {
        let (h, e) = qs.enter(self.hart(), obj, self.gen, NEVER, NEVER);
        self.hart = h as u32;
        self.ent = e;
    }

    /// After a change to the arming (under the timer's `OBJ`): a new generation, and the entry re-keyed in place, or moved to `hart`'s queue (one
    /// `TIMERQ` at a time: out of the old, into the new). Allocates nothing.
    fn place(&mut self, qs: &Queues, obj: ObjId, hart: Option<usize>) {
        self.gen = self.gen.wrapping_add(1);
        let to = hart.map_or(self.hart(), |h| qs.ix(h));
        if to != self.hart() {
            qs.leave(self.hart(), self.ent, obj);
            let (h, e) = qs.enter(to, obj, self.gen, self.soft(), self.key());
            self.hart = h as u32;
            self.ent = e;
        } else {
            qs.rekey(
                self.hart(),
                self.ent,
                obj,
                self.gen,
                self.soft(),
                self.key(),
            );
        }
    }

    /// `timer_set` on the monotonic clock: replace whatever the timer was doing, in one step: the signal and the count are cleared, the new deadline and period
    /// are armed on `hart` (a deadline at or before `now` fires at once). Returns whether the signal changed (it was up and is down, or it is up now). The
    /// caller takes the timer out of the CPU list (`TimerSet::cpu_sync`).
    pub fn set(&mut self, qs: &Queues, obj: ObjId, hart: usize, now: u64, spec: Spec) -> bool {
        let before = self.pending;
        self.clock = spec.clock;
        self.subject = Subject::None;
        self.deadline = spec.deadline;
        self.period = spec.period;
        if let Some(sl) = spec.slack {
            self.slack = sl.min(MAX_SLACK);
        }
        self.armed = spec.deadline != NEVER;
        self.pending = false;
        let due = self.armed && self.deadline <= now;
        if due {
            self.fire();
        }
        self.place(qs, obj, Some(hart));
        before || due
    }

    /// `timer_cancel`: disarm, clear the signal and the count. Returns whether the signal changed.
    pub fn cancel(&mut self, qs: &Queues, obj: ObjId) -> bool {
        let was = self.pending;
        self.armed = false;
        self.pending = false;
        self.place(qs, obj, None);
        was
    }

    /// The take call, by a caller on `hart`: the expirations since the last set or take, at `now` (on the timer's own clock); they are cleared (the signal
    /// goes down), and a periodic timer's deadline moves past them. A periodic timer that stays armed is re-homed on `hart`, so the hart that runs the call
    /// (and re-arms its hardware timer after it) is the one that fires the next period. Returns the count and whether the signal changed.
    pub fn take_on(&mut self, qs: &Queues, obj: ObjId, hart: usize, now: u64) -> (u64, bool) {
        let n = self.count_at(now);
        if n == 0 {
            return (0, false);
        }
        let was = self.pending;
        self.pending = false;
        if self.period == 0 || !self.armed {
            self.armed = false;
        } else {
            let next = self.deadline.saturating_add(n.saturating_mul(self.period));
            self.deadline = next;
            if next == NEVER {
                self.armed = false;
            }
        }
        let home = self.armed.then_some(hart);
        self.place(qs, obj, home);
        (n, was)
    }

    /// The expiry's second step (under the timer's `OBJ`, after its hart's `TIMERQ` was let go): the signal goes up if `gen` is still the arming that was
    /// popped, the timer is still waiting and its deadline has passed at `now`; a one-shot is no longer armed, a periodic timer waits (keyed [`NEVER`])
    /// until its count is taken. Returns whether it fired. A pop of an older arming fires nothing (TM1).
    pub fn raise(&mut self, qs: &Queues, obj: ObjId, gen: u64, now: u64) -> bool {
        if gen != self.gen || self.key() == NEVER {
            return false;
        }
        if self.deadline > now {
            // (not possible for an entry popped at `now` with this generation; should it be, the entry is put back, keyed as the timer is)
            self.place(qs, obj, None);
            return false;
        }
        self.fire();
        // (the pop keyed the entry NEVER, which is what the timer's key is now: nothing to re-key)
        true
    }

    /// The signal goes up; a one-shot is no longer armed.
    fn fire(&mut self) {
        self.pending = true;
        if self.period == 0 {
            self.armed = false;
        }
    }

    // ---- OF2: on a CPU clock

    /// `timer_set` on a CPU clock with the plan `TimerSet::cpu_plan` made: replace whatever the timer was doing, in one step; a deadline reached (or a subject
    /// gone) fires in the call. Returns whether the signal changed. The caller puts the timer in the CPU list after it (`TimerSet::cpu_sync`).
    pub fn set_cpu(&mut self, qs: &Queues, obj: ObjId, spec: Spec, plan: CpuPlan) -> bool {
        let before = self.pending;
        self.clock = spec.clock;
        self.subject = plan.sub;
        self.deadline = spec.deadline;
        self.period = spec.period;
        if let Some(sl) = spec.slack {
            self.slack = sl.min(MAX_SLACK);
        }
        self.armed = spec.deadline != NEVER;
        self.pending = false;
        if plan.reached {
            // (reached already, or the subject is gone: fires in the call; a periodic timer on a live subject stays armed for its next periods)
            self.pending = true;
            self.armed = plan.keeps;
        }
        self.place(qs, obj, None);
        before || plan.reached
    }

    /// A CPU expiry's second step (under the timer's `OBJ`): as [`Timer::raise`], for an entry of the CPU list that `TimerSet::expire_cpu` found due
    /// (`gone`: its subject has no clock any more, so it is disarmed). Returns whether it fired.
    pub fn raise_cpu(&mut self, gen: u64, gone: bool) -> bool {
        if gen != self.gen || !self.armed {
            return false;
        }
        if self.pending {
            // (a periodic timer that fired and was not taken waits for its take: but one whose subject has ended is disarmed, so its record leaves the list)
            if gone {
                self.armed = false;
            }
            return false;
        }
        self.fire();
        if gone {
            self.armed = false;
        }
        true
    }

    /// The timer's subject ended (`TimerSet::subject_gone` took it out of the CPU list): it fires once now and is disarmed. Whether it fired.
    pub fn raise_gone(&mut self, gen: u64) -> bool {
        if gen != self.gen {
            return false;
        }
        self.pending = true;
        self.armed = false;
        true
    }

    /// Is the timer set on a CPU clock (OF2: armed or not; its going is then the registry's, which keeps the CPU list, OSP5)?
    pub fn on_cpu_clock(&self) -> bool {
        self.clock != abi::timer::CLOCK_MONOTONIC
    }

    /// What the CPU list keeps of the timer: `Some` while it is armed on a CPU clock.
    pub fn cpu_wait(&self) -> Option<CpuWait> {
        (self.clock != abi::timer::CLOCK_MONOTONIC && self.armed).then_some(CpuWait {
            subject: self.subject,
            gen: self.gen,
            wait: if self.pending { NEVER } else { self.deadline },
        })
    }

    /// Does the timer's entry in `qs` agree with it (the generation, the keys)? `popped`: an expiry's first step popped it and its second has not run, so
    /// the entry is keyed [`NEVER`] with the timer's generation. The tests' audit.
    pub fn check(
        &self,
        qs: &Queues,
        obj: ObjId,
        popped: bool,
    ) -> Result<(), alloc::string::String> {
        let got = qs.entry(self.hart(), self.ent);
        let want = if popped {
            Some((obj, self.gen, NEVER, NEVER))
        } else {
            Some((obj, self.gen, self.soft(), self.key()))
        };
        if got != want {
            return Err(alloc::format!(
                "timer {obj:?}: entry {got:?} on hart {}, the body wants {want:?}",
                self.hart
            ));
        }
        Ok(())
    }
}

/// What the CPU list keeps of a timer armed on a CPU clock: its subject, its arming's generation and the deadline it waits for ([`NEVER`] while signalled).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CpuWait {
    pub subject: Subject,
    pub gen: u64,
    pub wait: u64,
}

/// What `TimerSet::cpu_plan` worked out for a `timer_set` on a CPU clock, before the timer is changed.
#[derive(Clone, Copy, Debug)]
pub struct CpuPlan {
    sub: Subject,
    reached: bool,
    keeps: bool,
    /// A place in the CPU list was taken for the timer (counted, and room made in its bucket): the sync that follows uses it or gives it back.
    owes: bool,
}

impl CpuPlan {
    /// The subject whose bucket holds the place this plan took, if it took one.
    pub fn owed(&self) -> Option<Subject> {
        self.owes.then_some(self.sub)
    }
}

/// What an expiry's first step found due: the timer, the generation of its arming, and (for the CPU list) whether its subject is gone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Popped {
    pub obj: ObjId,
    pub gen: u64,
    pub gone: bool,
}

// ---- the per-hart queues (under TIMERQ) ----

/// One timer's entry in its hart's queue.
#[derive(Clone, Copy)]
struct Ent {
    live: bool,
    obj: Option<ObjId>,
    gen: u64,
    soft: u64,
    /// The heap's key ([`NEVER`]: not waiting).
    hard: u64,
    pos: u32,
    next_free: u32,
}

impl Ent {
    const EMPTY: Ent = Ent {
        live: false,
        obj: None,
        gen: 0,
        soft: NEVER,
        hard: NEVER,
        pos: 0,
        next_free: NO_ENT,
    };
}

/// One hart's timer queue (under its `TIMERQ`): the entries of the timers homed on it, each in the heap (ordered by hard expiry, then object id) at the
/// position it records.
pub struct HartQueue {
    ents: ChunkVec<Ent>,
    free_head: u32,
    heap: ChunkVec<u32>,
}

impl Default for HartQueue {
    fn default() -> Self {
        HartQueue::new()
    }
}

fn reserve_to<V>(v: &mut ChunkVec<V>, want: usize) -> Result<(), Status> {
    if v.capacity() < want {
        v.try_reserve(want.saturating_sub(v.len()))
            .map_err(|_| Status::NoMemory)?;
    }
    Ok(())
}

impl HartQueue {
    /// An empty queue (no room yet).
    pub const fn new() -> HartQueue {
        HartQueue {
            ents: ChunkVec::new(),
            free_head: NO_ENT,
            heap: ChunkVec::new(),
        }
    }

    fn reserve(&mut self, want: usize) -> Result<(), Status> {
        reserve_to(&mut self.ents, want)?;
        reserve_to(&mut self.heap, want)
    }

    fn key(&self, i: u32) -> (u64, Option<ObjId>) {
        self.ents
            .get(i as usize)
            .map_or((NEVER, None), |e| (e.hard, e.obj))
    }

    fn set_pos(&mut self, i: u32, pos: usize) {
        if let Some(e) = self.ents.get_mut(i as usize) {
            e.pos = u32::try_from(pos).unwrap_or(u32::MAX);
        }
    }

    /// Swap two heap positions and record the new positions in the entries.
    fn swap(&mut self, a: usize, b: usize) {
        let (Some(&x), Some(&y)) = (self.heap.get(a), self.heap.get(b)) else {
            return;
        };
        self.heap.swap(a, b);
        self.set_pos(x, b);
        self.set_pos(y, a);
    }

    fn sift_up(&mut self, mut pos: usize) {
        while pos > 0 {
            let parent = pos.saturating_sub(1) / 2;
            let (Some(&x), Some(&p)) = (self.heap.get(pos), self.heap.get(parent)) else {
                return;
            };
            if self.key(x) < self.key(p) {
                self.swap(pos, parent);
                pos = parent;
            } else {
                return;
            }
        }
    }

    fn sift_down(&mut self, mut pos: usize) {
        let n = self.heap.len();
        loop {
            let l = pos.saturating_mul(2).saturating_add(1);
            if l >= n {
                return;
            }
            let r = l.saturating_add(1);
            let mut m = l;
            if let (true, Some(&rr), Some(&ll)) = (r < n, self.heap.get(r), self.heap.get(l)) {
                if self.key(rr) < self.key(ll) {
                    m = r;
                }
            }
            let (Some(&mm), Some(&pp)) = (self.heap.get(m), self.heap.get(pos)) else {
                return;
            };
            if self.key(mm) < self.key(pp) {
                self.swap(pos, m);
                pos = m;
            } else {
                return;
            }
        }
    }

    /// Entry `i`'s key changed: move it where it belongs.
    fn resift(&mut self, i: u32) {
        let Some(pos) = self.ents.get(i as usize).map(|e| e.pos as usize) else {
            return;
        };
        self.sift_up(pos);
        let at = self.ents.get(i as usize).map_or(pos, |e| e.pos as usize);
        self.sift_down(at);
    }

    /// A new entry, in the heap (room was reserved). Its index.
    fn enter(&mut self, obj: ObjId, gen: u64, soft: u64, hard: u64) -> u32 {
        let i = if self.free_head != NO_ENT {
            let i = self.free_head;
            self.free_head = self.ents.get(i as usize).map_or(NO_ENT, |e| e.next_free);
            i
        } else {
            debug_assert!(
                self.ents.len() < self.ents.capacity(),
                "a timer queue with no room"
            );
            let i = u32::try_from(self.ents.len()).unwrap_or(NO_ENT);
            self.ents.push(Ent::EMPTY);
            i
        };
        let pos = self.heap.len();
        debug_assert!(pos < self.heap.capacity(), "a timer heap with no room");
        if let Some(e) = self.ents.get_mut(i as usize) {
            *e = Ent {
                live: true,
                obj: Some(obj),
                gen,
                soft,
                hard,
                pos: u32::try_from(pos).unwrap_or(u32::MAX),
                next_free: NO_ENT,
            };
        }
        self.heap.push(i);
        self.sift_up(pos);
        i
    }

    /// Entry `i` of `obj`, if it is that (a mismatch is a defect: nothing changes).
    fn own(&self, i: u32, obj: ObjId) -> Option<Ent> {
        let e = self.ents.get(i as usize).copied()?;
        let ok = e.live && e.obj == Some(obj);
        debug_assert!(ok, "timer {obj:?} names entry {i}, which is not its");
        ok.then_some(e)
    }

    /// Take entry `i` of `obj` out of the heap and free it; what it held.
    fn leave(&mut self, i: u32, obj: ObjId) -> Option<Ent> {
        let e = self.own(i, obj)?;
        let pos = e.pos as usize;
        let last = self.heap.len().checked_sub(1)?;
        self.swap(pos, last);
        self.heap.pop();
        if pos != last {
            if let Some(&moved) = self.heap.get(pos) {
                self.resift(moved);
            }
        }
        let head = self.free_head;
        if let Some(s) = self.ents.get_mut(i as usize) {
            *s = Ent {
                next_free: head,
                ..Ent::EMPTY
            };
        }
        self.free_head = i;
        Some(e)
    }

    fn rekey(&mut self, i: u32, obj: ObjId, gen: u64, soft: u64, hard: u64) {
        if self.own(i, obj).is_none() {
            return;
        }
        if let Some(e) = self.ents.get_mut(i as usize) {
            e.gen = gen;
            e.soft = soft;
            e.hard = hard;
        }
        self.resift(i);
    }

    fn top(&self) -> Option<&Ent> {
        self.ents.get(*self.heap.first()? as usize)
    }

    /// The first step of an expiry at `now`: the entries at the top whose soft expiry has passed are keyed [`NEVER`] (they stay, the timers'), and named in
    /// `out` with their generations, at most `out.len()`. How many.
    fn pop(&mut self, now: u64, out: &mut [Option<Popped>]) -> usize {
        let mut n = 0;
        while n < out.len() {
            let Some(&i) = self.heap.first() else { break };
            let Some(e) = self.ents.get_mut(i as usize) else {
                break;
            };
            if e.hard == NEVER || e.soft > now {
                break;
            }
            let p = e.obj.map(|obj| Popped {
                obj,
                gen: e.gen,
                gone: false,
            });
            e.soft = NEVER;
            e.hard = NEVER;
            self.sift_down(0);
            if let (Some(o), Some(p)) = (out.get_mut(n), p) {
                *o = Some(p);
                n = n.saturating_add(1);
            }
        }
        n
    }

    /// Timers homed here.
    fn len(&self) -> usize {
        self.heap.len()
    }

    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: counts of the entries of one queue
    #[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under (the tests' oracle)
    fn audit(&self, h: usize) -> Result<(), alloc::string::String> {
        use alloc::format;
        for (p, &i) in self.heap.iter().enumerate() {
            let e = self
                .ents
                .get(i as usize)
                .ok_or_else(|| format!("heap {h} names entry {i}, which is not there"))?;
            if !e.live || e.pos as usize != p {
                return Err(format!(
                    "heap {h} position {p}: entry {i} records pos {} live {}",
                    e.pos, e.live
                ));
            }
            if (e.hard == NEVER) != (e.soft == NEVER) || e.soft > e.hard {
                return Err(format!(
                    "heap {h}: entry {i} soft {} hard {}",
                    e.soft, e.hard
                ));
            }
            if p > 0 {
                let parent = self.heap.get((p - 1) / 2).copied().unwrap_or(i);
                if self.key(i) < self.key(parent) {
                    return Err(format!(
                        "heap {h}: entry {i} is below a parent that is later"
                    ));
                }
            }
        }
        let live = self.ents.iter().filter(|e| e.live).count();
        if live != self.heap.len() {
            return Err(format!(
                "hart {h}: {live} live entries, {} in the heap",
                self.heap.len()
            ));
        }
        let mut free = 0usize;
        let mut at = self.free_head;
        while at != NO_ENT {
            let e = self
                .ents
                .get(at as usize)
                .ok_or_else(|| format!("hart {h}: the free list names entry {at}"))?;
            if e.live {
                return Err(format!("hart {h}: the free list holds live entry {at}"));
            }
            free += 1;
            at = e.next_free;
            if free > self.ents.len() {
                return Err(format!("hart {h}: the free list loops"));
            }
        }
        if free + live != self.ents.len() {
            return Err(format!(
                "hart {h}: {free} free and {live} live of {} entries",
                self.ents.len()
            ));
        }
        Ok(())
    }
}

/// What the queues need from their locks: run `f` on hart `hart`'s queue (`hart < harts()`) with that hart's `TIMERQ` held. The kernel implements it with
/// one spinlock per hart (class `Timerq`, instance = hart); the host tests with mutexes (`kcore::stdcells::StdQueues`). Never two at once: nothing here
/// takes a second hart's lock inside a first, and `f` takes no other lock.
pub trait QueueLocks: Send + Sync {
    /// How many harts there are (the same for as long as the queues live).
    fn harts(&self) -> usize;
    /// Run `f` with hart `hart`'s queue locked.
    fn with(&self, hart: usize, f: &mut dyn FnMut(&mut HartQueue));
}

/// The timers' queues, one per hart, each under its own `TIMERQ`, and the hints the tick reads without a lock. Shared (an `Arc`): the registry holds one
/// share and the kernel's tick another, so that the first step of an expiry takes no lock but its hart's `TIMERQ`.
pub struct Queues {
    locks: Box<dyn QueueLocks>,
    hints: Hints,
    /// Timers that exist or are being made: every hart keeps room for an entry of each (`reserve_one`, `uncount`).
    counted: AtomicUsize,
}

impl Queues {
    /// Queues over `locks`, with no timer and no room.
    pub fn new(locks: Box<dyn QueueLocks>) -> Queues {
        let harts = locks.harts().max(1);
        Queues {
            locks,
            hints: Hints::new(harts),
            counted: AtomicUsize::new(0),
        }
    }

    /// The harts served.
    pub fn harts(&self) -> usize {
        self.locks.harts().max(1)
    }

    /// The hints (read with no lock).
    pub fn hints(&self) -> &Hints {
        &self.hints
    }

    /// Timers that exist (or are being made).
    pub fn live(&self) -> usize {
        self.counted.load(Ordering::Acquire)
    }

    /// The hart `hart` names, or hart 0 for one past the machine's.
    pub fn ix(&self, hart: usize) -> usize {
        if hart < self.harts() {
            hart
        } else {
            0
        }
    }

    /// Run `f` on hart `hart`'s queue under its `TIMERQ`, and publish its top before the lock goes.
    fn on<R>(&self, hart: usize, f: impl FnOnce(&mut HartQueue) -> R) -> Option<R> {
        let h = self.ix(hart);
        let mut f = Some(f);
        let mut out = None;
        self.locks.with(h, &mut |q| {
            if let Some(f) = f.take() {
                out = Some(f(q));
                self.publish(h, q);
            }
        });
        out
    }

    fn publish(&self, h: usize, q: &HartQueue) {
        let (soft, hard) = q.top().map_or((NEVER, NEVER), |e| (e.soft, e.hard));
        self.hints.store(h, soft, hard);
    }

    /// Room for one more timer in **every** hart's queue (a timer moves to the hart that arms it, and off a hart that goes offline, without allocating): the
    /// one call that allocates, made when a timer is made. Each hart's room is taken to the count of timers that exist or are being made, this one
    /// included, one `TIMERQ` at a time; a timer that exists has every hart's room for itself and every timer counted before it. NO_MEMORY, with the count
    /// as it was (what was reserved stays as room), when it cannot.
    pub fn reserve_one(&self) -> Result<(), Status> {
        let want = self
            .counted
            .fetch_add(1, Ordering::AcqRel)
            .saturating_add(1);
        for h in 0..self.harts() {
            let r = self
                .on(h, |q| q.reserve(want))
                .unwrap_or(Err(Status::NoMemory));
            if r.is_err() {
                self.uncount();
                return r;
            }
        }
        Ok(())
    }

    /// A timer counted by `reserve_one` is gone (destroyed, or never made).
    pub fn uncount(&self) {
        let was = self.counted.fetch_sub(1, Ordering::AcqRel);
        debug_assert!(was > 0, "a timer uncounted that was not counted");
    }

    /// A new entry of `obj` on `hart`: the hart it went to and its index.
    fn enter(&self, hart: usize, obj: ObjId, gen: u64, soft: u64, hard: u64) -> (usize, u32) {
        let h = self.ix(hart);
        let e = self
            .on(h, |q| q.enter(obj, gen, soft, hard))
            .unwrap_or(NO_ENT);
        (h, e)
    }

    /// `obj`'s entry `ent` on `hart` leaves its queue; what it held.
    fn leave(&self, hart: usize, ent: u32, obj: ObjId) -> Option<(u64, u64, u64)> {
        self.on(hart, |q| q.leave(ent, obj))
            .flatten()
            .map(|e| (e.gen, e.soft, e.hard))
    }

    fn rekey(&self, hart: usize, ent: u32, obj: ObjId, gen: u64, soft: u64, hard: u64) {
        self.on(hart, |q| q.rekey(ent, obj, gen, soft, hard));
    }

    /// An expiry's first step on hart `hart` at `now`, under its `TIMERQ` alone: the timers at the top of its heap whose deadline has passed (the soft expiry;
    /// the heap is ordered by the hard one, so a timer behind an earlier hard expiry waits for its own turn, as Linux's hrtimers do) are popped, at most
    /// `out.len()` (KW1), and named in `out` with their arming's generation. Returns how many. The second step is the caller's, after this returns: each
    /// timer's `OBJ`, then [`Timer::raise`]. Allocates nothing.
    pub fn pop(&self, hart: usize, now: u64, out: &mut [Option<Popped>]) -> usize {
        self.on(hart, |q| q.pop(now, out)).unwrap_or(0)
    }

    /// The negative control `fault-timer-raise-under-timerq`: `pop`, with `raise` run on each popped timer **while the hart's `TIMERQ` is still held** (the
    /// order an expiry must never take: `TIMERQ` then `OBJ`, against a set's `OBJ` then `TIMERQ`). The concurrency tests must catch it.
    #[cfg(feature = "fault-timer-raise-under-timerq")]
    pub fn pop_raising(
        &self,
        hart: usize,
        now: u64,
        out: &mut [Option<Popped>],
        raise: &mut dyn FnMut(Popped),
    ) -> usize {
        self.on(hart, |q| {
            let n = q.pop(now, out);
            for p in out.iter().take(n).flatten() {
                raise(*p);
            }
            n
        })
        .unwrap_or(0)
    }

    /// Timers homed on `hart`.
    pub fn homed(&self, hart: usize) -> usize {
        if hart >= self.harts() {
            return 0;
        }
        self.on(hart, |q| q.len()).unwrap_or(0)
    }

    /// The hard expiry of the first timer on `hart` (`None`: never): what its hardware timer must fire for.
    pub fn next_hard(&self, hart: usize) -> Option<u64> {
        if hart >= self.harts() {
            return None;
        }
        self.on(hart, |q| q.top().map(|e| e.hard))
            .flatten()
            .filter(|&k| k != NEVER)
    }

    /// The object of the last entry in `hart`'s heap (`None`: empty): the next a move takes (`kcore::ipc::timers_migrate`).
    pub fn last_on(&self, hart: usize) -> Option<ObjId> {
        if hart >= self.harts() {
            return None;
        }
        self.on(hart, |q| {
            let &i = q.heap.last()?;
            q.ents.get(i as usize).and_then(|e| e.obj)
        })
        .flatten()
    }

    /// `obj`'s entry `ent` on `from` moves to `to`, keys and generation as they are (a pop that came first stays good: its raise finds the same
    /// generation), one `TIMERQ` at a time; under the timer's `OBJ`. The entry's new index.
    fn carry(&self, from: usize, ent: u32, obj: ObjId, to: usize) -> Option<u32> {
        let (gen, soft, hard) = self.leave(from, ent, obj)?;
        Some(self.enter(to, obj, gen, soft, hard).1)
    }

    /// What entry `ent` on `hart` holds: its object, generation, soft and hard expiry (the audit).
    pub fn entry(&self, hart: usize, ent: u32) -> Option<(ObjId, u64, u64, u64)> {
        self.on(hart, |q| {
            q.ents
                .get(ent as usize)
                .filter(|e| e.live)
                .and_then(|e| Some((e.obj?, e.gen, e.soft, e.hard)))
        })
        .flatten()
    }

    /// The invariants (the tests and the kernel's debug audit): every queue's heap is ordered and its entries record their positions, the free lists hold
    /// exactly the entries that are not live, and the hints show the tops. Each hart is looked at under its own lock, one after another.
    pub fn audit(&self) -> Result<(), alloc::string::String> {
        for h in 0..self.harts() {
            let r = self.on(h, |q| {
                q.audit(h)?;
                let want = q.top().map_or((NEVER, NEVER), |e| (e.soft, e.hard));
                let got = self.hints.load(h);
                if got != (Some(want.0), Some(want.1)) {
                    return Err(alloc::format!(
                        "hart {h}: hints {got:?}, the heap shows {want:?}"
                    ));
                }
                Ok(())
            });
            r.unwrap_or(Ok(()))?;
        }
        Ok(())
    }
}

impl Timer {
    /// The timer `obj` is destroyed (its body taken out of its object, so no one else holds it): its entry leaves its hart's queue (that `TIMERQ`) and its room
    /// is given back. A pop that named it finds no object to raise.
    pub fn destroy(&self, qs: &Queues, obj: ObjId) {
        if self.ent != NO_ENT {
            qs.leave(self.hart(), self.ent, obj);
        }
        qs.uncount();
    }

    /// Move the timer's entry off `from` to `to` (a hart going offline, PM1), under the timer's `OBJ`. Whether it moved (a timer homed elsewhere stays).
    pub fn carry(&mut self, qs: &Queues, obj: ObjId, from: usize, to: usize) -> bool {
        let to = qs.ix(to);
        if self.hart() != from || to == from {
            return false;
        }
        match qs.carry(from, self.ent, obj, to) {
            Some(e) => {
                self.hart = to as u32;
                self.ent = e;
                true
            }
            None => false,
        }
    }
}

/// What a timer call needs to know of the machine (read inside the section the call runs in): the monotonic time now, the hart the call runs on, and the
/// timer slack of the calling thread (the default of a new timer, SCHED-SMP-SPEC 4.11).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Env {
    pub now: u64,
    pub hart: usize,
    pub slack: u64,
}

/// The kernel bytes a timer holds beyond its object body, charged to its job with the object (`Object::record_bytes`): its entry in each hart's queue (room
/// for one is kept on every hart; as many harts as the machine has: the count the boot was sized for, `harts::boot_harts`, which does not change after it).
pub fn record_bytes() -> u64 {
    crate::job::charged_bytes(
        (core::mem::size_of::<Ent>().saturating_add(4)).saturating_mul(crate::harts::boot_harts())
            as u64,
    )
}

/// What `timer_set` asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Spec {
    pub clock: u64,
    /// Absolute nanoseconds; [`NEVER`] disarms.
    pub deadline: u64,
    /// 0 one-shot.
    pub period: u64,
    /// `None`: keep the timer's own slack.
    pub slack: Option<u64>,
}

/// A timer as `object_get_info` shows it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reading {
    pub clock: u64,
    pub deadline: u64,
    pub period: u64,
    pub slack: u64,
    pub armed: bool,
    /// The expirations not yet taken at the time of the reading.
    pub expirations: u64,
}

/// What a timer on a CPU clock is set on, as `timer_set` resolved it from the subject handle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CpuSubject {
    /// The CPU clock of the thread with this scheduler id.
    Thread(u64),
    /// The CPU clock of the process whose record in the clock table this tag names.
    Process(ClockTag),
    /// A subject that has ended already (a terminated thread or process, or one with no clock): the timer fires in the call, by the rule of `subject_gone`.
    Gone,
}

/// One timer in the CPU list.
#[derive(Clone, Copy)]
pub struct CpuEnt {
    obj: ObjId,
    w: CpuWait,
}

/// One bucket of the CPU list: its entries, and the places promised to timers whose `timer_set` has planned and not yet synced (their room is made).
pub struct CpuBucket {
    ents: Vec<CpuEnt>,
    owed: usize,
}

impl CpuBucket {
    /// A bucket with room for `room` entries (made once, at boot).
    pub fn with_room(room: usize) -> CpuBucket {
        CpuBucket {
            ents: Vec::with_capacity(room),
            owed: 0,
        }
    }
}

/// The buckets the CPU list is split into (K19), by a hash of the subject.
pub const CPU_BUCKETS: usize = 64;
/// The room each bucket is made with at boot: the cap spread over the buckets, rounded up. A bucket that a skewed hash fills grows (by doubling, at a plan, a
/// point where the call can fail).
pub const CPU_BUCKET_ROOM: usize = MAX_CPU_TIMERS.div_ceil(CPU_BUCKETS);

/// What the CPU list needs from its locks: run `f` on bucket `bucket` (`< CPU_BUCKETS`) with its `CPUTIMERS` held. The kernel implements it with one
/// spinlock per bucket (class `Cputimers`, instance = the bucket); the host tests with mutexes (`kcore::stdcells::StdCpuLocks`). **Never two at once**: `f`
/// takes no bucket's lock, and the scheduler's alarm (`TT`, `RQ`) is written inside it.
pub trait CpuLocks: Send + Sync {
    /// Run `f` with the bucket locked.
    fn with(&self, bucket: usize, f: &mut dyn FnMut(&mut CpuBucket));
}

/// The bucket a subject's timers are in.
fn cpu_bucket_of(s: Subject) -> usize {
    let k = match s {
        Subject::Thread(t) => t,
        Subject::Process(tag) => u64::from(tag) ^ 0xA5A5_5A5A_C3C3_3C3C,
        Subject::None => 0,
    };
    // (the top bits of a multiplicative hash: neighbouring ids spread)
    (k.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 58) as usize % CPU_BUCKETS
}

/// The CPU list (OF2; K19, ORG2): the timers armed on a CPU clock, in [`CPU_BUCKETS`] buckets by their subject, each under its own `CPUTIMERS`, at most
/// [`MAX_CPU_TIMERS`] in all (a count admitted by compare-and-swap, so exact). Shared (an `Arc`): the registry's timer set and the timer interrupt hold it, so
/// a CPU expiry takes the buckets of the subjects whose alarms passed and no registry lock. Each subject's timers are all in its bucket, so its earliest
/// deadline is computed under that one lock and the scheduler's alarm written under it (two writers of one subject's alarm are ordered by its bucket).
pub struct CpuTimers {
    locks: Box<dyn CpuLocks>,
    /// Entries in the list plus the places promised ([`CpuPlan::owed`]).
    count: AtomicUsize,
}

impl CpuTimers {
    /// An empty list over `locks`.
    pub fn new(locks: Box<dyn CpuLocks>) -> CpuTimers {
        CpuTimers {
            locks,
            count: AtomicUsize::new(0),
        }
    }

    /// Entries and promised places (never more than [`MAX_CPU_TIMERS`] but for a sync that found no place promised).
    pub fn count(&self) -> usize {
        self.count.load(Ordering::SeqCst)
    }

    fn with(&self, b: usize, f: &mut dyn FnMut(&mut CpuBucket)) {
        self.locks.with(b % CPU_BUCKETS, f);
    }

    /// Take one of the [`MAX_CPU_TIMERS`] places.
    fn admit(&self) -> bool {
        let mut n = self.count.load(Ordering::SeqCst);
        loop {
            if n >= MAX_CPU_TIMERS {
                return false;
            }
            match self.count.compare_exchange(
                n,
                n.saturating_add(1),
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => return true,
                Err(m) => n = m,
            }
        }
    }

    fn unadmit(&self, k: usize) {
        self.count.fetch_sub(k, Ordering::SeqCst);
    }

    /// A place for a timer about to be armed on `sub`'s clock: counted, and room made in its bucket. QUOTA at the bound, NO_MEMORY if the bucket cannot grow.
    fn promise(&self, sub: Subject) -> Result<(), Status> {
        if !self.admit() {
            return Err(Status::Quota);
        }
        let mut ok = true;
        self.with(cpu_bucket_of(sub), &mut |b| {
            let need = b.ents.len().saturating_add(b.owed).saturating_add(1);
            if need > b.ents.capacity()
                && b.ents
                    .try_reserve(need.saturating_sub(b.ents.len()))
                    .is_err()
            {
                ok = false;
            } else {
                b.owed = b.owed.saturating_add(1);
            }
        });
        if ok {
            Ok(())
        } else {
            self.unadmit(1);
            Err(Status::NoMemory)
        }
    }

    /// Give back a place promised and not used.
    fn release(&self, sub: Subject) {
        self.with(cpu_bucket_of(sub), &mut |b| {
            b.owed = b.owed.saturating_sub(1);
        });
        self.unadmit(1);
    }

    /// The earliest deadline of `subject`'s timers that wait, given to the scheduler (a thread's record, a process's clock). The bucket is held.
    fn rearm(src: &dyn CpuSource, b: &CpuBucket, subject: Subject) {
        let at = b
            .ents
            .iter()
            .filter(|e| e.w.subject == subject)
            .map(|e| e.w.wait)
            .min()
            .unwrap_or(NEVER);
        match subject {
            Subject::Thread(t) => src.thread_alarm(t, at),
            Subject::Process(tag) => src.process_alarm(tag, at),
            Subject::None => {}
        }
    }

    /// Take `obj` out of `sub`'s bucket, if it is there, and give the subject its alarm again.
    fn leave(&self, src: Option<&dyn CpuSource>, obj: ObjId, sub: Subject) {
        let mut gone = false;
        self.with(cpu_bucket_of(sub), &mut |b| {
            if let Some(at) = b.ents.iter().position(|e| e.obj == obj) {
                let e = b.ents.swap_remove(at);
                gone = true;
                if let Some(src) = src {
                    Self::rearm(src, b, e.w.subject);
                }
            }
        });
        if gone {
            self.unadmit(1);
        }
    }

    /// After a change to timer `obj`, **made under its `OBJ`, which the caller still holds** (so two syncs of one timer are in the order of its changes: the
    /// body and the list are one step, P17 closed): `old` the subject its record was under before the change (`None`: none), `new` what it is now
    /// ([`Timer::cpu_wait`]). The record leaves the old subject's bucket if the subject changed or the timer is no longer armed, and is updated in the new one's;
    /// **only a `timer_set` (`plan`) puts a record in**, using the place the plan promised (or, if the cap refused it to a timer that was listed, one counted
    /// now). The subjects whose timers changed are given their alarms again. False if `new` could not be listed (the subject has ended since the plan, or a
    /// bucket could not grow): the caller then fires the timer as the end of a subject does ([`Timer::raise_gone`]).
    fn sync(
        &self,
        src: Option<&dyn CpuSource>,
        obj: ObjId,
        old: Option<Subject>,
        new: Option<CpuWait>,
        plan: Option<&CpuPlan>,
    ) -> bool {
        if let Some(os) = old {
            if new.map(|w| w.subject) != Some(os) {
                self.leave(src, obj, os);
            }
        }
        let mut used = false;
        let mut ok = true;
        if let Some(w) = new {
            ok = false;
            self.with(cpu_bucket_of(w.subject), &mut |b| {
                // (a subject the scheduler no longer has takes no record: nothing would ever pop it. Looked at under the bucket, as the expiry's scan does, so
                // the end of a subject that empties the bucket cannot fall between the look and the push)
                let ended = plan.is_some() && src.is_some_and(|s| cpu_of(s, w.subject).is_none());
                if let Some(e) = b.ents.iter_mut().find(|e| e.obj == obj) {
                    e.w = w;
                    ok = true;
                } else if plan.is_some() && !ended {
                    if plan.is_some_and(|p| p.owes && p.sub == w.subject) {
                        b.ents.push(CpuEnt { obj, w });
                        b.owed = b.owed.saturating_sub(1);
                        used = true;
                        ok = true;
                    } else if b.ents.len().saturating_add(b.owed) < b.ents.capacity()
                        && self.admit()
                    {
                        // (a listed timer the cap refused a place: it keeps the one it had, admitted again now that a tick took its record out; room in the bucket that
                        // no other plan has promised, so the push never grows it)
                        b.ents.push(CpuEnt { obj, w });
                        ok = true;
                    }
                }
                if let Some(src) = src {
                    Self::rearm(src, b, w.subject);
                }
            });
        }
        if let Some(p) = plan.filter(|p| p.owes) {
            if !used {
                self.release(p.sub);
            }
        }
        ok
    }

    /// The first step of a CPU expiry for the buckets `hits` names (every bucket if it names none): the timers whose subject's clock has reached their
    /// deadline, or whose subject is gone, are popped (their wait goes to [`NEVER`] until the raise syncs them), at most `out.len()` in all. One bucket at a time.
    fn expire(
        &self,
        src: &dyn CpuSource,
        hits: crate::cpuclock::CpuHits,
        out: &mut [Option<Popped>],
    ) -> usize {
        let mut n = 0usize;
        let mut done = [usize::MAX; 3];
        let mut ndone = 0usize;
        if hits.scan_all() {
            for bucket in 0..CPU_BUCKETS {
                if n >= out.len() {
                    break;
                }
                self.scan(src, bucket, out, &mut n);
            }
            return n;
        }
        for s in hits.subjects() {
            #[cfg(feature = "fault-cpu-tick-thread-only")]
            if !matches!(s, Subject::Thread(_)) {
                continue; // negative control: a process's alarm is never looked at
            }
            let bucket = cpu_bucket_of(s);
            if n >= out.len() || done.iter().take(ndone).any(|&d| d == bucket) {
                continue;
            }
            if let Some(d) = done.get_mut(ndone) {
                *d = bucket;
                ndone = ndone.saturating_add(1);
            }
            self.scan(src, bucket, out, &mut n);
        }
        n
    }

    /// One bucket's part of an expiry: its due timers are named in `out` from index `*n`.
    fn scan(&self, src: &dyn CpuSource, bucket: usize, out: &mut [Option<Popped>], n: &mut usize) {
        self.with(bucket, &mut |b| {
            for e in b.ents.iter_mut() {
                if *n >= out.len() {
                    break;
                }
                let now = cpu_of(src, e.w.subject);
                // (a record already popped waits for its raise, unless its subject has ended: that one is named again until the raise takes it out)
                if e.w.wait == NEVER && now.is_some() {
                    continue;
                }
                if now.is_some_and(|now| e.w.wait > now) {
                    continue;
                }
                e.w.wait = NEVER;
                if let Some(o) = out.get_mut(*n) {
                    *o = Some(Popped {
                        obj: e.obj,
                        gen: e.w.gen,
                        gone: now.is_none(),
                    });
                }
                *n = n.saturating_add(1);
            }
        });
    }

    /// The subject has ended: its timers leave its bucket and are named in `out` (at most `out.len()`), each to fire once now and be disarmed.
    fn gone(
        &self,
        src: Option<&dyn CpuSource>,
        subject: Subject,
        out: &mut [Option<Popped>],
    ) -> usize {
        let mut n = 0usize;
        let mut removed = 0usize;
        self.with(cpu_bucket_of(subject), &mut |b| {
            n = 0;
            removed = 0;
            let mut i = 0;
            while n < out.len() {
                let Some(e) = b.ents.get(i).copied() else {
                    break;
                };
                if e.w.subject != subject {
                    i = i.saturating_add(1);
                    continue;
                }
                b.ents.swap_remove(i);
                removed = removed.saturating_add(1);
                if let Some(o) = out.get_mut(n) {
                    *o = Some(Popped {
                        obj: e.obj,
                        gen: e.w.gen,
                        gone: true,
                    });
                }
                n = n.saturating_add(1);
            }
            if n < out.len() {
                // (the subject has no timer left: a process's clock keeps no alarm; a thread's record is gone or about to be)
                if let (Subject::Process(tag), Some(src)) = (subject, src) {
                    src.process_alarm(tag, NEVER);
                }
            }
        });
        self.unadmit(removed);
        n
    }

    /// What the list keeps of `obj` (the audit; looks in every bucket).
    fn entry(&self, obj: ObjId) -> Option<CpuWait> {
        let mut r = None;
        for bucket in 0..CPU_BUCKETS {
            self.with(bucket, &mut |b| {
                if let Some(e) = b.ents.iter().find(|e| e.obj == obj) {
                    r = Some(e.w);
                }
            });
        }
        r
    }

    /// The list's own invariants at rest: each record in the bucket its subject hashes to, none twice, and the count the entries plus the promised places.
    fn audit(&self) -> Result<(), alloc::string::String> {
        let mut total = 0usize;
        let mut seen: Vec<ObjId> = Vec::new();
        let mut err = None;
        for bucket in 0..CPU_BUCKETS {
            self.with(bucket, &mut |b| {
                total = total.saturating_add(b.ents.len()).saturating_add(b.owed);
                for e in &b.ents {
                    if cpu_bucket_of(e.w.subject) != bucket {
                        err = Some(alloc::format!("timer {:?} is in bucket {bucket}", e.obj));
                    }
                    if seen.contains(&e.obj) {
                        err = Some(alloc::format!("timer {:?} is in the CPU list twice", e.obj));
                    }
                    seen.push(e.obj);
                }
            });
        }
        if let Some(e) = err {
            return Err(e);
        }
        if total != self.count() {
            return Err(alloc::format!(
                "{total} CPU list records and places, counted {}",
                self.count()
            ));
        }
        if total > MAX_CPU_TIMERS {
            return Err(alloc::format!("{total} CPU timers"));
        }
        Ok(())
    }
}

/// The CPU time of a subject now, if the scheduler still has it.
fn cpu_of(src: &dyn CpuSource, subject: Subject) -> Option<u64> {
    match subject {
        Subject::Thread(t) => src.thread_cpu(t),
        Subject::Process(tag) => src.process_cpu(tag),
        Subject::None => None,
    }
}

/// The registry's part of the timers (`Registry::timers`): its share of the queues, and its share of the CPU list (OF2).
pub struct TimerSet {
    queues: Option<Arc<Queues>>,
    /// The timers armed on a CPU clock (OF2), at most [`MAX_CPU_TIMERS`]: shared with the timer interrupt (K19).
    cpu: Option<Arc<CpuTimers>>,
    /// The scheduler as the CPU clocks' source (the kernel, once, at boot; the tests give theirs).
    src: Option<&'static dyn CpuSource>,
}

impl Default for TimerSet {
    fn default() -> Self {
        TimerSet::new()
    }
}

/// The queues a new table starts with: in a host test build (feature `std-cells`), one hart's over the standard mutexes; in the kernel none, until it gives
/// its own (`set_queues`, at boot).
fn first_queues() -> Option<Arc<Queues>> {
    #[cfg(feature = "std-cells")]
    {
        Some(Arc::new(Queues::new(Box::new(
            crate::stdcells::StdQueues::new(1),
        ))))
    }
    #[cfg(not(feature = "std-cells"))]
    {
        None
    }
}

/// The CPU list a new table starts with: in a host test build, over the standard mutexes; in the kernel none until it gives its own (`set_cpu_timers`).
fn first_cpu() -> Option<Arc<CpuTimers>> {
    #[cfg(feature = "std-cells")]
    {
        Some(Arc::new(CpuTimers::new(Box::new(
            crate::stdcells::StdCpuLocks::new(),
        ))))
    }
    #[cfg(not(feature = "std-cells"))]
    {
        None
    }
}

impl TimerSet {
    /// An empty table.
    pub fn new() -> TimerSet {
        TimerSet {
            queues: first_queues(),
            cpu: first_cpu(),
            src: None,
        }
    }

    /// Give the table its queues (the kernel, once, at boot, over its `TIMERQ` locks). INVALID_ARGS once a timer exists (nothing changes then).
    pub fn set_queues(&mut self, qs: Arc<Queues>) -> Result<(), Status> {
        if self.live() != 0 {
            return Err(Status::InvalidArgs);
        }
        self.queues = Some(qs);
        Ok(())
    }

    /// Give the table the CPU list the timer interrupt shares (the kernel, once, at boot, over its `CPUTIMERS` locks).
    pub fn set_cpu_timers(&mut self, c: Arc<CpuTimers>) {
        self.cpu = Some(c);
    }

    /// The CPU list (`None` before the kernel gave it).
    pub fn cpu_timers(&self) -> Option<&Arc<CpuTimers>> {
        self.cpu.as_ref()
    }

    /// The host tests' queues for `harts` harts (at least 1, at most [`MAX_HARTS`]), over the standard mutexes: before any timer is made.
    #[cfg(feature = "std-cells")]
    pub fn set_harts(&mut self, harts: usize) -> Result<(), Status> {
        let harts = harts.clamp(1, MAX_HARTS);
        self.set_queues(Arc::new(Queues::new(Box::new(
            crate::stdcells::StdQueues::new(harts),
        ))))
    }

    /// The queues (`None` before the kernel gave them).
    pub fn queues(&self) -> Option<&Arc<Queues>> {
        self.queues.as_ref()
    }

    /// The harts the table serves.
    pub fn harts(&self) -> usize {
        self.queues.as_ref().map_or(1, |q| q.harts())
    }

    /// Timers that exist.
    pub fn live(&self) -> usize {
        self.queues.as_ref().map_or(0, |q| q.live())
    }

    /// Give the table the scheduler's CPU clocks (the kernel, once, at boot; without it a timer on a CPU clock is INVALID_ARGS).
    pub fn set_cpu_source(&mut self, src: &'static dyn CpuSource) {
        self.src = Some(src);
    }

    /// Timers armed on a CPU clock.
    pub fn cpu_armed(&self) -> usize {
        self.cpu.as_ref().map_or(0, |c| c.count())
    }

    /// Room for a new timer (`Queues::reserve_one`); NO_MEMORY without queues.
    pub fn reserve(&self) -> Result<(), Status> {
        self.queues.as_ref().ok_or(Status::NoMemory)?.reserve_one()
    }

    /// A reservation that made no timer is given back.
    pub fn unreserve(&self) {
        if let Some(q) = &self.queues {
            q.uncount();
        }
    }

    /// The timer `obj` (whose body is `t`, taken out of the registry) is destroyed: it leaves the CPU list and its queue, and its room is given back. Nothing
    /// allocates. A pop that named it finds no object to raise.
    pub fn destroy(&self, obj: ObjId, t: &Timer) {
        self.cpu_sync_snapshot(obj, t.cpu_wait().map(|w| w.subject), None, None);
        if let Some(q) = &self.queues {
            t.destroy(q, obj);
        }
    }

    // ---- OF2: timers on the CPU clock of a thread or of a process

    /// After a change to timer `obj`, **under its `OBJ`, still held** (see `CpuTimers::sync`): `old` the subject its CPU record was under before the change (its [`Timer::cpu_wait`] then),
    /// `new` what it is after. The record follows (in while it is armed on a CPU clock, out otherwise), and the subjects whose timers changed are given their
    /// alarms again. `plan`: the `cpu_plan` of a `timer_set` that promised a place. One bucket's lock at a time.
    ///
    /// The new state is read from the body `t` itself: a caller can only hold `&Timer` while it holds the timer's `OBJ`, so the sync cannot be made from a
    /// snapshot after the lock is let go.
    pub fn cpu_sync(
        &self,
        obj: ObjId,
        old: Option<Subject>,
        t: &Timer,
        plan: Option<&CpuPlan>,
    ) -> bool {
        self.cpu_sync_snapshot(obj, old, t.cpu_wait(), plan)
    }

    /// `cpu_sync` from a value read earlier. **Only for a destruction (no body is left) and for the models that show what a sync after the lock costs**
    /// (`kcore/tests/cpu_list_model.rs`): a path of the kernel uses [`TimerSet::cpu_sync`].
    #[doc(hidden)]
    pub fn cpu_sync_snapshot(
        &self,
        obj: ObjId,
        old: Option<Subject>,
        new: Option<CpuWait>,
        plan: Option<&CpuPlan>,
    ) -> bool {
        self.cpu
            .as_ref()
            .is_none_or(|c| c.sync(self.src, obj, old, new, plan))
    }

    /// A place a plan promised is given back (the call that planned it found no timer to change).
    pub fn cpu_release(&self, plan: &CpuPlan) {
        if let (true, Some(c)) = (plan.owes, &self.cpu) {
            c.release(plan.sub);
        }
    }

    /// The timer `obj` is gone (its object was destroyed while an expiry had popped it): its record, if the list still has it, is taken out, looking in every bucket
    /// (a rare path: a destruction's own sync usually did it).
    pub fn cpu_forget(&self, obj: ObjId) {
        let Some(c) = &self.cpu else { return };
        for bucket in 0..CPU_BUCKETS {
            let mut gone = false;
            c.with(bucket, &mut |b| {
                if let Some(at) = b.ents.iter().position(|e| e.obj == obj) {
                    let e = b.ents.swap_remove(at);
                    gone = true;
                    if let Some(src) = self.src {
                        CpuTimers::rearm(src, b, e.w.subject);
                    }
                }
            });
            if gone {
                c.unadmit(1);
                return;
            }
        }
    }

    /// `timer_set` on a CPU clock, before the timer `obj` changes: the deadline is **absolute CPU time of the subject** (what `object_get_info` shows as the
    /// subject's `cpu_ns`). Works out whether the subject's clock has reached it (a subject that has ended counts as reached: the rule of `subject_gone`), and
    /// whether the timer will wait in the CPU list, and if so (and `listed` is false: it holds no place yet) takes a place for it. INVALID_ARGS without a CPU
    /// source or for a clock that is not a CPU clock; QUOTA when [`MAX_CPU_TIMERS`] timers are armed already and this one would be one more; NO_MEMORY if the
    /// subject's bucket cannot grow. Nothing else changes. The place is used or given back by the `cpu_sync` that follows (`plan`).
    pub fn cpu_plan(
        &self,
        obj: ObjId,
        spec: Spec,
        subject: CpuSubject,
        listed: bool,
    ) -> Result<CpuPlan, Status> {
        let _ = obj;
        let (Some(src), Some(cpu)) = (self.src, self.cpu.as_ref()) else {
            return Err(Status::InvalidArgs);
        };
        if spec.clock == abi::timer::CLOCK_MONOTONIC {
            return Err(Status::InvalidArgs);
        }
        let sub = match subject {
            CpuSubject::Thread(t) => Subject::Thread(t),
            CpuSubject::Process(tag) => Subject::Process(tag),
            CpuSubject::Gone => Subject::None,
        };
        // (the clock is read before anything changes: a deadline that is reached, or a subject that is gone, takes no place in the list, so the bound does not
        // refuse it)
        let now = (spec.deadline != NEVER).then(|| {
            src.sync();
            cpu_of(src, sub)
        });
        let reached = now.is_some_and(|n| n.is_none_or(|n| spec.deadline <= n));
        // (a periodic timer on a live subject whose deadline is reached fires now and stays armed: it keeps its place and its next periods, as on the monotonic clock)
        let keeps = reached && spec.period != 0 && now.is_some_and(|n| n.is_some());
        let waits = spec.deadline != NEVER && (!reached || keeps);
        // (a place is promised whenever the timer will wait: the sync gives it back if the timer's record is in the list already. The cap refusing one to a
        // timer that was listed a moment ago is not an error: it keeps the place it had)
        let mut owes = false;
        if waits {
            match cpu.promise(sub) {
                Ok(()) => owes = true,
                Err(Status::Quota) if listed => {}
                Err(e) => return Err(e),
            }
        }
        Ok(CpuPlan {
            sub,
            reached,
            keeps,
            owes,
        })
    }

    /// The first step of a CPU expiry (a hart whose charge found CPU clocks at their alarms, OF2): the timers whose subject's clock has reached their deadline,
    /// or whose subject is gone, are popped (their wait goes to [`NEVER`] until the raise syncs them), at most `out.len()` (KW1), and named in `out`. Only the
    /// buckets `hits` names are taken, one at a time (all of them if it names none). Returns how many; a full batch means more may be due (the caller raises the
    /// hart's hit again). The second step is [`Timer::raise_cpu`] under each timer's `OBJ`, then `cpu_sync`. Allocates nothing.
    pub fn expire_cpu(&self, hits: crate::cpuclock::CpuHits, out: &mut [Option<Popped>]) -> usize {
        match (self.src, &self.cpu) {
            (Some(src), Some(c)) => c.expire(src, hits, out),
            _ => 0,
        }
    }

    /// The subject has ended (a thread's last switch, a process's end): every timer set on it leaves the CPU list and is named in `out`, at most `out.len()`
    /// of them, to fire once now and be disarmed ([`Timer::raise_gone`]). Returns how many; **a full `out` means more may remain**: call again. This is the one
    /// rule for a subject that goes away: a waiter on the timer wakes, and the timer never fires again (no more CPU time can pass). Bounded by `out.len()`;
    /// allocates nothing; takes the subject's bucket alone.
    pub fn subject_gone(&self, subject: Subject, out: &mut [Option<Popped>]) -> usize {
        self.cpu
            .as_ref()
            .map_or(0, |c| c.gone(self.src, subject, out))
    }

    /// The time timer `t`'s own clock shows now: `mono` for the monotonic clock, the subject's CPU time for a CPU clock (with the accounts brought up to date).
    pub fn clock_time(&self, t: &Timer, mono: u64) -> u64 {
        if t.clock == abi::timer::CLOCK_MONOTONIC {
            return mono;
        }
        if let Some(src) = self.src {
            src.sync();
        }
        // (a timer whose subject has ended is not armed: nothing reads the time of its clock)
        self.src.and_then(|src| cpu_of(src, t.subject)).unwrap_or(0)
    }

    /// What the CPU list keeps of `obj` (the audit).
    pub fn cpu_entry(&self, obj: ObjId) -> Option<CpuWait> {
        self.cpu.as_ref()?.entry(obj)
    }

    /// The table's own invariants: the queues' (`Queues::audit`), and the CPU list's bound and that it names each timer once. (That each timer's entry and
    /// CPU-list record agree with its body is `kcore::ipc::timers_audit`, which walks the objects.)
    pub fn audit(&self) -> Result<(), alloc::string::String> {
        if let Some(q) = &self.queues {
            q.audit()?;
        }
        if let Some(c) = &self.cpu {
            c.audit()?;
        }
        Ok(())
    }
}
