//! The timers under shuttle (OF1, OF2; OSP4): a timer's state is under its object's lock (`OBJ`) and its entry under its hart's queue lock (`TIMERQ`); a set,
//! cancel or take takes the timer's `OBJ`, then `TIMERQ`; an expiry takes `TIMERQ` alone to pop what is due, lets it go, then each timer's `OBJ` to raise it
//! (`kcore::ipc::timers_expire_locked`). The tick reads the hints with no lock at all. Here those locks are the host's (`StdCells`, `StdQueues`), the calls
//! that need `&Kobjs` run under a shared lock of the world and a close (which needs `&mut`) under its exclusive one, as `OBJ0` serialises a destroy today.
//! What must hold in every interleaving:
//!
//! * an arming that completed before the tick's lock-free look is **seen** by it (no lost expiry: the hint is published under `TIMERQ` before it is let go);
//! * expiry against cancel (TM1): whichever order, a cancel that comes last leaves no signal and no count, and an expiry popped before a cancel and raised
//!   after it fires nothing;
//! * expiry against close (TM1): an expiry never raises a timer whose close completed before the raise, a closed timer is in no queue, and the tables audit
//!   clean;
//! * expiry against take: a period is seen once, raised or counted, never both;
//! * no deadlock: the negative control `fault-timer-raise-under-timerq` raises under `TIMERQ` (`TIMERQ` then `OBJ`, against a set's `OBJ` then `TIMERQ`), and
//!   these tests must fail with it.
//!
//! Run with
//!   RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test timer_concurrency --target-dir target/shuttle
#![cfg(shuttle)]

use abi::Handle;
use kcore::handle::HandleTable;
use kcore::ipc::{self, KObj, Quota};
use kcore::object::ObjId;
use kcore::observe::{Answer, View};
use kcore::sync::{AtomicBool, AtomicU64, Ordering};
use kcore::timer::{Env, Queues, Spec, BATCH};
use kcore::wallclock::{ClockRef, Setting, CHUNK};

use shuttle::{
    sync::{Arc, RwLock},
    thread,
};

const SPEC: Spec = Spec {
    clock: 0,
    deadline: 10,
    period: 0,
    slack: Some(0),
};

/// The registry and the table of handles: the calls on one timer take the world shared (their own locks are the timer's `OBJ` and the queues' `TIMERQ`); a
/// close takes it exclusive.
struct World {
    reg: kcore::ipc::KOwned,
    table: HandleTable,
    /// The close of the timer completed (set in the close's exclusive section).
    closed: bool,
}

struct Setup {
    w: Arc<RwLock<World>>,
    qs: std::sync::Arc<Queues>,
    h: Handle,
    obj: ObjId,
    fired: Arc<AtomicU64>,
}

fn setup() -> Setup {
    let mut reg = kcore::ipc::KOwned::new();
    reg.reg.timers.set_harts(2).unwrap();
    let mut table = HandleTable::new(kcore::handle::MAX_SLOTS);
    let mut jobs = kcore::job::Jobs::new();
    let env = Env {
        now: 0,
        hart: 0,
        slack: 0,
    };
    let h = ipc::timer_create_in(
        &mut reg.cx(),
        &mut table,
        &env,
        &mut Quota::uncharged(&mut jobs),
    )
    .unwrap();
    let obj = table.get(h).unwrap().obj;
    let qs = reg.timers.queues().unwrap().clone();
    Setup {
        w: Arc::new(RwLock::new(World {
            reg,
            table,
            closed: false,
        })),
        qs,
        h,
        obj,
        fired: Arc::new(AtomicU64::new(0)),
    }
}

fn clone(s: &Setup) -> Setup {
    Setup {
        w: s.w.clone(),
        qs: s.qs.clone(),
        h: s.h,
        obj: s.obj,
        fired: s.fired.clone(),
    }
}

/// Run `f` on the timer `obj` under its `OBJ`, with the queues (what `timer_set`, `timer_cancel` and `timer_take` do inside their one take of the object).
fn on_timer<R>(
    reg: &kcore::object::Registry<kcore::ipc::KObj>,
    obj: ObjId,
    f: impl FnOnce(&mut kcore::timer::Timer, &Queues) -> R,
) -> Option<R> {
    let qs = reg.timers.queues()?;
    reg.with_obj(obj, |o| match o {
        KObj::Timer(t) => Some(f(&mut t.timer, qs)),
        _ => None,
    })
    .flatten()
}

fn set_on(w: &RwLock<World>, obj: ObjId, hart: usize, now: u64, spec: Spec) {
    let g = w.read().unwrap();
    on_timer(&g.reg, obj, |t, qs| t.set(qs, obj, hart, now, spec));
}

fn cancel(w: &RwLock<World>, obj: ObjId) {
    let g = w.read().unwrap();
    on_timer(&g.reg, obj, |t, qs| t.cancel(qs, obj));
}

fn close(w: &RwLock<World>, h: Handle) {
    let mut g = w.write().unwrap();
    let World { reg, table, closed } = &mut *g;
    table.close(&mut reg.cx(), h).unwrap();
    *closed = true;
}

fn signaled(w: &RwLock<World>, obj: ObjId) -> bool {
    let g = w.read().unwrap();
    on_timer(&g.reg, obj, |t, _| t.signaled()).unwrap_or(false)
}

fn audit(w: &RwLock<World>) {
    let g = w.read().unwrap();
    ipc::timers_audit(&g.reg).unwrap();
}

/// The tick as the kernel runs it: one lock-free look at the hint; then both steps of the expiry (the hart's `TIMERQ` to pop, let go, each timer's `OBJ` to
/// raise), with the world shared.
fn tick(s: &Setup, hart: usize, now: u64) {
    if !s.qs.hints().due(hart, now) {
        return;
    }
    let g = s.w.read().unwrap();
    let mut fired = [None; BATCH];
    let n = ipc::timers_expire_locked(&g.reg, hart, now, &mut fired);
    assert!(
        n == 0 || !g.closed,
        "an expiry raised a timer after its close completed"
    );
    s.fired.fetch_add(n as u64, Ordering::SeqCst);
}

/// An arming that finished is seen by a tick that begins after it: the flag is set after the queue lock is let go, so the tick that reads it set has the
/// hint the arming published.
fn arming_is_seen_by_the_lock_free_look() {
    let s = setup();
    let done = Arc::new(AtomicBool::new(false));
    let (s2, done2) = (clone(&s), done.clone());
    let setter = thread::spawn(move || {
        set_on(&s2.w, s2.obj, 0, 0, SPEC);
        done2.store(true, Ordering::SeqCst);
    });
    if done.load(Ordering::SeqCst) {
        assert!(
            s.qs.hints().due(0, 20),
            "an arming that completed is not seen by the tick"
        );
    }
    setter.join().unwrap();
    assert!(s.qs.hints().due(0, 20));
    tick(&s, 0, 20);
    assert!(signaled(&s.w, s.obj));
    assert_eq!(s.fired.load(Ordering::SeqCst), 1);
    audit(&s.w);
}

/// A cancel runs against both steps of an expiry: if the cancel is last the timer is quiet; an expiry popped before the cancel and raised after it fires
/// nothing (TM1); a tick after the cancel fires nothing.
fn expiry_races_cancel() {
    let s = setup();
    set_on(&s.w, s.obj, 0, 0, SPEC);
    let s2 = clone(&s);
    let canceller = thread::spawn(move || cancel(&s2.w, s2.obj));
    tick(&s, 0, 20);
    canceller.join().unwrap();
    assert!(
        !signaled(&s.w, s.obj),
        "a cancel that came last left the signal up"
    );
    {
        let g = s.w.read().unwrap();
        let r = on_timer(&g.reg, s.obj, |t, _| t.reading(20)).unwrap();
        assert_eq!(r.expirations, 0, "and the count");
    }
    assert!(s.fired.load(Ordering::SeqCst) <= 1);
    audit(&s.w);
    let before = s.fired.load(Ordering::SeqCst);
    tick(&s, 0, 30);
    assert_eq!(
        s.fired.load(Ordering::SeqCst),
        before,
        "a cancelled timer fired"
    );
}

/// A close runs against both steps of an expiry: the raise never finds the timer after the close, and the timer is in no queue afterwards.
fn expiry_races_close() {
    let s = setup();
    set_on(&s.w, s.obj, 0, 0, SPEC);
    let s2 = clone(&s);
    let closer = thread::spawn(move || close(&s2.w, s2.h));
    tick(&s, 0, 20);
    closer.join().unwrap();
    {
        let g = s.w.read().unwrap();
        assert_eq!(g.reg.timers.live(), 0);
        assert_eq!(s.qs.homed(0), 0, "a closed timer is in no queue");
        let mut fired = [None; BATCH];
        assert_eq!(ipc::timers_expire_locked(&g.reg, 0, 100, &mut fired), 0);
    }
    audit(&s.w);
    assert!(
        !s.qs.hints().due(0, 100),
        "a closed timer leaves a hint behind"
    );
}

/// A timer re-armed on the other hart while the first hart ticks: it fires on the hart it was last armed on.
fn rehoming_races_expiry() {
    let s = setup();
    set_on(&s.w, s.obj, 0, 0, SPEC);
    let s2 = clone(&s);
    let mover = thread::spawn(move || set_on(&s2.w, s2.obj, 1, 0, SPEC));
    tick(&s, 0, 20);
    mover.join().unwrap();
    tick(&s, 1, 20);
    // the set cleared whatever the first tick fired: the last arming (hart 1) is what fires
    assert!(signaled(&s.w, s.obj));
    {
        let g = s.w.read().unwrap();
        assert_eq!(ipc::timer_hart(&g.reg, s.obj), Some(1));
    }
    audit(&s.w);
}

/// T346 (OD160): schedules known to show a planted fault, run before the random search so that the fault's negative control is caught on every run,
/// not on most (a random search alone missed `fault-cpu-alarm-no-retry` and `fault-takeout-no-shade` about one run in thirty). Each seed is one
/// schedule of shuttle's random scheduler: the one it prints as "failing seed" when a run catches the fault, replayed with
/// `check_random_with_seed(.., seed, 1)`. Without the fault they are a few more schedules of the search. A seed names a schedule of this model over
/// this code: when a change moves the schedules and a control is no longer caught (`scripts/neg_control.sh` says so), run the control's command
/// with the fault, take the new "failing seed" lines from its output and put them here.
#[cfg(shuttle)]
fn known_schedules(f: impl Fn() + Send + Sync + 'static, seeds: &[u64]) {
    let f = std::sync::Arc::new(f);
    for &seed in seeds {
        let f = f.clone();
        shuttle::check_random_with_seed(move || f(), seed, 1);
    }
}

#[test]
fn shuttle_arming_is_seen() {
    shuttle::check_random(arming_is_seen_by_the_lock_free_look, 3000);
}
#[test]
fn shuttle_expiry_races_cancel() {
    // (`fault-timer-raise-under-timerq`)
    known_schedules(
        expiry_races_cancel,
        &[7958457992539047503, 36380888726772626],
    );
    shuttle::check_random(expiry_races_cancel, 3000);
}
#[test]
fn shuttle_expiry_races_close() {
    shuttle::check_random(expiry_races_close, 3000);
}
#[test]
fn shuttle_rehoming_races_expiry() {
    shuttle::check_random(rehoming_races_expiry, 3000);
}

// ---- the interleavings no one lock settles (OF1 review, OF2) ----
//
// The callers as threads of their own (two ticking harts, a mover, a taker, a closer, the scheduler), asking for the outcomes that must hold in every
// interleaving.

/// Every hart ticks at once while the timer is re-armed on the other hart and closed: whatever the order, the timer fires at most once per arming, the tables
/// audit clean, and no hint outlives a closed timer.
fn two_harts_tick_while_the_timer_moves_and_closes() {
    let s = setup();
    set_on(&s.w, s.obj, 0, 0, SPEC);
    let mover = {
        let s = clone(&s);
        // (a handle that was closed is no handle: the call never reaches the timer, and `on_timer` finds no object)
        thread::spawn(move || set_on(&s.w, s.obj, 1, 0, SPEC))
    };
    let h0 = {
        let s = clone(&s);
        thread::spawn(move || tick(&s, 0, 20))
    };
    let h1 = {
        let s = clone(&s);
        thread::spawn(move || tick(&s, 1, 20))
    };
    let closer = {
        let s = clone(&s);
        thread::spawn(move || close(&s.w, s.h))
    };
    for h in [mover, h0, h1, closer] {
        h.join().unwrap();
    }
    let fired = s.fired.load(Ordering::SeqCst);
    assert!(fired <= 2, "{fired} expiries for two armings");
    {
        let g = s.w.read().unwrap();
        assert_eq!(g.reg.timers.live(), 0);
        assert_eq!(
            s.qs.homed(0) + s.qs.homed(1),
            0,
            "a closed timer is in a queue"
        );
    }
    audit(&s.w);
    assert!(
        !s.qs.hints().due(0, u64::MAX / 2) && !s.qs.hints().due(1, u64::MAX / 2),
        "a closed timer leaves a hint"
    );
}

#[test]
fn shuttle_two_harts_tick_while_the_timer_moves_and_closes() {
    shuttle::check_random(two_harts_tick_while_the_timer_moves_and_closes, 5000);
}

/// A periodic timer's count is taken while the hart ticks: the take moves the deadline past what it counted (a new generation), so a pop of the period it
/// counted raises nothing. Whatever the order, the one period that passed is seen once: counted by the take, which clears the signal if the expiry raised it.
fn expiry_races_take() {
    let s = setup();
    let every = Spec {
        clock: 0,
        deadline: 10,
        period: 100,
        slack: Some(0),
    };
    set_on(&s.w, s.obj, 0, 0, every);
    let taken = Arc::new(AtomicU64::new(0));
    let taker = {
        let (s, taken) = (clone(&s), taken.clone());
        thread::spawn(move || {
            let g = s.w.read().unwrap();
            let (n, _) = on_timer(&g.reg, s.obj, |t, qs| t.take_on(qs, s.obj, 0, 20)).unwrap();
            taken.store(n, Ordering::SeqCst);
        })
    };
    tick(&s, 0, 20);
    taker.join().unwrap();
    let up = signaled(&s.w, s.obj);
    let n = taken.load(Ordering::SeqCst);
    assert!(
        n == 1 && !up,
        "taken {n}, signalled {up}: the period was seen twice or not at all"
    );
    audit(&s.w);
    assert_eq!(s.qs.next_hard(0), Some(110), "armed for the next period");
}

#[test]
fn shuttle_expiry_races_take() {
    shuttle::check_random(expiry_races_take, 3000);
}

/// A scheduler stand-in: the CPU time of one thread (moved by the "hart" with no lock of the table's) and the alarm the table gave it.
struct Sched {
    cpu: AtomicU64,
    alarm: AtomicU64,
    /// The hart's hit flag: a charge (or the alarm's store, as `HartRq::set_cpu_alarm` does) found the clock at the alarm.
    hit: AtomicBool,
}

impl kcore::cpuclock::CpuSource for Sched {
    fn sync(&self) {}
    fn thread_cpu(&self, _tid: u64) -> Option<u64> {
        Some(self.cpu.load(Ordering::SeqCst))
    }
    fn process_cpu(&self, _tag: kcore::cpuclock::ClockTag) -> Option<u64> {
        None
    }
    fn thread_alarm(&self, _tid: u64, at: u64) {
        self.alarm.store(at, Ordering::SeqCst);
        kcore::sync::fence(Ordering::SeqCst);
        if self.cpu.load(Ordering::SeqCst) >= at {
            self.hit.store(true, Ordering::SeqCst);
        }
    }
    fn process_alarm(&self, _tag: kcore::cpuclock::ClockTag, _at: u64) {}
}

/// A CPU timer is set while the thread it names runs on and the hart's charge looks for the alarm: either the set sees the deadline reached (it fires in the call)
/// or the charge sees the alarm (it raises the hit, and the tick that follows fires it). A deadline crossed and lost to both is the failure.
fn a_set_races_the_charge_of_the_thread() {
    let sched: &'static Sched = Box::leak(Box::new(Sched {
        cpu: AtomicU64::new(0),
        alarm: AtomicU64::new(u64::MAX),
        hit: AtomicBool::new(false),
    }));
    let s = setup();
    s.w.write().unwrap().reg.reg.timers.set_cpu_source(sched);
    let hart = {
        thread::spawn(move || {
            // the thread runs for 150 ns, then the charge reads the alarm
            sched.cpu.store(150, Ordering::SeqCst);
            kcore::sync::fence(Ordering::SeqCst);
            if sched.cpu.load(Ordering::SeqCst) >= sched.alarm.load(Ordering::SeqCst) {
                sched.hit.store(true, Ordering::SeqCst);
            }
        })
    };
    let spec = Spec {
        clock: abi::timer::CLOCK_THREAD_CPU,
        deadline: 100,
        period: 0,
        slack: Some(0),
    };
    {
        let mut g = s.w.write().unwrap();
        let World { reg, table, .. } = &mut *g;
        ipc::timer_set_cpu_in(
            &mut reg.cx(),
            table,
            s.h,
            spec,
            kcore::timer::CpuSubject::Thread(1),
        )
        .unwrap();
    }
    hart.join().unwrap();
    let mut g = s.w.write().unwrap();
    if sched.hit.load(Ordering::SeqCst) {
        ipc::cpu_timers_expire(&mut g.reg.cx());
    }
    let World { reg, table, .. } = &*g;
    assert!(
        ipc::signals_of(reg, table, s.h).unwrap() & abi::signals::SIGNALED != 0,
        "the thread ran past the deadline and neither the set nor the charge noticed"
    );
    ipc::timers_audit(reg).unwrap();
}

#[test]
fn shuttle_a_set_races_the_charge_of_the_thread() {
    shuttle::check_random(a_set_races_the_charge_of_the_thread, 5000);
}

// ---- clock_set (D41, CLK1): the writer's publish under the clock's `OBJ`, then the walk the kernel runs, step by step (a hart's `TIMERQ` to name the timers,
// let go; each timer's `OBJ` to turn it), against the calls on a timer armed on the clock, its close, the expiry and a hart's queue moved to another ----

const WALL: u64 = 1_000;

struct Clocked {
    s: Setup,
    clock: ObjId,
    at: ClockRef,
    clock_handle: Handle,
}

/// A timer armed on `hart` for wall time [`WALL`] on a clock at offset 0, at monotonic time 0.
fn armed_on_a_clock(hart: usize, cancel_on_set: bool) -> Clocked {
    let s = setup();
    let (clock, at, clock_handle) = {
        let mut g = s.w.write().unwrap();
        let World { reg, table, .. } = &mut *g;
        let mut jobs = kcore::job::Jobs::new();
        let h =
            ipc::clock_create_in(&mut reg.cx(), table, &mut Quota::uncharged(&mut jobs)).unwrap();
        let clock = table.get(h).unwrap().obj;
        let at = reg
            .reg
            .with_obj(clock, |o| match o {
                KObj::Clock(c) => Some(c.cell),
                _ => None,
            })
            .flatten()
            .unwrap();
        (clock, at, h)
    };
    let c = Clocked {
        s,
        clock,
        at,
        clock_handle,
    };
    set_wall(&c, hart, 0, cancel_on_set);
    c
}

fn clocked(c: &Clocked) -> Clocked {
    Clocked {
        s: clone(&c.s),
        clock: c.clock,
        at: c.at,
        clock_handle: c.clock_handle,
    }
}

fn set_wall(c: &Clocked, hart: usize, now: u64, cancel_on_set: bool) -> bool {
    let g = c.s.w.read().unwrap();
    let spec = Spec {
        clock: abi::timer::CLOCK_WALL,
        deadline: WALL,
        period: 0,
        slack: Some(0),
    };
    on_timer(&g.reg, c.s.obj, |t, qs| {
        t.set_wall(
            qs,
            c.s.obj,
            hart,
            now,
            spec,
            c.at,
            Default::default(),
            cancel_on_set,
        )
        .1
    })
    .unwrap_or(false)
}

/// The publish of a `clock_set` with a step (`None`: the clock has ended).
fn publish(c: &Clocked, offset: i64) -> Option<Setting> {
    let g = c.s.w.read().unwrap();
    let qs = g.reg.timers.queues()?;
    g.reg
        .with_obj(c.clock, |_| qs.clock_publish(c.at, offset, 0, true))
        .flatten()
}

/// `clock_set` with its walk's two lock holds apart, the world let go between: a close (which takes the world exclusive) can fall between a timer's naming and
/// its turning, which [`clock_set`] holds the world across.
fn clock_set_apart(c: &Clocked, offset: i64, now: u64) {
    let Some(published) = publish(c, offset) else {
        return;
    };
    for hart in 0..2 {
        let (mut cursor, mut end) = (0, None);
        loop {
            let mut named = [None; BATCH];
            let (n, done) =
                c.s.qs
                    .wall_slice(hart, c.at, &mut cursor, &mut end, &mut named);
            for &id in named.iter().take(n).flatten() {
                let g = c.s.w.read().unwrap();
                on_timer(&g.reg, id, |t, qs| t.turn(qs, id, c.at, published, now));
            }
            if done {
                break;
            }
        }
    }
}

/// `clock_set` with a step, at monotonic time `now`: its publish, then the walk the kernel runs, step by step (`ipc::clock_walk_step`).
fn clock_set(c: &Clocked, offset: i64, now: u64) {
    let Some(published) = publish(c, offset) else {
        return;
    };
    let mut walk = ipc::ClockWalk::new(c.at, published);
    let mut ans = Answer::new();
    ans.fit().unwrap();
    loop {
        let g = c.s.w.read().unwrap();
        let mut v = View::new(g.reg.reg.shared(), &g.reg.reg.timers, &mut ans);
        let step = ipc::clock_walk_step(&mut v, &mut walk, now);
        // (no waiter here: what a step wakes is taken from the answer and dropped)
        ans.drain_wakes(g.reg.reg.shared().recs(), &mut |_| {});
        if step.done {
            break;
        }
    }
}

/// `timer_take`'s cancelled answer.
fn take(c: &Clocked) -> bool {
    let g = c.s.w.read().unwrap();
    on_timer(&g.reg, c.s.obj, |t, qs| t.take_cancelled(qs, c.s.obj)).unwrap_or(false)
}

/// Forwards past the deadline against a set of the same deadline: fired by the set, by the walk or by the next tick of its hart, never left waiting for the
/// old time.
fn clock_set_races_timer_set() {
    let c = armed_on_a_clock(1, false);
    let setter = {
        let c = clocked(&c);
        thread::spawn(move || set_wall(&c, 0, 0, false))
    };
    clock_set(&c, 2_000, 0);
    setter.join().unwrap();
    tick(&c.s, 0, 1);
    tick(&c.s, 1, 1);
    assert!(
        signaled(&c.s.w, c.s.obj),
        "a timer waits for the time the old setting gave"
    );
    audit(&c.s.w);
}

#[test]
fn shuttle_clock_set_races_timer_set() {
    shuttle::check_random(clock_set_races_timer_set, 5000);
}

/// A step is told to one taker, once, whether the take falls before the walk reached the timer or after.
fn clock_set_races_take() {
    let c = armed_on_a_clock(0, true);
    let told = Arc::new(AtomicU64::new(0));
    let taker = {
        let (c, told) = (clocked(&c), told.clone());
        thread::spawn(move || {
            told.fetch_add(u64::from(take(&c)), Ordering::SeqCst);
        })
    };
    clock_set(&c, 10, 0);
    taker.join().unwrap();
    let up = signaled(&c.s.w, c.s.obj);
    let first = told.load(Ordering::SeqCst);
    assert_eq!(
        u64::from(up),
        1 - first,
        "the signal and the answer still owed disagree"
    );
    assert_eq!(first + u64::from(take(&c)), 1, "a step is told once");
    assert!(!take(&c) && !signaled(&c.s.w, c.s.obj));
    audit(&c.s.w);
}

#[test]
fn shuttle_clock_set_races_take() {
    shuttle::check_random(clock_set_races_take, 5000);
}

/// A cancel against a step past the deadline: cancelled last or first, the timer is quiet.
fn clock_set_races_cancel() {
    let c = armed_on_a_clock(0, true);
    let canceller = {
        let c = clocked(&c);
        thread::spawn(move || cancel(&c.s.w, c.s.obj))
    };
    clock_set(&c, 2_000, 0);
    canceller.join().unwrap();
    tick(&c.s, 0, 5_000);
    assert!(!signaled(&c.s.w, c.s.obj), "a cancelled timer was heard");
    assert_eq!(c.s.qs.homed(0), 1);
    audit(&c.s.w);
}

#[test]
fn shuttle_clock_set_races_cancel() {
    shuttle::check_random(clock_set_races_cancel, 5000);
}

/// A close of the timer, and of the clock's last handle, against the walk: nothing is turned after it, and no entry or hint is left.
fn clock_set_races_close() {
    let c = armed_on_a_clock(0, false);
    let closer = {
        let c = clocked(&c);
        thread::spawn(move || {
            close(&c.s.w, c.s.h);
            let mut g = c.s.w.write().unwrap();
            let World { reg, table, .. } = &mut *g;
            table.close(&mut reg.cx(), c.clock_handle).unwrap();
        })
    };
    clock_set(&c, 2_000, 0);
    closer.join().unwrap();
    assert_eq!(c.s.qs.homed(0), 0, "a closed timer is in a queue");
    assert!(!c.s.qs.hints().due(0, u64::MAX / 2));
    assert!(c.s.qs.clock_read(c.at).is_none(), "a closed clock is read");
    audit(&c.s.w);
}

#[test]
fn shuttle_clock_set_races_close() {
    shuttle::check_random(clock_set_races_close, 5000);
}

/// The same close between a slice's naming of the timer and its turn.
fn clock_set_apart_races_close() {
    let c = armed_on_a_clock(0, false);
    let closer = {
        let c = clocked(&c);
        thread::spawn(move || close(&c.s.w, c.s.h))
    };
    clock_set_apart(&c, 2_000, 0);
    closer.join().unwrap();
    assert_eq!(c.s.qs.homed(0), 0, "a closed timer is in a queue");
    audit(&c.s.w);
}

#[test]
fn shuttle_clock_set_apart_races_close() {
    shuttle::check_random(clock_set_apart_races_close, 5000);
}

/// A step backwards against the tick that finds the deadline passed by the old setting: fired by that tick, or keyed for the new time and fired then.
fn clock_set_backwards_races_expiry() {
    let c = armed_on_a_clock(0, false);
    let ticker = {
        let c = clocked(&c);
        thread::spawn(move || tick(&c.s, 0, WALL))
    };
    clock_set(&c, -500, WALL);
    ticker.join().unwrap();
    if !signaled(&c.s.w, c.s.obj) {
        tick(&c.s, 0, WALL + 499);
        assert!(!signaled(&c.s.w, c.s.obj), "fired before the wall deadline");
        tick(&c.s, 0, WALL + 500);
    }
    assert!(signaled(&c.s.w, c.s.obj));
    assert_eq!(c.s.fired.load(Ordering::SeqCst), 1);
    audit(&c.s.w);
}

#[test]
fn shuttle_clock_set_backwards_races_expiry() {
    shuttle::check_random(clock_set_backwards_races_expiry, 5000);
}

/// A hart goes offline under the walk, its timer moved to one the walk may have passed: keyed by the new setting by the move, fired by the next tick there.
fn clock_set_races_a_hart_going_offline() {
    let c = armed_on_a_clock(1, false);
    let mover = {
        let c = clocked(&c);
        thread::spawn(move || {
            let g = c.s.w.read().unwrap();
            on_timer(&g.reg, c.s.obj, |t, qs| t.carry(qs, c.s.obj, 1, 0));
        })
    };
    clock_set(&c, 2_000, 0);
    mover.join().unwrap();
    tick(&c.s, 0, 1);
    assert!(signaled(&c.s.w, c.s.obj), "the moved timer was missed");
    assert_eq!(c.s.qs.homed(1), 0);
    audit(&c.s.w);
}

#[test]
fn shuttle_clock_set_races_a_hart_going_offline() {
    shuttle::check_random(clock_set_races_a_hart_going_offline, 5000);
}

/// A `clock_new` that found a chunk full against a `clock_retire` of one of its cells: the search's mark does not pass the freed cell, so no chunk is made
/// while one has room.
fn clock_new_races_clock_retire() {
    let s = setup();
    let cells: std::vec::Vec<ClockRef> = (0..CHUNK).map(|_| s.qs.clock_new().unwrap()).collect();
    let retirer = {
        let (qs, cell) = (s.qs.clone(), cells[0]);
        thread::spawn(move || qs.clock_retire(cell))
    };
    s.qs.clock_new().unwrap();
    retirer.join().unwrap();
    // (the chunk's cells but one, and the searcher's)
    let made = s.qs.clock_chunks_made();
    for _ in 0..made * CHUNK - CHUNK {
        s.qs.clock_new().unwrap();
    }
    assert_eq!(s.qs.clock_chunks_made(), made, "a freed cell was passed");
}

#[test]
fn shuttle_clock_new_races_clock_retire() {
    shuttle::check_random(clock_new_races_clock_retire, 5000);
}
