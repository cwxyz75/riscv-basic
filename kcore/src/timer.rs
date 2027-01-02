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
//! **Wall-clock timers (D41, CLK1).** A timer armed on a clock object (`CLOCK_WALL`) keeps the **wall** deadline and period and the clock's name
//! ([`ClockRef`]: no reference to the object), and its entry's key is the monotonic time the clock's setting gives for that deadline. The setting is read
//! from the clock's cell (`kcore::wallclock`, no lock) **inside the `TIMERQ` hold** that writes the key, and kept beside the deadline: when the clock
//! object ends the timer goes on by the last one it read. `clock_set` publishes the new setting and then turns every timer on the clock, a slice of one
//! hart's entries at a time ([`Queues::wall_slice`], [`Timer::turn`]): an entry queued after that hart's slice was queued with the new setting, and one
//! queued before it is found by the slice. Whether the time has come is decided again under the timer's `OBJ`, from the cell ([`Timer::raise`]).
//!
//! **CPU-clock timers (OF2)** have no wall-clock key (their entry's key is [`NEVER`]): the scheduler's alarm finds them through the CPU list
//! ([`CpuTimers`]), records that mirror each one's subject, deadline and generation, in [`CPU_BUCKETS`] buckets by subject, each under its own `CPUTIMERS`. **There is
//! no count of them** (KLIM2, OD407): each timer pays for its three places in its bucket as kernel bytes of its job from its creation ([`record_bytes`]), and a
//! bucket indexes them by subject and deadline (`CpuBucket`), so a subject's earliest deadline and the timers due are searches, not walks. A record is changed
//! inside the hold of its timer's `OBJ`, so it follows the body; the timer interrupt takes only the buckets of the subjects whose alarms passed (ORG2, K19), and a
//! hit that names no subject walks the subjects a budget at a time ([`SCAN_SUBJECTS`]).
//!
//! **Work per call is bounded** (KW1): `pop` takes at most a batch ([`BATCH`]); the rest stay due, the hart's hint says "now", and the next interrupt
//! takes the next batch. A move takes a budget of entries. A CPU expiry's work is at most `BATCH + SCAN_SUBJECTS` searches of a bucket, however many timers wait.

use crate::chunkvec::ChunkVec;
pub use crate::cpuclock::{ClockTag, CpuSource, Subject};
use crate::fmap::{self, FMap, NoMem};
use crate::object::ObjId;
use crate::sync::{AtomicU64, AtomicUsize, Ordering};
use crate::wallclock::{ClockChunk, ClockRef, Setting};
use abi::status::Status;
use alloc::boxed::Box;
use alloc::sync::Arc;
use core::ops::Bound;
use falloc::Reserved;

/// The most harts (OD279): the hints and the queues are sized from the machine's count, not from this.
pub use crate::harts::MAX_HARTS;
/// A time that never comes: an unarmed or already signalled timer's key, and a `timer_set` deadline that disarms.
pub const NEVER: u64 = u64::MAX;
/// The most timers one `pop` takes (KW1: a storm is taken in batches).
pub const BATCH: usize = 16;
/// The entry of "no entry".
const NO_ENT: u32 = u32::MAX;
/// The most entries one [`Queues::wall_slice`] looks at in one `TIMERQ` hold (KW1); it also stops when its batch is full.
pub const WALL_SCAN: u32 = 64;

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
    /// What a timer armed on a clock object keeps beside its wall deadline (`clock` is `CLOCK_WALL`).
    wall: Option<Wall>,
}

/// A timer's arming on a clock object (CLK1).
#[derive(Clone, Copy, Debug)]
struct Wall {
    clock: ClockRef,
    /// The clock's setting as this timer last read it: what its key was worked out from.
    setting: Setting,
    /// `CANCEL_ON_SET`: a step is told to the next taker.
    cancel_on_set: bool,
    /// The clock's count of steps this timer has answered for.
    seen: u64,
    /// A step waits to be taken: the signal is up for it.
    cancel_due: bool,
}

/// What an entry of a hart's queue says of its timer, worked out inside the `TIMERQ` hold that writes it.
#[derive(Clone, Copy)]
struct Keys {
    gen: u64,
    soft: u64,
    hard: u64,
    /// The clock the timer is armed on ([`ClockRef::word`]; 0: none).
    wall: u64,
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
            slack,
            hart: u32::try_from(hart).unwrap_or(0),
            ent: NO_ENT,
            gen: 0,
            wall: None,
        }
    }

    /// The monotonic time at which the deadline passes, by the setting this timer last read (a wall deadline stays the deadline; only this is converted,
    /// always from it, so nothing is converted twice).
    fn due_mono(&self) -> u64 {
        match self.wall {
            Some(w) => w
                .setting
                .params
                .mono_of(self.deadline)
                .min(NEVER.saturating_sub(1)),
            None => self.deadline,
        }
    }

    /// The hard expiry that orders the heap: [`NEVER`] for a timer that is not waiting for its deadline (a timer on a CPU clock has no wall-clock expiry:
    /// the scheduler's alarm finds it, `TimerSet::expire_cpu`).
    fn key(&self) -> u64 {
        if self.armed && !self.pending && !self.on_cpu_clock() {
            // (no maximum on a slack, T363: the sum saturates, and stays below `NEVER`, which means "not waiting": a deadline is below it, since `NEVER` disarms)
            self.due_mono()
                .saturating_add(self.slack)
                .min(NEVER.saturating_sub(1))
        } else {
            NEVER
        }
    }

    /// The soft expiry beside the key.
    fn soft(&self) -> u64 {
        if self.key() == NEVER {
            NEVER
        } else {
            self.due_mono()
        }
    }

    /// The entry's words, reading the clock's setting first. Called **inside the `TIMERQ` hold** that writes them. A step the timer has not answered,
    /// on a timer set with `CANCEL_ON_SET`, raises its signal here.
    fn keys(&mut self, qs: &Queues) -> Keys {
        if let Some(w) = self.wall.as_mut() {
            if let Some(now) = qs.clock_read(w.clock) {
                if now.version >= w.setting.version {
                    w.setting = now;
                }
            }
            if w.cancel_on_set && w.setting.params.generation != w.seen {
                w.cancel_due = true;
            }
        }
        Keys {
            gen: self.gen,
            soft: self.soft(),
            hard: self.key(),
            wall: self.wall.map_or(0, |w| w.clock.word()),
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

    /// Is the signal up (an expiry seen and not taken, or a step not taken)? What the object's signal word shows.
    pub fn signaled(&self) -> bool {
        self.pending || self.cancel_due()
    }

    /// A step waits for the next taker (`CANCEL_ON_SET`). A change that raises it asserts the signal, up or not.
    pub fn cancel_due(&self) -> bool {
        self.wall.is_some_and(|w| w.cancel_due)
    }

    /// The timer's own time at monotonic time `mono`, if it is armed on a clock object.
    pub fn wall_time(&self, mono: u64) -> Option<u64> {
        self.wall.map(|w| w.setting.params.wall(mono))
    }

    /// The clock the timer is armed on.
    pub fn clock_ref(&self) -> Option<ClockRef> {
        self.wall.map(|w| w.clock)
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
        let (h, e) = qs.enter(self.hart(), obj, || Keys {
            gen: self.gen,
            soft: NEVER,
            hard: NEVER,
            wall: 0,
        });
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
            let (h, e) = qs.enter(to, obj, || self.keys(qs));
            self.hart = h as u32;
            self.ent = e;
        } else {
            let (hart, ent) = (self.hart(), self.ent);
            qs.rekey(hart, ent, obj, || self.keys(qs));
        }
    }

    /// `timer_set` on the monotonic clock: replace whatever the timer was doing, in one step: the signal and the count are cleared, the new deadline and period
    /// are armed on `hart` (a deadline at or before `now` fires at once). Returns whether the signal changed (it was up and is down, or it is up now). The
    /// caller takes the timer out of the CPU list (`TimerSet::cpu_sync`).
    pub fn set(&mut self, qs: &Queues, obj: ObjId, hart: usize, now: u64, spec: Spec) -> bool {
        let before = self.signaled();
        self.wall = None;
        self.clock = spec.clock;
        self.subject = Subject::None;
        self.deadline = spec.deadline;
        self.period = spec.period;
        if let Some(sl) = spec.slack {
            self.slack = sl;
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

    /// `timer_set` on a clock object (CLK1), at monotonic time `mono`: as [`Timer::set`], with `deadline` and `period` wall times on `clock`. Returns
    /// whether the signal changed, and **the cancelled answer**: the timer was set with `CANCEL_ON_SET`, its clock has stepped, nobody has taken that,
    /// and this set has the flag too.
    #[allow(clippy::too_many_arguments)] // INVARIANT: one call's arguments
    pub fn set_wall(
        &mut self,
        qs: &Queues,
        obj: ObjId,
        hart: usize,
        mono: u64,
        spec: Spec,
        clock: ClockRef,
        last: Setting,
        cancel_on_set: bool,
    ) -> (bool, bool) {
        let before = self.signaled();
        let cancelled = cancel_on_set && self.step_unanswered(qs);
        // (the clock object may end under the call, retiring its cell: then it says what it last said when the caller looked, `last`)
        let setting = qs.clock_read(clock).unwrap_or(last);
        self.clock = abi::timer::CLOCK_WALL;
        self.subject = Subject::None;
        self.deadline = spec.deadline;
        self.period = spec.period;
        if let Some(sl) = spec.slack {
            self.slack = sl;
        }
        self.armed = spec.deadline != NEVER;
        self.pending = false;
        self.wall = Some(Wall {
            clock,
            setting,
            cancel_on_set,
            seen: setting.params.generation,
            cancel_due: false,
        });
        if self.armed && self.deadline <= setting.params.wall(mono) {
            self.fire();
        }
        let fired = self.pending;
        self.place(qs, obj, Some(hart));
        (before || fired || self.cancel_due(), cancelled)
    }

    /// Has the clock stepped since this `CANCEL_ON_SET` timer last answered for it?
    fn step_unanswered(&self, qs: &Queues) -> bool {
        self.wall.is_some_and(|w| {
            let now = qs.clock_read(w.clock).unwrap_or(w.setting);
            w.cancel_on_set && now.params.generation != w.seen
        })
    }

    /// `timer_take`'s cancelled answer: if the clock of a `CANCEL_ON_SET` timer has stepped since it last answered, it answers now (once, for every step
    /// so far), the timer stays set and an untaken expiry stays. Whether it did.
    pub fn take_cancelled(&mut self, qs: &Queues, obj: ObjId) -> bool {
        if !self.step_unanswered(qs) {
            return false;
        }
        if let Some(w) = self.wall.as_mut() {
            w.seen = qs
                .clock_read(w.clock)
                .unwrap_or(w.setting)
                .params
                .generation;
            w.cancel_due = false;
        }
        self.place(qs, obj, None);
        true
    }

    /// `clock_set`'s change of one timer of clock `at`, at monotonic time `mono`, under its `OBJ`: keyed by the new setting, fired at once if its wall
    /// time has passed, its signal raised for a step it is to be told of. Returns whether its signal was asserted. A timer no longer on the clock is left.
    pub fn turn(
        &mut self,
        qs: &Queues,
        obj: ObjId,
        at: ClockRef,
        published: Setting,
        mono: u64,
    ) -> bool {
        if self.clock_ref() != Some(at) {
            return false;
        }
        let told = self.cancel_due();
        // (what this `clock_set` published: kept if the clock object has ended and its cell reads nothing; a later publish is newer and stays)
        if let Some(w) = self.wall.as_mut() {
            if published.version >= w.setting.version {
                w.setting = published;
            }
        }
        self.place(qs, obj, None);
        let mut up = !told && self.cancel_due();
        if self.armed && !self.pending && self.due_mono() <= mono {
            self.fire();
            self.place(qs, obj, None);
            up = true;
        }
        up
    }

    /// `timer_cancel`: disarm, clear the signal and the count. Returns whether the signal changed.
    pub fn cancel(&mut self, qs: &Queues, obj: ObjId) -> bool {
        let was = self.signaled();
        self.wall = None;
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
        // (a wall timer: asked of the clock as it is now, which a `clock_set` that has not reached this timer yet may have changed)
        let early = match self.wall {
            Some(w) => {
                let set = qs.clock_read(w.clock).unwrap_or(w.setting);
                set.params.wall(now) < self.deadline
            }
            None => self.deadline > now,
        };
        if early {
            // (a monotonic timer: not possible for an entry popped at `now` with this generation; should it be, the entry is put back, keyed as the timer is)
            let told = self.cancel_due();
            self.place(qs, obj, None);
            return !told && self.cancel_due();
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
        let before = self.signaled();
        self.wall = None;
        self.clock = spec.clock;
        self.subject = plan.sub;
        self.deadline = spec.deadline;
        self.period = spec.period;
        if let Some(sl) = spec.slack {
            self.slack = sl;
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
        matches!(
            self.clock,
            abi::timer::CLOCK_THREAD_CPU | abi::timer::CLOCK_PROCESS_CPU
        )
    }

    /// What the CPU list keeps of the timer: `Some` while it is armed on a CPU clock.
    pub fn cpu_wait(&self) -> Option<CpuWait> {
        (self.on_cpu_clock() && self.armed).then_some(CpuWait {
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
    /// For the CPU list: the bucket the record was in (`cpu_forget` looks there alone). 0 for a monotonic timer's.
    pub bucket: u8,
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
    /// The clock of a wall timer ([`ClockRef::word`]; 0: none): what `clock_set` looks for.
    wall: u64,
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
        wall: 0,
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
    fn enter(&mut self, obj: ObjId, k: Keys) -> u32 {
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
            self.ents.try_push(Ent::EMPTY).reserved();
            i
        };
        let pos = self.heap.len();
        debug_assert!(pos < self.heap.capacity(), "a timer heap with no room");
        if let Some(e) = self.ents.get_mut(i as usize) {
            *e = Ent {
                live: true,
                obj: Some(obj),
                gen: k.gen,
                soft: k.soft,
                hard: k.hard,
                pos: u32::try_from(pos).unwrap_or(u32::MAX),
                next_free: NO_ENT,
                wall: k.wall,
            };
        }
        self.heap.try_push(i).reserved();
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

    fn rekey(&mut self, i: u32, obj: ObjId, k: Keys) {
        if self.own(i, obj).is_none() {
            return;
        }
        if let Some(e) = self.ents.get_mut(i as usize) {
            e.gen = k.gen;
            e.soft = k.soft;
            e.hard = k.hard;
            e.wall = k.wall;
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
                bucket: 0,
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
    /// The length of the directory of the clocks' chunks (`wallclock::chunks_for` the live-objects backstop).
    fn clock_chunks(&self) -> usize;
    /// Chunk `i` of the clocks' cells (`i < clock_chunks()`), if it has been made. Read with no lock.
    fn clock_chunk(&self, i: usize) -> Option<&ClockChunk>;
    /// Chunk `i`, made now if it was not (`None`: no memory). Once made it stays where it is for as long as the queues live.
    fn clock_chunk_or_make(&self, i: usize) -> Option<&ClockChunk>;
}

/// The timers' queues, one per hart, each under its own `TIMERQ`, and the hints the tick reads without a lock. Shared (an `Arc`): the registry holds one
/// share and the kernel's tick another, so that the first step of an expiry takes no lock but its hart's `TIMERQ`.
pub struct Queues {
    locks: Box<dyn QueueLocks>,
    hints: Hints,
    /// Timers that exist or are being made: every hart keeps room for an entry of each (`reserve_one`, `uncount`).
    counted: AtomicUsize,
    /// Where `clock_new` starts looking: no chunk below it has a free cell. The chunk in the low half; the high half counts the cells retired, so a
    /// search that raced one does not move the mark past it.
    clock_low: AtomicU64,
}

impl Queues {
    /// Queues over `locks`, with no timer and no room.
    pub fn new(locks: Box<dyn QueueLocks>) -> Queues {
        let harts = locks.harts().max(1);
        Queues {
            locks,
            hints: Hints::new(harts),
            counted: AtomicUsize::new(0),
            clock_low: AtomicU64::new(0),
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

    /// A new entry of `obj` on `hart`, its words worked out under that hart's `TIMERQ`: the hart it went to and its index.
    fn enter(&self, hart: usize, obj: ObjId, keys: impl FnOnce() -> Keys) -> (usize, u32) {
        let h = self.ix(hart);
        let e = self.on(h, |q| q.enter(obj, keys())).unwrap_or(NO_ENT);
        (h, e)
    }

    /// `obj`'s entry `ent` on `hart` leaves its queue; what it held.
    fn leave(&self, hart: usize, ent: u32, obj: ObjId) -> Option<Keys> {
        self.on(hart, |q| q.leave(ent, obj))
            .flatten()
            .map(|e| Keys {
                gen: e.gen,
                soft: e.soft,
                hard: e.hard,
                wall: e.wall,
            })
    }

    fn rekey(&self, hart: usize, ent: u32, obj: ObjId, keys: impl FnOnce() -> Keys) {
        self.on(hart, |q| q.rekey(ent, obj, keys()));
    }

    /// A new clock's cell, its setting 0 (no lock; NO_MEMORY when a chunk cannot be made, or every cell of every chunk has an owner).
    pub fn clock_new(&self) -> Result<ClockRef, Status> {
        // (each turn returns, moves the mark up, or saw another move it. A retire brings the mark down to its chunk, so a search can walk the full chunks
        // above that one again: a load or two for each 64 live clocks, at most)
        loop {
            let low = self.clock_low.load(Ordering::Acquire);
            let c = low as u32 as usize;
            if c >= self.locks.clock_chunks() {
                return Err(Status::NoMemory);
            }
            let chunk = self.locks.clock_chunk_or_make(c).ok_or(Status::NoMemory)?;
            if let Some(at) = chunk.take(c) {
                return Ok(at);
            }
            // (refused if a cell was retired or another searcher moved the mark since it was read: look again)
            let _ = self.clock_low.compare_exchange(
                low,
                low.wrapping_add(1),
                Ordering::AcqRel,
                Ordering::Acquire,
            );
        }
    }

    /// The chunks of clocks' cells made so far (the tests' look).
    #[doc(hidden)]
    pub fn clock_chunks_made(&self) -> usize {
        (0..self.locks.clock_chunks())
            .filter(|&c| self.locks.clock_chunk(c).is_some())
            .count()
    }

    /// The clock object of `at` has ended.
    pub fn clock_retire(&self, at: ClockRef) {
        if let Some(chunk) = self.locks.clock_chunk(ClockChunk::index_of(at)) {
            chunk.retire(at);
            let c = ClockChunk::index_of(at) as u64;
            let mut low = self.clock_low.load(Ordering::Acquire);
            loop {
                let count = (low >> 32).wrapping_add(1);
                let new = (count << 32) | c.min(low & u64::from(u32::MAX));
                match self
                    .clock_low
                    .compare_exchange(low, new, Ordering::AcqRel, Ordering::Acquire)
                {
                    Ok(_) => break,
                    Err(now) => low = now,
                }
            }
        }
    }

    /// The setting of clock `at`, with no lock (`None`: its object has ended).
    pub fn clock_read(&self, at: ClockRef) -> Option<Setting> {
        self.locks.clock_chunk(ClockChunk::index_of(at))?.read(at)
    }

    /// Publish a new setting of clock `at`; the caller holds the clock object's `OBJ` (the one writer).
    pub fn clock_publish(
        &self,
        at: ClockRef,
        offset: i64,
        ppb: i64,
        step: bool,
    ) -> Option<Setting> {
        self.locks
            .clock_chunk(ClockChunk::index_of(at))?
            .publish(at, offset, ppb, step)
    }

    /// One slice of `clock_set`'s walk of hart `hart`'s entries, in one hold of its `TIMERQ`: from `cursor`, up to [`WALL_SCAN`] entries, the timers
    /// armed on clock `at` named in `out` (a full `out` ends the slice early). The walk of a hart ends at `end`, the entries there were at its first
    /// slice (`None` before it): one made after that was keyed with the new setting. How many were named, and whether the hart is done.
    pub fn wall_slice(
        &self,
        hart: usize,
        at: ClockRef,
        cursor: &mut u32,
        end: &mut Option<u32>,
        out: &mut [Option<ObjId>],
    ) -> (usize, bool) {
        let mut n = 0usize;
        let done = self.on(hart, |q| {
            let len = u32::try_from(q.ents.len()).unwrap_or(NO_ENT);
            let stop = *end.get_or_insert(len);
            let mut looked = 0;
            while *cursor < stop && looked < WALL_SCAN && n < out.len() {
                if let Some(e) = q.ents.get(*cursor as usize) {
                    if e.live && e.wall == at.word() {
                        if let (Some(o), Some(slot)) = (e.obj, out.get_mut(n)) {
                            *slot = Some(o);
                            n = n.saturating_add(1);
                        }
                    }
                }
                *cursor = cursor.saturating_add(1);
                looked = looked.saturating_add(1);
            }
            *cursor >= stop
        });
        (n, done.unwrap_or(true))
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
        // (a monotonic timer's words as they are, so a pop that came first stays good: its raise finds the same generation. A wall timer's are worked out
        // again under the new hart's `TIMERQ` (a `clock_set` may have looked at that queue before the entry arrived and at the old one after it left), so
        // they are a new arming's, with a new generation: a pop that came first raises nothing, and the new entry, due, is popped again where it is)
        let Some(old) = qs.leave(from, self.ent, obj) else {
            return false;
        };
        if self.wall.is_some() {
            self.gen = self.gen.wrapping_add(1);
        }
        let (h, e) = qs.enter(to, obj, || match self.wall {
            Some(_) => self.keys(qs),
            None => old,
        });
        self.hart = h as u32;
        self.ent = e;
        true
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
    .saturating_add(cpu_list_bytes())
}

/// What a timer's three places in the CPU list hold of the kernel heap (KLIM2): one entry of each of a bucket's maps (`fmap::entry_bytes`), paid from the
/// timer's creation whether it is armed or not, as its room in each hart's queue is.
pub fn cpu_list_bytes() -> u64 {
    fmap::entry_bytes(core::mem::size_of::<(DueKey, u64)>())
        .saturating_add(fmap::entry_bytes(core::mem::size_of::<(
            (Subject, ObjId),
            u64,
        )>()))
        .saturating_add(fmap::entry_bytes(core::mem::size_of::<(
            ObjId,
            (Subject, u64),
        )>()))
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

/// What the CPU list keeps of a timer armed on a CPU clock, ordered so that one subject's records are a range and its earliest deadline is the first of it:
/// the subject, the deadline it waits for ([`NEVER`] while signalled), and the timer (which makes keys of equal deadlines distinct).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct DueKey {
    subject: Subject,
    wait: u64,
    obj: ObjId,
}

impl DueKey {
    /// The least key of `subject`'s.
    fn lo(subject: Subject) -> DueKey {
        DueKey {
            subject,
            wait: 0,
            obj: ObjId::MIN,
        }
    }

    /// The greatest key of `subject`'s waiting for `wait` or less.
    fn hi(subject: Subject, wait: u64) -> DueKey {
        DueKey {
            subject,
            wait,
            obj: ObjId::MAX,
        }
    }
}

/// One bucket of the CPU list (KLIM2): three maps of `kcore::fmap`, all of them allocating only where a `timer_set` may (`CpuBucket::fit`), so a record moves
/// between them in the timer interrupt with no allocation (`FMap::fit_for`: the blocks for every record the bucket lists and every place promised are kept).
///
/// * `by_due`: the armed records that wait, by subject and then deadline, with the generation of the arming. A subject's earliest deadline is the first
///   key at or after its least key, and the records due now are the keys up to `(subject, now, MAX)`: a search, not a walk of the bucket.
/// * `popped`: the records an expiry took out of `by_due` and whose raise has not synced them yet (the timer's body says what it is now).
/// * `where_`: where each listed timer is: its subject and the deadline its `by_due` key carries (for a popped record, the deadline it had), so that a
///   timer's record is found by its object.
///
/// `owed` are the places promised to timers whose `timer_set` has planned and not yet synced (their room is made).
pub struct CpuBucket {
    by_due: FMap<DueKey, u64>,
    popped: FMap<(Subject, ObjId), u64>,
    where_: FMap<ObjId, (Subject, u64)>,
    owed: usize,
    /// Searches and changes made in the three maps, and the subjects the walk visited: statistics (`CpuTimers::stats`) the tests hold the work of an expiry to.
    ops: core::cell::Cell<u64>,
    visits: core::cell::Cell<u64>,
    /// The walk's place in this bucket: the last subject it visited (`None`: not yet begun), valid for the walk of `cursor_epoch`.
    cursor: Option<Subject>,
    cursor_epoch: u64,
}

impl Default for CpuBucket {
    fn default() -> Self {
        CpuBucket::new()
    }
}

/// How a walk's visit to one bucket ended.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Walked {
    /// The bucket has no subject after the cursor: the walk goes on in the next bucket.
    Done,
    /// The walk's budget of subjects is spent.
    Budget,
    /// The batch is full with more due on the subject the cursor stands before.
    Full,
}

impl CpuBucket {
    /// An empty bucket: it holds nothing until a timer promises a place (its room is made then, `fit`).
    pub const fn new() -> CpuBucket {
        CpuBucket {
            by_due: FMap::new(),
            popped: FMap::new(),
            where_: FMap::new(),
            owed: 0,
            ops: core::cell::Cell::new(0),
            visits: core::cell::Cell::new(0),
            cursor: None,
            cursor_epoch: 0,
        }
    }

    /// Make the room for every record listed and every place promised in all three maps (`FMap::fit_for`), or give back what a smaller count no longer
    /// needs. The one place that can allocate; NO_MEMORY with nothing else changed.
    fn fit(&mut self) -> Result<(), NoMem> {
        let n = self.where_.len().saturating_add(self.owed);
        self.by_due.fit_for(n)?;
        self.popped.fit_for(n)?;
        self.where_.fit_for(n)
    }

    /// Give back the outer room a peak left (may allocate a smaller block: only where a call may, `promise`).
    fn trim(&mut self) {
        self.by_due.trim();
        self.popped.trim();
        self.where_.trim();
    }

    /// The other direction of `fit`, after a record left or a place was given back: allocates nothing.
    fn unfit(&mut self) {
        let n = self.where_.len().saturating_add(self.owed);
        self.by_due.lower_for(n);
        self.popped.lower_for(n);
        self.where_.lower_for(n);
    }

    /// Count `k` operations on the maps.
    fn op(&self, k: u64) {
        self.ops.set(self.ops.get().saturating_add(k));
    }

    /// `subject`'s earliest deadline among its records that wait ([`NEVER`]: none, or only signalled ones): O(log n).
    fn earliest(&self, subject: Subject) -> u64 {
        self.op(1);
        self.by_due
            .range(DueKey::lo(subject)..=DueKey::hi(subject, NEVER))
            .next()
            .map_or(NEVER, |(k, _)| k.wait)
    }

    /// The record of timer `obj`, out of whichever map holds it: its subject and the generation it had. Allocates nothing.
    fn take(&mut self, obj: ObjId) -> Option<Subject> {
        self.op(2);
        let (s, w) = self.where_.remove(&obj)?;
        let key = DueKey {
            subject: s,
            wait: w,
            obj,
        };
        if self.by_due.remove(&key).is_none() {
            self.popped.remove(&(s, obj));
        }
        Some(s)
    }

    /// Put timer `obj`'s record as `w` says, in `by_due`, taking it out of wherever it was. The room is the promise's (`fit`): allocates nothing.
    fn set(&mut self, obj: ObjId, w: CpuWait) {
        self.op(3);
        let at = self.where_.get_mut(&obj).map(|loc| {
            let was = *loc;
            *loc = (w.subject, w.wait);
            was
        });
        match at {
            Some((s, wait)) => {
                let key = DueKey {
                    subject: s,
                    wait,
                    obj,
                };
                if self.by_due.remove(&key).is_none() {
                    self.popped.remove(&(s, obj));
                }
            }
            None => {
                self.where_
                    .insert_reserved(obj, (w.subject, w.wait))
                    .reserved();
            }
        }
        self.by_due
            .insert_reserved(
                DueKey {
                    subject: w.subject,
                    wait: w.wait,
                    obj,
                },
                w.gen,
            )
            .reserved();
    }

    /// One record of `subject`'s, the timer and its generation: those that wait first, then those an expiry popped and has not raised (the end of a subject
    /// names them all, once more). A frame of its own (KT13).
    #[inline(never)]
    fn first_of(&self, subject: Subject) -> Option<(ObjId, u64)> {
        self.op(2);
        self.by_due
            .range(DueKey::lo(subject)..=DueKey::hi(subject, NEVER))
            .next()
            .map(|(k, g)| (k.obj, *g))
            .or_else(|| {
                self.popped
                    .range((subject, ObjId::MIN)..=(subject, ObjId::MAX))
                    .next()
                    .map(|(k, g)| (k.1, *g))
            })
    }

    /// Take `subject`'s due records out of `by_due` into `popped` and name them in `out` from index `*n` (at most `out.len()` in all): those waiting for `now`
    /// or less, or every one if the subject has ended (`now` is `None`: they fire as the end of a subject fires them). Returns whether more are due (the
    /// batch is full). Each record is two searches; nothing is walked.
    fn pop_due(
        &mut self,
        subject: Subject,
        now: Option<u64>,
        out: &mut [Option<Popped>],
        n: &mut usize,
    ) -> bool {
        let lo = DueKey::lo(subject);
        let hi = DueKey::hi(subject, now.unwrap_or(NEVER));
        loop {
            self.op(1);
            let Some((k, gen)) = self.by_due.range(lo..=hi).next().map(|(k, g)| (*k, *g)) else {
                return false;
            };
            if *n >= out.len() {
                return true;
            }
            self.op(2);
            self.by_due.remove(&k);
            self.popped
                .insert_reserved((subject, k.obj), gen)
                .reserved();
            if let Some(o) = out.get_mut(*n) {
                *o = Some(Popped {
                    obj: k.obj,
                    gen,
                    gone: now.is_none(),
                    bucket: cpu_bucket_of(subject) as u8,
                });
            }
            *n = n.saturating_add(1);
        }
    }

    /// The walk's visit to this bucket (KLIM2): from the subject after the cursor, at most `*budget` subjects, each one's due records popped as `pop_due` does.
    /// The first key of a subject is a search, so a visit costs a logarithm however many timers wait.
    fn walk(
        &mut self,
        src: &dyn CpuSource,
        epoch: u64,
        budget: &mut usize,
        out: &mut [Option<Popped>],
        n: &mut usize,
    ) -> Walked {
        if epoch < self.cursor_epoch {
            return Walked::Budget; // (a hart that read the walk before a restart: the newer walk's cursor is not its to move)
        }
        if self.cursor_epoch != epoch {
            self.cursor = None;
            self.cursor_epoch = epoch;
        }
        loop {
            if *budget == 0 {
                return Walked::Budget;
            }
            self.op(1);
            let after = match self.cursor {
                None => Bound::Unbounded,
                Some(s) => Bound::Excluded(DueKey::hi(s, NEVER)),
            };
            let Some(s) = self
                .by_due
                .range((after, Bound::Unbounded))
                .next()
                .map(|(k, _)| k.subject)
            else {
                self.cursor = None;
                return Walked::Done;
            };
            *budget = budget.saturating_sub(1);
            self.visits.set(self.visits.get().saturating_add(1));
            if self.pop_due(s, cpu_of(src, s), out, n) {
                return Walked::Full; // (the cursor stays before `s`: the next walk looks at it again)
            }
            self.cursor = Some(s);
        }
    }
}

/// The buckets the CPU list is split into (K19), by a hash of the subject.
pub const CPU_BUCKETS: usize = 64;
/// The most subjects one interrupt's walk visits (KLIM2): each visit is a search in a bucket, so what one interrupt does is `BATCH + SCAN_SUBJECTS` searches
/// and at most [`CPU_BUCKETS`] takes of a bucket's lock, whatever the timers.
pub const SCAN_SUBJECTS: usize = 64;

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

/// The work the CPU list's buckets have done ([`CpuTimers::stats`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CpuStats {
    /// Searches and changes in the buckets' maps.
    pub ops: u64,
    /// Subjects the walk of every subject visited.
    pub visits: u64,
}

/// The CPU list (OF2; K19, ORG2; KLIM2): the timers armed on a CPU clock, in [`CPU_BUCKETS`] buckets by their subject, each under its own `CPUTIMERS`. **No count
/// of its own**: each timer pays for its places as kernel bytes with its object ([`record_bytes`]), so what bounds the list is the jobs' quotas and the machine's
/// objects. Shared (an `Arc`): the registry's timer set and the timer interrupt hold it, so a CPU expiry takes the buckets of the subjects whose alarms passed
/// and no registry lock. Each subject's timers are all in its bucket, so its earliest deadline is computed under that one lock and the scheduler's alarm written
/// under it (two writers of one subject's alarm are ordered by its bucket).
pub struct CpuTimers {
    locks: Box<dyn CpuLocks>,
    /// Entries in the list plus the places promised ([`CpuPlan::owed`]): a statistic, and what the audit holds the buckets to.
    count: AtomicUsize,
    /// The walk of every subject (a hit with no subject): the walk's number above 9 bits, bit 8 "another pass is wanted", and below them the bucket it is in
    /// ([`CPU_BUCKETS`] when no walk is going on). A hit with no subject begins a new walk when none is going on (the number goes up, the bucket to 0), and
    /// otherwise **does not rewind the one that is**: it sets the "wanted" bit, and the pass that ends with it set is followed by one more, so a stream of such
    /// hits cannot keep a pass from reaching the last buckets, and every hit is followed by a whole pass begun after it. A bucket's cursor of an older number
    /// is not believed; a hart that finished a bucket moves the walk on with a compare-and-swap, which a restart in between defeats. A hint of what to look
    /// at next, never what a timer's firing depends on (the subjects' own alarms and hits are): no lock is built of it.
    walk: AtomicU64,
}

/// `CpuTimers::walk`: the bits of the bucket, the "another pass is wanted" bit, and the shift of the walk's number.
const WALK_BUCKET_MASK: u64 = 0xff;
const WALK_WANT: u64 = 1 << 8;
const WALK_EPOCH_SHIFT: u32 = 9;

impl CpuTimers {
    /// An empty list over `locks`.
    pub fn new(locks: Box<dyn CpuLocks>) -> CpuTimers {
        CpuTimers {
            locks,
            count: AtomicUsize::new(0),
            walk: AtomicU64::new(CPU_BUCKETS as u64),
        }
    }

    /// Entries and promised places.
    pub fn count(&self) -> usize {
        self.count.load(Ordering::SeqCst)
    }

    /// What the buckets have done since boot (tests; each bucket read under its lock): the searches and changes made in the maps, and the subjects the walk of
    /// every subject visited. What the host tests hold an expiry's work to (KLIM2: it does not grow with the timers).
    pub fn stats(&self) -> CpuStats {
        let mut s = CpuStats::default();
        for bucket in 0..CPU_BUCKETS {
            self.with(bucket, &mut |b| {
                s.ops = s.ops.saturating_add(b.ops.get());
                s.visits = s.visits.saturating_add(b.visits.get());
            });
        }
        s
    }

    fn with(&self, b: usize, f: &mut dyn FnMut(&mut CpuBucket)) {
        self.locks.with(b % CPU_BUCKETS, f);
    }

    fn unadmit(&self, k: usize) {
        self.count.fetch_sub(k, Ordering::SeqCst);
    }

    /// A place for a timer about to be armed on `sub`'s clock: counted, and room made in its bucket's three maps. NO_MEMORY if the room cannot be made (nothing
    /// changes then). There is no other refusal: what a timer costs is its job's kernel bytes, taken when the timer was made.
    fn promise(&self, sub: Subject) -> Result<(), Status> {
        let mut ok = true;
        self.with(cpu_bucket_of(sub), &mut |b| {
            b.owed = b.owed.saturating_add(1);
            if b.fit().is_err() {
                b.owed = b.owed.saturating_sub(1);
                b.unfit();
                ok = false;
            } else {
                // (a place where allocation is allowed: the room removals left beyond the floor goes back, so the maps hold what a timer's charge pays for)
                b.trim();
            }
        });
        if ok {
            self.count.fetch_add(1, Ordering::SeqCst);
            Ok(())
        } else {
            Err(Status::NoMemory)
        }
    }

    /// Give back a place promised and not used.
    fn release(&self, sub: Subject) {
        self.with(cpu_bucket_of(sub), &mut |b| {
            b.owed = b.owed.saturating_sub(1);
            b.unfit();
        });
        self.unadmit(1);
    }

    /// The earliest deadline of `subject`'s timers that wait, given to the scheduler (a thread's record, a process's clock). The bucket is held.
    fn rearm(src: &dyn CpuSource, b: &CpuBucket, subject: Subject) {
        let at = b.earliest(subject);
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
            if let Some(s) = b.take(obj) {
                gone = true;
                b.unfit();
                if let Some(src) = src {
                    Self::rearm(src, b, s);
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
    /// **only a `timer_set` (`plan`) puts a record in**, using the place the plan promised. The subjects whose timers changed are given their alarms again.
    /// False if `new` could not be listed (the subject has ended since the plan): the caller then fires the timer as the end of a subject does
    /// ([`Timer::raise_gone`]). Allocates nothing: the room was made by the plan's promise.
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
                if b.where_.contains_key(&obj) {
                    b.set(obj, w);
                    ok = true;
                } else if plan.is_some()
                    && !ended
                    && plan.is_some_and(|p| p.owes && p.sub == w.subject)
                {
                    b.set(obj, w);
                    b.owed = b.owed.saturating_sub(1);
                    used = true;
                    ok = true;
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

    /// The first step of a CPU expiry for what `hits` names: the timers whose subject's clock has reached their deadline, or whose subject is gone, are popped
    /// (out of the buckets' `by_due` into `popped` until the raise syncs them), at most `out.len()` in all. Returns how many, and the hit to raise again (the
    /// subjects that still have timers due, and `walk` if the walk of every subject is not finished): empty when nothing is left.
    ///
    /// **What bounds the work of one call** (KLIM2): each subject `hits` names is `pop_due`, two searches per timer popped; a hit with no subject takes up the walk,
    /// which visits at most [`SCAN_SUBJECTS`] subjects (one search each) and steps over at most [`CPU_BUCKETS`] buckets; and no more than `out.len()` timers are
    /// popped in all. So the work is `(out.len() + SCAN_SUBJECTS)` searches and `CPU_BUCKETS` takes of a bucket, whatever the number of timers. One bucket at a
    /// time.
    #[inline(never)]
    fn expire(
        &self,
        src: &dyn CpuSource,
        hits: crate::cpuclock::CpuHits,
        out: &mut [Option<Popped>],
    ) -> (usize, crate::cpuclock::CpuHits) {
        let mut n = 0usize;
        let mut again = crate::cpuclock::CpuHits::NONE;
        for s in hits.subjects() {
            #[cfg(feature = "fault-cpu-tick-thread-only")]
            if !matches!(s, Subject::Thread(_)) {
                continue; // negative control: a process's alarm is never looked at
            }
            if n >= out.len() {
                again.add(s);
                continue;
            }
            let mut more = false;
            self.with(cpu_bucket_of(s), &mut |b| {
                more = b.pop_due(s, cpu_of(src, s), out, &mut n);
            });
            if more {
                again.add(s);
            }
        }
        if hits.scan_all() {
            // (a new cause: a walk is wanted again, and follows the one that is going on)
            let mut at = self.walk.load(Ordering::SeqCst);
            loop {
                let next = if at & WALK_BUCKET_MASK >= CPU_BUCKETS as u64 {
                    (at >> WALK_EPOCH_SHIFT).wrapping_add(1) << WALK_EPOCH_SHIFT
                } else {
                    at | WALK_WANT
                };
                if next == at {
                    break;
                }
                match self
                    .walk
                    .compare_exchange(at, next, Ordering::SeqCst, Ordering::SeqCst)
                {
                    Ok(_) => break,
                    Err(now) => at = now,
                }
            }
        }
        if hits.scan_all() || hits.walking() {
            self.walk(src, out, &mut n, &mut again);
        }
        (n, again)
    }

    /// The walk of every subject, as far as one interrupt's budget goes: `again` says it goes on.
    fn walk(
        &self,
        src: &dyn CpuSource,
        out: &mut [Option<Popped>],
        n: &mut usize,
        again: &mut crate::cpuclock::CpuHits,
    ) {
        let mut budget = SCAN_SUBJECTS;
        let mut takes = 0usize;
        loop {
            let at = self.walk.load(Ordering::SeqCst);
            let (bk, epoch) = ((at & WALK_BUCKET_MASK) as usize, at >> WALK_EPOCH_SHIFT);
            if bk >= CPU_BUCKETS {
                return; // (no walk is going on, or it is finished)
            }
            // (at most `CPU_BUCKETS` takes of a bucket in a call, a restart or not)
            takes = takes.saturating_add(1);
            if budget == 0 || *n >= out.len() || takes > CPU_BUCKETS {
                again.set_walk();
                return;
            }
            let mut w = Walked::Done;
            self.with(bk, &mut |b| w = b.walk(src, epoch, &mut budget, out, n));
            match w {
                Walked::Done => {
                    let next = if bk.saturating_add(1) >= CPU_BUCKETS && at & WALK_WANT != 0 {
                        // (the pass is over and another was wanted: it begins now, with the number up and the bit down)
                        epoch.wrapping_add(1) << WALK_EPOCH_SHIFT
                    } else {
                        (at & !WALK_BUCKET_MASK) | (bk as u64).saturating_add(1)
                    };
                    let _ =
                        self.walk
                            .compare_exchange(at, next, Ordering::SeqCst, Ordering::SeqCst);
                }
                Walked::Budget | Walked::Full => {
                    again.set_walk();
                    return;
                }
            }
        }
    }

    /// The subject has ended: its timers leave its bucket and are named in `out` (at most `out.len()`), each to fire once now and be disarmed. A search per
    /// timer; a full `out` means more may remain.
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
            while n < out.len() {
                let Some((obj, gen)) = b.first_of(subject) else {
                    break;
                };
                b.take(obj);
                removed = removed.saturating_add(1);
                if let Some(o) = out.get_mut(n) {
                    *o = Some(Popped {
                        obj,
                        gen,
                        gone: true,
                        bucket: cpu_bucket_of(subject) as u8,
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
            b.unfit();
        });
        self.unadmit(removed);
        n
    }

    /// What the list keeps of `obj` (the audit; looks in every bucket).
    fn entry(&self, obj: ObjId) -> Option<CpuWait> {
        let mut r = None;
        for bucket in 0..CPU_BUCKETS {
            self.with(bucket, &mut |b| {
                if let Some(&(s, w)) = b.where_.get(&obj) {
                    let key = DueKey {
                        subject: s,
                        wait: w,
                        obj,
                    };
                    if let Some(&gen) = b.by_due.get(&key) {
                        r = Some(CpuWait {
                            subject: s,
                            gen,
                            wait: w,
                        });
                    } else if let Some(&gen) = b.popped.get(&(s, obj)) {
                        r = Some(CpuWait {
                            subject: s,
                            gen,
                            wait: NEVER,
                        });
                    }
                }
            });
        }
        r
    }

    /// The list's own invariants at rest: the three maps of each bucket agree, each record is in the bucket its subject hashes to, no insert found no room, and
    /// the count is the records plus the promised places.
    fn audit(&self) -> Result<(), alloc::string::String> {
        let mut total = 0usize;
        let mut err = None;
        for bucket in 0..CPU_BUCKETS {
            self.with(bucket, &mut |b| {
                total = total.saturating_add(b.where_.len()).saturating_add(b.owed);
                if err.is_none() {
                    err = b.audit(bucket).err();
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
        Ok(())
    }
}

impl CpuBucket {
    /// The bucket's own invariants at rest: the three maps agree, each record is in the bucket its subject hashes to, and no insert found no room made. A frame
    /// of its own (KT13); the first disagreement is the answer.
    #[inline(never)]
    #[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under (an invariant check of the tests)
    fn audit(&self, bucket: usize) -> Result<(), alloc::string::String> {
        if self.by_due.len().saturating_add(self.popped.len()) != self.where_.len() {
            return Err(alloc::format!(
                "bucket {bucket}: {} due, {} popped, {} placed",
                self.by_due.len(),
                self.popped.len(),
                self.where_.len()
            ));
        }
        if self.by_due.short_inserts() | self.popped.short_inserts() | self.where_.short_inserts()
            != 0
        {
            return Err(alloc::format!(
                "bucket {bucket}: an insert found no room made"
            ));
        }
        for (k, _) in self.by_due.iter() {
            if cpu_bucket_of(k.subject) != bucket {
                return Err(alloc::format!("timer {:?} is in bucket {bucket}", k.obj));
            }
            if self.where_.get(&k.obj) != Some(&(k.subject, k.wait)) {
                return Err(alloc::format!(
                    "timer {:?}: due key and place disagree",
                    k.obj
                ));
            }
        }
        for (k, _) in self.popped.iter() {
            if cpu_bucket_of(k.0) != bucket {
                return Err(alloc::format!("timer {:?} is in bucket {bucket}", k.1));
            }
            let Some(&(s, w)) = self.where_.get(&k.1) else {
                return Err(alloc::format!("timer {:?}: popped, and not placed", k.1));
            };
            if s != k.0 {
                return Err(alloc::format!(
                    "timer {:?}: popped record and place disagree",
                    k.1
                ));
            }
            let due = DueKey {
                subject: s,
                wait: w,
                obj: k.1,
            };
            if self.by_due.contains_key(&due) {
                return Err(alloc::format!("timer {:?} is due and popped", k.1));
            }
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
    /// The timers armed on a CPU clock (OF2), with no count of their own (KLIM2): shared with the timer interrupt (K19).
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

    /// The timer `obj` is gone (its object was destroyed while an expiry had popped it): its record, if the list still has it, is taken out of `bucket` (the one the pop found it
    /// in: `Popped::bucket`; a rare path, a destruction's own sync usually did it).
    pub fn cpu_forget(&self, obj: ObjId, bucket: u8) {
        let Some(c) = &self.cpu else { return };
        // (one bucket, the one the pop found it in: a search)
        let mut gone = false;
        c.with(usize::from(bucket), &mut |b| {
            if let Some(s) = b.take(obj) {
                gone = true;
                b.unfit();
                if let Some(src) = self.src {
                    CpuTimers::rearm(src, b, s);
                }
            }
        });
        if gone {
            c.unadmit(1);
        }
    }

    /// `timer_set` on a CPU clock, before the timer `obj` changes: the deadline is **absolute CPU time of the subject** (what `object_get_info` shows as the
    /// subject's `cpu_ns`). Works out whether the subject's clock has reached it (a subject that has ended counts as reached: the rule of `subject_gone`), and
    /// whether the timer will wait in the CPU list, and if so takes a place for it (the room in its bucket's three maps, made here: the call that follows
    /// allocates nothing). INVALID_ARGS without a CPU source or for a clock that is not a CPU clock; NO_MEMORY if the subject's bucket cannot make the room.
    /// There is no QUOTA: the timer paid for its places when it was made (`record_bytes`). Nothing else changes. The place is used or given back by the
    /// `cpu_sync` that follows (`plan`).
    pub fn cpu_plan(&self, obj: ObjId, spec: Spec, subject: CpuSubject) -> Result<CpuPlan, Status> {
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
        // (the clock is read before anything changes: a deadline that is reached, or a subject that is gone, takes no place in the list)
        let now = (spec.deadline != NEVER).then(|| {
            src.sync();
            cpu_of(src, sub)
        });
        let reached = now.is_some_and(|n| n.is_none_or(|n| spec.deadline <= n));
        // (a periodic timer on a live subject whose deadline is reached fires now and stays armed: it keeps its place and its next periods, as on the monotonic clock)
        let keeps = reached && spec.period != 0 && now.is_some_and(|n| n.is_some());
        let waits = spec.deadline != NEVER && (!reached || keeps);
        // (a place is promised whenever the timer will wait: the sync gives it back if the timer's record is in the list already)
        let owes = waits;
        if waits {
            cpu.promise(sub)?;
        }
        Ok(CpuPlan {
            sub,
            reached,
            keeps,
            owes,
        })
    }

    /// The first step of a CPU expiry (a hart whose charge found CPU clocks at their alarms, OF2): the timers whose subject's clock has reached their deadline,
    /// or whose subject is gone, are popped (out of the bucket's due index until the raise syncs them), at most `out.len()` (KW1), and named in `out`. Only the
    /// subjects `hits` names are looked at (a hit that names none walks the subjects, [`SCAN_SUBJECTS`] a call: see `CpuTimers::expire` for the bound). Returns how
    /// many; **more may be due** when the batch is full or a walk is unfinished, which [`TimerSet::expire_cpu_again`] says. The second step is
    /// [`Timer::raise_cpu`] under each timer's `OBJ`, then `cpu_sync`. Allocates nothing.
    pub fn expire_cpu(&self, hits: crate::cpuclock::CpuHits, out: &mut [Option<Popped>]) -> usize {
        self.expire_cpu_again(hits, out).0
    }

    /// [`TimerSet::expire_cpu`], and the hit to raise again: the subjects that still have timers due and a walk of every subject that is not finished
    /// (`CpuHits::any` is false when nothing is left). The timer interrupt puts it on its hart, whose next event is then now.
    pub fn expire_cpu_again(
        &self,
        hits: crate::cpuclock::CpuHits,
        out: &mut [Option<Popped>],
    ) -> (usize, crate::cpuclock::CpuHits) {
        let mut again = crate::cpuclock::CpuHits::NONE;
        let n = self.expire_cpu_into(hits, out, &mut again);
        (n, again)
    }

    /// [`TimerSet::expire_cpu_again`] with the hit to raise again put in `again` (the interrupt's: a frame of its own, KT13).
    #[inline(never)]
    pub fn expire_cpu_into(
        &self,
        hits: crate::cpuclock::CpuHits,
        out: &mut [Option<Popped>],
        again: &mut crate::cpuclock::CpuHits,
    ) -> usize {
        match (self.src, &self.cpu) {
            (Some(src), Some(c)) => {
                let (n, a) = c.expire(src, hits, out);
                *again = a;
                n
            }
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

    /// The time timer `t`'s own clock shows now: `mono` for the monotonic clock, the wall time for a clock object, the subject's CPU time for a CPU clock (with the accounts brought up to date).
    pub fn clock_time(&self, t: &Timer, mono: u64) -> u64 {
        if !t.on_cpu_clock() {
            return t.wall_time(mono).unwrap_or(mono);
        }
        if let Some(src) = self.src {
            src.sync();
        }
        // (a timer whose subject has ended is not armed: nothing reads the time of its clock)
        self.src.and_then(|src| cpu_of(src, t.subject)).unwrap_or(0)
    }

    /// What the CPU list's buckets have done (tests).
    pub fn cpu_stats(&self) -> CpuStats {
        self.cpu.as_ref().map_or(CpuStats::default(), |c| c.stats())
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
