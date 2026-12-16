//! CPU-time clocks for timers (OF2, KERNEL-V1-SPEC 3.6 as amended 2026-12-03): the timer table and the real scheduler (`Sched2` over the model's run queues, with a
//! virtual clock) driven the way the kernel drives them, against a reference that knows only which thread ran when.
//!
//! The world is a machine of one to four harts, each with at most one thread pinned to it (so that the reference can say who ran from the threads' own states),
//! the threads in one or two processes (a `ClockTable` record each), a clock that moves from event to event (each hart's `next_event_on`, plus the harness's own
//! actions), and each hart's timer interrupt delivered up to [`LAT`] after the time it asked for. A timer interrupt does what the kernel's does: charge the hart's
//! thread, and if a charge found a CPU clock at its alarm (`take_cpu_hit`), expire the CPU timers; then the scheduler's tick.
//!
//! What must hold, after every step:
//! * **never early**: a CPU timer fires only when the reference CPU time of its subject has reached its deadline (a spinning thread's time passes with the wall
//!   clock, a sleeping, blocked or ended one's does not, a process's passes `k` times as fast with `k` of its threads running);
//! * **not late**: a timer fires within [`LAT`] (the interrupt latency of the model) of the instant the reference clock reached its deadline;
//! * the clock the timer table reads (`clock_time`, what `timer_take` and the TIMER topic use) equals the reference;
//! * the table's own audit, and no CPU timer in its list that is not armed.
//!
//! Mutation checks (each done once by hand, see the PR): a CPU alarm armed as a wall-clock time (the sleeping-thread test and the random runs fail "early"); a
//! process's alarm armed for `remaining` instead of `remaining / k` (the three-thread test and the random runs fail "late"); a charge that does not add to the
//! process's clock (the process tests fail); an `expire_cpu` that leaves a one-shot in the list (the audit fails).
mod common;
use common::{Rng, SEEDS};
use kcore::cpuclock::{CpuSource, NEVER as NO_ALARM};
use kcore::object::ObjId;
use kcore::sched2::{FixedPrio, SchedAttr, MS};
use kcore::sched_smp::Sched2;
use kcore::timer::{CpuSubject, Spec, Subject, BATCH, NEVER, SCAN_SUBJECTS};
mod timertab;
use std::sync::atomic::{AtomicU64, Ordering};
use timertab::Tab;

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

thread_local! {
    /// The allocations made by this thread (the counting allocator below).
    static ALLOCS: Cell<u64> = const { Cell::new(0) };
    /// The bytes this thread's allocations hold now (allocated less freed: another thread's free of this one's block makes it drift, so a test reads it
    /// only around work it does alone).
    static LIVE: Cell<i64> = const { Cell::new(0) };
}

struct Counting;
// SAFETY: it only counts and forwards to the system allocator.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        ALLOCS.with(|c| c.set(c.get() + 1));
        LIVE.with(|c| c.set(c.get() + l.size() as i64));
        System.alloc(l)
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        LIVE.with(|c| c.set(c.get() - l.size() as i64));
        System.dealloc(p, l)
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
        ALLOCS.with(|c| c.set(c.get() + 1));
        LIVE.with(|c| c.set(c.get() + n as i64 - l.size() as i64));
        System.realloc(p, l, n)
    }
}
#[global_allocator]
static COUNTING: Counting = Counting;

fn live() -> i64 {
    LIVE.with(Cell::get)
}

fn allocs() -> u64 {
    ALLOCS.with(Cell::get)
}

static NOW: AtomicU64 = AtomicU64::new(0);
/// How many timers fired in the random runs (the runs must do something).
static FIRED: AtomicU64 = AtomicU64::new(0);
/// (one clock for the whole file: the tests take turns)
static TURN: std::sync::Mutex<()> = std::sync::Mutex::new(());
fn clock() -> u64 {
    NOW.load(Ordering::SeqCst)
}

/// The model's interrupt latency: a hart takes its timer interrupt up to this long after the time it armed.
const LAT: u64 = 40_000;

type Sched = Sched2<FixedPrio>;

/// The scheduler as the timer table's CPU source: what `kcore::sched_smp`'s own impl does (it needs a `Sync` scheduler, which the model's run queues, in `RefCell`s,
/// are not), through the same methods. The tests are single-threaded.
struct Src(Sched);
// SAFETY: the tests that use it run on one thread at a time (the `TURN` lock), and the value is leaked, so no reference outlives it.
unsafe impl Sync for Src {}
impl CpuSource for Src {
    fn sync(&self) {
        self.0.charge_all();
    }
    fn thread_cpu(&self, tid: u64) -> Option<u64> {
        self.0.cpu_of(tid)
    }
    fn process_cpu(&self, tag: u32) -> Option<u64> {
        self.0.clock_table().accrued(tag)
    }
    fn thread_alarm(&self, tid: u64, at: u64) {
        let _ = self.0.set_cpu_alarm(tid, at);
    }
    fn process_alarm(&self, tag: u32, at: u64) {
        self.0.set_process_alarm(tag, at);
    }
}

fn attr(prio: u8) -> SchedAttr {
    SchedAttr { prio, rr: false }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Act {
    Spin,
    /// Asleep until a time (the scheduler's sleep).
    Sleep,
    /// Blocked until the harness wakes it (what a suspended thread is to the scheduler).
    Blocked,
    Ended,
}

struct Th {
    tid: u64,
    hart: usize,
    proc_: usize,
    act: Act,
    /// The reference: nanoseconds this thread has run.
    cpu: u64,
}

struct Tm {
    slot: u32,
    subject: Subject,
    cpu_subject: CpuSubject,
    deadline: u64,
    /// `None` while it waits; the wall time it fired at.
    fired: Option<u64>,
    /// When the reference clock of its subject reached the deadline (once it has).
    reached: Option<u64>,
}

struct World {
    s: &'static Src,
    t: Tab,
    harts: usize,
    now: u64,
    th: Vec<Th>,
    tags: Vec<u32>,
    tm: Vec<Tm>,
    /// Per hart: the time its next interrupt is delivered, if it has asked for one.
    irq: Vec<Option<(u64, u64)>>,
    rng: Rng,
    lat: u64,
}

fn obj_of(slot: u32) -> ObjId {
    ObjId::from_words([u64::from(slot), 0]).unwrap()
}

impl World {
    fn new(harts: usize, procs: usize, seed: u64, lat: u64) -> World {
        NOW.store(1_000_000, Ordering::SeqCst);
        let s: &'static Src = Box::leak(Box::new(Src(
            Sched2::new(harts, FixedPrio::new).with_clock(clock)
        )));
        let tags = (0..procs)
            .map(|_| s.0.clock_table().alloc().unwrap())
            .collect();
        let mut t = Tab::new(harts);
        t.set_cpu_source(s);
        World {
            s,
            t,
            harts,
            now: 1_000_000,
            th: Vec::new(),
            tags,
            tm: Vec::new(),
            irq: vec![None; harts],
            rng: Rng::new(seed),
            lat,
        }
    }

    fn settle(&mut self) {
        for h in 0..self.harts {
            self.s.0.reschedule_on(h);
            self.s.0.switched(h);
        }
        let _ = self.s.0.take_pokes();
        self.arm();
    }

    /// Spawn a thread pinned to `hart`, in process `proc_` (the process clock's thread count is the kernel's `thread_started`).
    fn spawn(&mut self, hart: usize, proc_: usize, prio: u8) -> usize {
        let tag = self.tags[proc_];
        let tid = self
            .s
            .0
            .spawn_on_clocked(hart, attr(prio), Some(hart), tag)
            .unwrap();
        self.s.0.clock_table().thread_started(tag);
        self.th.push(Th {
            tid,
            hart,
            proc_,
            act: Act::Spin,
            cpu: 0,
        });
        self.settle();
        self.th.len() - 1
    }

    fn running(&self, i: usize) -> bool {
        let t = &self.th[i];
        t.act == Act::Spin && self.s.0.current_on(t.hart) == t.tid
    }

    /// The reference CPU time of a subject now.
    fn ref_cpu(&self, sub: Subject) -> u64 {
        match sub {
            Subject::Thread(tid) => self.th.iter().find(|t| t.tid == tid).map_or(0, |t| t.cpu),
            Subject::Process(tag) => {
                let p = self.tags.iter().position(|&x| x == tag).unwrap();
                self.th.iter().filter(|t| t.proc_ == p).map(|t| t.cpu).sum()
            }
            Subject::None => 0,
        }
    }

    /// How fast the reference clock of `sub` runs now (threads running).
    fn rate(&self, sub: Subject) -> u64 {
        (0..self.th.len())
            .filter(|&i| {
                self.running(i)
                    && match sub {
                        Subject::Thread(tid) => self.th[i].tid == tid,
                        Subject::Process(tag) => self.tags[self.th[i].proc_] == tag,
                        Subject::None => false,
                    }
            })
            .count() as u64
    }

    /// Each hart's next interrupt: the time its scheduler asks for (and the latency it will be late by, kept until it is taken).
    fn arm(&mut self) {
        for h in 0..self.harts {
            let ev = self.s.0.next_event_on(h);
            self.irq[h] = match (ev, self.irq[h]) {
                (None, _) => None,
                (Some(e), Some((asked, due))) if asked == e => Some((asked, due)),
                (Some(e), _) => {
                    let lat = if self.lat == 0 {
                        0
                    } else {
                        self.rng.below(self.lat + 1)
                    };
                    Some((e, e.max(self.now) + lat))
                }
            };
        }
    }

    /// Move the wall clock to `t`: the threads that ran, ran for it (the reference), the timers' reference clocks are looked at for crossing.
    fn segment(&mut self, t: u64) {
        let dt = t - self.now;
        if dt > 0 {
            let running: Vec<usize> = (0..self.th.len()).filter(|&i| self.running(i)).collect();
            // (the instants the reference clocks of waiting timers cross their deadlines in this segment)
            for k in 0..self.tm.len() {
                if self.tm[k].fired.is_some() || self.tm[k].reached.is_some() {
                    continue;
                }
                let sub = self.tm[k].subject;
                let now = self.ref_cpu(sub);
                let rate = self.rate(sub);
                if rate > 0 && now + rate * dt >= self.tm[k].deadline {
                    let need = self.tm[k].deadline.saturating_sub(now);
                    self.tm[k].reached = Some(self.now + need.div_ceil(rate));
                } else if now >= self.tm[k].deadline {
                    self.tm[k].reached = Some(self.now);
                }
            }
            for i in running {
                self.th[i].cpu += dt;
            }
        }
        self.now = t;
        NOW.store(t, Ordering::SeqCst);
    }

    /// What the kernel's `timer_interrupt` does on hart `h`.
    fn interrupt(&mut self, h: usize) {
        // (the wall-clock timers of the table come first, as the kernel's tick does them: a CPU timer must never be among them)
        let mut wall = [None; BATCH];
        let n = self.t.expire(h, self.now, &mut wall);
        self.record(&wall[..n]);
        self.s.0.charge_now(h);
        let hits = self.s.0.cpu_poll(h);
        if hits.any() {
            let mut out = [None; BATCH];
            let (n, again) = self.t.expire_cpu_again(hits, &mut out);
            self.record(&out[..n]);
            if again.any() {
                self.s.0.raise_cpu_hits(h, again);
            }
        }
        self.s.0.tick_on(h, self.now);
        self.irq[h] = None;
        self.sync_sleepers();
        self.settle();
    }

    /// A sleeping thread whose sleep ended is running again (the scheduler's own wake): the reference follows the scheduler's state.
    fn sync_sleepers(&mut self) {
        for t in &mut self.th {
            if t.act == Act::Sleep && self.s.0.state(t.tid) != Some(kcore::sched::State::Blocked) {
                t.act = Act::Spin;
            }
        }
    }

    fn record(&mut self, fired: &[Option<ObjId>]) {
        for o in fired.iter().flatten() {
            let k = self
                .tm
                .iter()
                .position(|m| obj_of(m.slot) == *o)
                .expect("a fired timer is one we made");
            assert!(self.tm[k].fired.is_none(), "timer {k} fired twice");
            self.tm[k].fired = Some(self.now);
            FIRED.fetch_add(1, Ordering::Relaxed);
            // never early: at this instant the reference clock of the subject has reached the deadline (a gone subject fires by its own rule: checked elsewhere)
            if self.tm[k].cpu_subject != CpuSubject::Gone {
                let sub = self.tm[k].subject;
                let ref_now = self.ref_cpu(sub);
                assert!(
                    ref_now >= self.tm[k].deadline,
                    "timer {k} on {sub:?} fired early: the subject has run {ref_now}, the deadline is {} (wall {})",
                    self.tm[k].deadline,
                    self.now
                );
            }
        }
    }

    /// The checks that hold after every step.
    fn check(&self) {
        for (k, m) in self.tm.iter().enumerate() {
            if m.fired.is_none() {
                if let Some(r) = m.reached {
                    assert!(
                        self.now <= r + self.lat + kcore::cpuclock::MIN_STEP + 1,
                        "timer {k} on {:?} is late: its subject reached the deadline at {r}, now {} (latency bound {})",
                        m.subject,
                        self.now,
                        self.lat
                    );
                }
            }
        }
        self.t.audit().unwrap();
        self.s.0.audit(false).unwrap();
    }

    /// The table's reading of each clock against the reference. It brings the scheduler's accounts up to date (a reader of a CPU clock does), which the kernel's
    /// interrupts do not do at every step, so it is not part of `check` (which must see the machine as the interrupts leave it).
    fn check_readings(&self) {
        for m in &self.tm {
            if m.cpu_subject != CpuSubject::Gone {
                let want = self.ref_cpu(m.subject);
                let got = self.t.clock_time(m.slot, 0);
                assert_eq!(got, want, "clock_time of {:?}", m.subject);
            }
        }
    }

    /// Run the machine to wall time `until`, interrupts as they come.
    fn run_to(&mut self, until: u64) {
        loop {
            let next = self
                .irq
                .iter()
                .flatten()
                .map(|&(_, due)| due)
                .min()
                .filter(|&d| d <= until);
            let Some(due) = next else { break };
            let due = due.max(self.now);
            self.segment(due);
            for h in 0..self.harts {
                if self.irq[h].is_some_and(|(_, d)| d <= self.now) {
                    self.interrupt(h);
                }
            }
            self.check();
        }
        self.segment(until);
        // (a charge up to now, so the readings below are the machine's now)
        self.s.0.charge_all();
        self.check();
        self.check_readings();
    }

    fn make_timer(&mut self) -> u32 {
        self.t.alloc(0, 0).unwrap()
    }

    /// `timer_set` on a CPU clock of `sub`, at an absolute CPU time `deadline`.
    fn set(&mut self, slot: u32, sub: Subject, deadline: u64) -> Result<(), abi::status::Status> {
        self.set_every(slot, sub, deadline, 0)
    }

    /// `set`, with a period.
    fn set_every(
        &mut self,
        slot: u32,
        sub: Subject,
        deadline: u64,
        period: u64,
    ) -> Result<(), abi::status::Status> {
        let (clock, cs) = match sub {
            Subject::Thread(t) => (abi::timer::CLOCK_THREAD_CPU, CpuSubject::Thread(t)),
            Subject::Process(p) => (abi::timer::CLOCK_PROCESS_CPU, CpuSubject::Process(p)),
            Subject::None => unreachable!(),
        };
        let spec = Spec {
            clock,
            deadline,
            period,
            slack: None,
        };
        self.t.set_cpu(slot, spec, cs)?;
        // (the pokes the call owes are served at once: the harts look again)
        self.settle();
        let now_ref = self.ref_cpu(sub);
        self.tm.retain(|m| m.slot != slot);
        let fired_now = self.t.signaled(slot);
        self.tm.push(Tm {
            slot,
            subject: sub,
            cpu_subject: cs,
            deadline,
            fired: fired_now.then_some(self.now),
            reached: (now_ref >= deadline).then_some(self.now),
        });
        if fired_now {
            assert!(
                now_ref >= deadline,
                "a timer set fires in the call only if the deadline was reached"
            );
        }
        Ok(())
    }
}

// ---- hand-derived scenarios ----

#[test]
fn only_the_spinning_threads_timer_fires_on_time() {
    let _t = TURN.lock().unwrap_or_else(|e| e.into_inner());
    // two harts: a spinner on hart 0, a thread on hart 1 that sleeps for a second (its CPU time stays 0)
    let mut w = World::new(2, 1, 1, 0);
    let spin = w.spawn(0, 0, 10);
    let z = w.spawn(1, 0, 10);
    // the sleeper sleeps until 2 s: it is current on hart 1, so it can sleep
    w.s.0.prepare_block_on(1).unwrap();
    assert!(w.s.0.sleep_until_on(1, 2_000_000_000).unwrap());
    w.th[z].act = Act::Sleep;
    w.settle();
    let (a, b) = (w.make_timer(), w.make_timer());
    let (ts, tz) = (
        Subject::Thread(w.th[spin].tid),
        Subject::Thread(w.th[z].tid),
    );
    w.set(a, ts, 100 * MS).unwrap();
    w.set(b, tz, 100 * MS).unwrap();
    w.run_to(w.now + 150 * MS);
    let fired_a = w.tm.iter().find(|m| m.slot == a).unwrap().fired;
    let fired_b = w.tm.iter().find(|m| m.slot == b).unwrap().fired;
    // the spinner's timer fired 100 ms after the set (CPU time 100 ms), within the latency
    let t0 = 1_000_000;
    let at = fired_a.expect("the spinning thread's timer fires");
    assert!(
        (t0 + 100 * MS..=t0 + 100 * MS + LAT).contains(&at),
        "fired at {at}"
    );
    // the sleeper has run nothing in 150 ms: its timer (the same 100 ms) has not fired, as a wall-clock timer would have
    assert_eq!(fired_b, None, "a sleeping thread's CPU clock does not run");
    assert_eq!(w.ref_cpu(tz), 0);
}

#[test]
fn a_process_timer_counts_all_its_threads() {
    let _t = TURN.lock().unwrap_or_else(|e| e.into_inner());
    // three threads of one process on three harts, a fourth of another process: the process clock runs three times as fast as the wall clock
    let mut w = World::new(4, 2, 2, 0);
    for h in 0..3 {
        w.spawn(h, 0, 10);
    }
    w.spawn(3, 1, 10);
    let slot = w.make_timer();
    let p0 = Subject::Process(w.tags[0]);
    let p1 = Subject::Process(w.tags[1]);
    let other = w.make_timer();
    let t0 = w.now;
    w.set(slot, p0, 90 * MS).unwrap();
    w.set(other, p1, 90 * MS).unwrap();
    w.run_to(t0 + 60 * MS);
    let at = w.tm.iter().find(|m| m.slot == slot).unwrap().fired.unwrap();
    // 90 ms of process CPU time at three threads' rate: 30 ms of wall time (not 90)
    assert!(
        (t0 + 30 * MS..=t0 + 30 * MS + LAT).contains(&at),
        "the process timer fired at +{} ms",
        (at - t0) / MS
    );
    // the other process has one running thread: its 90 ms are 90 ms of wall time, which have not passed
    assert_eq!(w.tm.iter().find(|m| m.slot == other).unwrap().fired, None);
    w.run_to(t0 + 100 * MS);
    let at =
        w.tm.iter()
            .find(|m| m.slot == other)
            .unwrap()
            .fired
            .unwrap();
    assert!((t0 + 90 * MS..=t0 + 90 * MS + LAT).contains(&at));
}

#[test]
fn time_a_thread_is_blocked_does_not_count() {
    let _t = TURN.lock().unwrap_or_else(|e| e.into_inner());
    // one thread that runs 20 ms, is blocked (suspended) for 80 ms and runs on: its 50 ms of CPU time are passed at wall time 20 + 80 + 30
    let mut w = World::new(1, 1, 3, 0);
    let a = w.spawn(0, 0, 10);
    let (th_t, p_t) = (Subject::Thread(w.th[a].tid), Subject::Process(w.tags[0]));
    let (s1, s2) = (w.make_timer(), w.make_timer());
    let t0 = w.now;
    w.set(s1, th_t, 50 * MS).unwrap();
    w.set(s2, p_t, 50 * MS).unwrap();
    w.run_to(t0 + 20 * MS);
    w.s.0.charge_all();
    w.s.0.prepare_block_on(0).unwrap();
    assert!(w.s.0.block_on(0).unwrap());
    w.th[a].act = Act::Blocked;
    w.settle();
    w.run_to(t0 + 100 * MS);
    assert!(
        w.tm.iter().all(|m| m.fired.is_none()),
        "a blocked thread's CPU time does not pass"
    );
    w.s.0.wake_on(0, w.th[a].tid).unwrap();
    w.th[a].act = Act::Spin;
    w.settle();
    w.run_to(t0 + 140 * MS);
    for m in &w.tm {
        let at = m.fired.expect("it fired once the thread ran on");
        assert!(
            (t0 + 130 * MS..=t0 + 130 * MS + LAT).contains(&at),
            "fired at +{} ms",
            (at - t0) / MS
        );
    }
}

#[test]
fn a_deadline_already_reached_fires_in_the_call_and_a_later_one_waits() {
    let _t = TURN.lock().unwrap_or_else(|e| e.into_inner());
    let mut w = World::new(1, 1, 4, 0);
    let a = w.spawn(0, 0, 10);
    w.run_to(w.now + 10 * MS);
    let sub = Subject::Thread(w.th[a].tid);
    let (s1, s2) = (w.make_timer(), w.make_timer());
    w.s.0.charge_all();
    w.set(s1, sub, 5 * MS).unwrap(); // (10 ms have run)
    assert!(w.t.signaled(s1));
    w.set(s2, sub, 500 * MS).unwrap();
    assert!(!w.t.signaled(s2));
    assert_eq!(w.t.cpu_armed(), 1, "the fired one-shot left the list");
    // cancel and a set on another clock leave the list too
    w.t.cancel(s2);
    assert_eq!(w.t.cpu_armed(), 0);
    w.t.audit().unwrap();
    // and the alarm went with it: nothing asks the hart to look
    assert_eq!(w.s.0.record(w.th[a].tid).unwrap().cpu_alarm, NO_ALARM);
}

#[test]
fn a_periodic_cpu_timer_counts_its_periods_in_cpu_time() {
    let _t = TURN.lock().unwrap_or_else(|e| e.into_inner());
    let mut w = World::new(1, 1, 6, 0);
    let a = w.spawn(0, 0, 10);
    let sub = Subject::Thread(w.th[a].tid);
    let s = w.make_timer();
    w.set_every(s, sub, 10 * MS, 10 * MS).unwrap();
    // 35 ms of CPU time: fired at 10 ms, three periods have passed (10, 20, 30)
    w.run_to(w.now + 35 * MS);
    assert!(w.t.signaled(s));
    let now = w.t.clock_time(s, 0);
    let (n, _) = w.t.take_on(s, 0, now);
    assert_eq!(n, 3, "the periods that passed in CPU time");
    assert!(!w.t.signaled(s));
    // the deadline moved to the next period not yet passed (40 ms of CPU time), and the timer waits for it
    let r = w.t.reading(s, now).unwrap();
    assert_eq!((r.armed, r.deadline), (true, 40 * MS));
    w.s.0.charge_all();
    w.tm[0].fired = None;
    w.tm[0].reached = None;
    w.tm[0].deadline = 40 * MS;
    w.settle();
    w.run_to(w.now + 4 * MS);
    assert!(!w.t.signaled(s), "35 + 4 ms of CPU time is before 40");
    w.run_to(w.now + 2 * MS);
    assert!(w.t.signaled(s), "and 35 + 6 ms is after it");
}

#[test]
fn a_subject_that_ends_fires_its_timers_once_and_disarms_them() {
    let _t = TURN.lock().unwrap_or_else(|e| e.into_inner());
    let mut w = World::new(2, 1, 5, 0);
    let a = w.spawn(0, 0, 10);
    let b = w.spawn(1, 0, 10);
    let (ta, pa) = (Subject::Thread(w.th[a].tid), Subject::Process(w.tags[0]));
    let (s1, s2, s3) = (w.make_timer(), w.make_timer(), w.make_timer());
    w.set(s1, ta, 10_000 * MS).unwrap();
    w.set(s2, pa, 10_000 * MS).unwrap();
    w.set(s3, Subject::Thread(w.th[b].tid), 10_000 * MS)
        .unwrap();
    w.run_to(w.now + 5 * MS);
    // thread a ends (its last interval charged, then it exits and is reaped); the kernel then says its subject is gone
    w.s.0.charge_all();
    w.s.0.exit_on(0).unwrap();
    w.th[a].act = Act::Ended;
    w.settle();
    w.s.0.reap(w.th[a].tid).unwrap();
    w.s.0.clock_table().thread_ended(w.tags[0]);
    let mut out = [None; BATCH];
    let n = w.t.subject_gone(ta, &mut out);
    assert_eq!(n, 1);
    assert_eq!(out[0], Some(obj_of(s1)));
    assert!(
        w.t.signaled(s1),
        "a waiter on the timer wakes: it is signalled"
    );
    let r = w.t.reading(s1, 0).unwrap();
    assert!(!r.armed, "and it is disarmed: it will not fire again");
    assert_eq!(r.expirations, 1);
    assert_eq!(w.t.cpu_armed(), 2);
    // the process goes with its last thread
    w.s.0.charge_all();
    w.s.0.exit_on(1).unwrap();
    w.settle();
    w.s.0.reap(w.th[b].tid).unwrap();
    let n = w.t.subject_gone(Subject::Thread(w.th[b].tid), &mut out);
    assert_eq!(n, 1);
    let n = w.t.subject_gone(pa, &mut out);
    assert_eq!(n, 1);
    assert_eq!(out[0], Some(obj_of(s2)));
    assert_eq!(w.t.cpu_armed(), 0);
    w.t.audit().unwrap();
    // a set on a subject that is gone fires in the call, by the same rule
    let s4 = w.make_timer();
    let spec = Spec {
        clock: abi::timer::CLOCK_THREAD_CPU,
        deadline: 1,
        period: 0,
        slack: None,
    };
    assert!(w.t.set_cpu(s4, spec, CpuSubject::Gone).unwrap());
    assert!(w.t.signaled(s4));
    // a thread the scheduler no longer knows (reaped) is gone too
    let s5 = w.make_timer();
    assert!(w
        .t
        .set_cpu(
            s5,
            Spec {
                deadline: 10_000 * MS,
                ..spec
            },
            CpuSubject::Thread(w.th[a].tid)
        )
        .unwrap());
    assert!(w.t.signaled(s5));
    assert_eq!(w.t.cpu_armed(), 0);
}

// ---- KLIM2: no count, a bucket indexed by subject and deadline ----

/// Clocks the tests set by hand: thread `tid`'s and process `tag`'s CPU time, for as many subjects as a test wants.
struct Fake {
    thread: Vec<AtomicU64>,
    process: Vec<AtomicU64>,
    /// The alarm the table last gave each thread (`u64::MAX`: none).
    alarm: Vec<AtomicU64>,
}

impl CpuSource for Fake {
    fn sync(&self) {}
    fn thread_cpu(&self, tid: u64) -> Option<u64> {
        self.thread
            .get(tid as usize)
            .map(|c| c.load(Ordering::SeqCst))
    }
    fn process_cpu(&self, tag: u32) -> Option<u64> {
        self.process
            .get(tag as usize)
            .map(|c| c.load(Ordering::SeqCst))
    }
    fn thread_alarm(&self, tid: u64, at: u64) {
        if let Some(a) = self.alarm.get(tid as usize) {
            a.store(at, Ordering::SeqCst);
        }
    }
    fn process_alarm(&self, _: u32, _: u64) {}
}

/// A table with `threads` thread clocks and `procs` process clocks (ids from 1), all at 0.
fn fake_tab(threads: usize, procs: usize) -> (Tab, &'static Fake) {
    let f: &'static Fake = Box::leak(Box::new(Fake {
        thread: (0..=threads).map(|_| AtomicU64::new(0)).collect(),
        process: (0..=procs).map(|_| AtomicU64::new(0)).collect(),
        alarm: (0..=threads).map(|_| AtomicU64::new(u64::MAX)).collect(),
    }));
    let mut t = Tab::new(1);
    t.set_cpu_source(f);
    (t, f)
}

fn cpu_spec(sub: Subject, deadline: u64) -> (Spec, CpuSubject) {
    match sub {
        Subject::Thread(t) => (
            Spec {
                clock: abi::timer::CLOCK_THREAD_CPU,
                deadline,
                period: 0,
                slack: None,
            },
            CpuSubject::Thread(t),
        ),
        Subject::Process(p) => (
            Spec {
                clock: abi::timer::CLOCK_PROCESS_CPU,
                deadline,
                period: 0,
                slack: None,
            },
            CpuSubject::Process(p),
        ),
        Subject::None => unreachable!(),
    }
}

/// Expire with `hits` and go on while the interrupt would raise its hit again; the timers raised, in order. Bounded: a walk of a few hundred subjects.
fn expire_all(t: &mut Tab, mut hits: kcore::cpuclock::CpuHits) -> Vec<ObjId> {
    let mut fired = Vec::new();
    for _ in 0..100_000 {
        let mut out = [None; BATCH];
        let (n, again) = t.expire_cpu_again(hits, &mut out);
        fired.extend(out[..n].iter().flatten().copied());
        if !again.any() {
            return fired;
        }
        hits = again;
    }
    panic!("the walk did not finish");
}

/// 10,000 timers over 100 threads and 10 processes arm (the 257th used to be QUOTA) and fire as the clocks reach their deadlines, as a reference that
/// knows only subject, deadline and clock says.
#[test]
fn ten_thousand_cpu_timers_arm_and_fire() {
    let (mut t, f) = fake_tab(100, 10);
    let subjects: Vec<Subject> = (1..=100u64)
        .map(Subject::Thread)
        .chain((1..=10u32).map(Subject::Process))
        .collect();
    let mut dl = Vec::new();
    let slots: Vec<u32> = (0..10_000u64)
        .map(|i| {
            let s = t.alloc(0, 0).unwrap();
            let sub = subjects[(i % 110) as usize];
            let deadline = 1_000 + (i * 7919) % 5_000;
            let (spec, cs) = cpu_spec(sub, deadline);
            t.set_cpu(s, spec, cs).unwrap();
            dl.push((sub, deadline));
            s
        })
        .collect();
    assert_eq!(t.cpu_armed(), 10_000);
    t.audit().unwrap();
    // nothing is due at 500; at 3,000 exactly those with deadlines up to it are
    let mut fired_so_far = std::collections::HashSet::new();
    for clock in [500u64, 3_000, 9_000] {
        for c in f.thread.iter().chain(f.process.iter()) {
            c.store(clock, Ordering::SeqCst);
        }
        let got = expire_all(&mut t, kcore::cpuclock::CpuHits::all());
        let mut got_set = std::collections::HashSet::new();
        for o in &got {
            assert!(got_set.insert(*o), "a timer fired twice");
        }
        let want: std::collections::HashSet<ObjId> = slots
            .iter()
            .zip(&dl)
            .filter(|(s, (_, d))| *d <= clock && !fired_so_far.contains(&obj_of(**s)))
            .map(|(s, _)| obj_of(*s))
            .collect();
        assert_eq!(got_set, want, "at clock {clock}");
        fired_so_far.extend(got_set);
        t.audit().unwrap();
        assert_eq!(t.cpu_armed(), 10_000 - fired_so_far.len());
    }
    assert_eq!(t.cpu_armed(), 0);
    assert_eq!(fired_so_far.len(), 10_000);
}

/// What one subject's expiry does in the maps does not depend on how many timers other subjects have armed: the same count with 100 and with 10,000 (it was
/// linear in a bucket), and at most what the batch needs.
#[test]
fn expiry_work_does_not_grow_with_timers() {
    let mut counts = Vec::new();
    for others in [100usize, 10_000] {
        let (mut t, f) = fake_tab(200, 1);
        // (timers on other subjects, which hash into every bucket)
        for i in 0..others {
            let s = t.alloc(0, 0).unwrap();
            let (spec, cs) = cpu_spec(Subject::Thread(2 + (i % 199) as u64), 1_000_000 + i as u64);
            t.set_cpu(s, spec, cs).unwrap();
        }
        // the subject under test: BATCH timers due at 100, and one that is not
        let sub = Subject::Thread(1);
        for i in 0..=BATCH as u64 {
            let s = t.alloc(0, 0).unwrap();
            let (spec, cs) = cpu_spec(sub, if i < BATCH as u64 { 100 + i } else { 1_000_000 });
            t.set_cpu(s, spec, cs).unwrap();
        }
        f.thread[1].store(200, Ordering::SeqCst);
        let before = t.ts.cpu_stats();
        let mut hit = kcore::cpuclock::CpuHits::NONE;
        hit.add(sub);
        let mut out = [None; BATCH];
        let (n, _) = t.expire_cpu_again(hit, &mut out);
        assert_eq!(n, BATCH);
        let after = t.ts.cpu_stats();
        counts.push(after.ops - before.ops);
        t.audit().unwrap();
    }
    // (a search to find each, a removal and an insert to move it, and the sync of each raise: a constant a timer, none a function of the others)
    assert_eq!(
        counts[0], counts[1],
        "the work grew with the timers: {counts:?}"
    );
    assert!(counts[1] <= 8 * (BATCH as u64 + 1), "{counts:?}");
}

/// A hit naming no subject walks at most `SCAN_SUBJECTS` of them and says it is not finished (and what it leaves is found by going on): 1,000 subjects, one
/// timer each, one due.
#[test]
fn scan_all_is_bounded() {
    let (mut t, f) = fake_tab(1_000, 1);
    for i in 1..=1_000u64 {
        let s = t.alloc(0, 0).unwrap();
        let (spec, cs) = cpu_spec(Subject::Thread(i), 10_000 + i);
        t.set_cpu(s, spec, cs).unwrap();
    }
    f.thread[777].store(20_000, Ordering::SeqCst);
    let before = t.ts.cpu_stats();
    let mut out = [None; BATCH];
    let (n, again) = t.expire_cpu_again(kcore::cpuclock::CpuHits::all(), &mut out);
    let one = t.ts.cpu_stats().visits - before.visits;
    assert!(one <= SCAN_SUBJECTS as u64, "{one} subjects in one hit");
    assert!(again.walking(), "the walk is not finished");
    assert_eq!(n, 0);
    // going on (what the interrupt does with `again`) finds the due one, and each call stays within the bound
    let mut hits = again;
    let mut fired = Vec::new();
    let mut calls = 1;
    while hits.any() {
        let before = t.ts.cpu_stats().visits;
        let mut out = [None; BATCH];
        let (n, again) = t.expire_cpu_again(hits, &mut out);
        assert!(t.ts.cpu_stats().visits - before <= SCAN_SUBJECTS as u64);
        fired.extend(out[..n].iter().flatten().copied());
        hits = again;
        calls += 1;
        assert!(calls < 1_000);
    }
    assert_eq!(fired.len(), 1);
    assert!(calls >= 1_000 / SCAN_SUBJECTS, "{calls} calls");
    assert_eq!(
        t.ts.cpu_stats().visits - before.visits,
        1_000,
        "each subject once"
    );
    t.audit().unwrap();
}

/// A stream of hits that name no subject (a third subject in a merged hit, a hart going offline) does not rewind the walk in progress: whichever subject has
/// the due timer, however late in the walk its bucket comes, it is found within a bounded number of interrupts (a rewind at each would never get past the first
/// subjects), and the subject that has more due than a batch inside a walk is found again, `Full`, until it has none.
#[test]
fn a_stream_of_all_hits_does_not_starve_the_end_of_the_walk() {
    for subject in [1u64, 97, 250, 403, 618, 777, 999, 1_000] {
        let (mut t, f) = fake_tab(1_000, 1);
        for i in 1..=1_000u64 {
            let s = t.alloc(0, 0).unwrap();
            let (spec, cs) = cpu_spec(Subject::Thread(i), 10_000);
            t.set_cpu(s, spec, cs).unwrap();
        }
        f.thread[subject as usize].store(20_000, Ordering::SeqCst);
        let mut hits = kcore::cpuclock::CpuHits::all();
        let mut fired = 0;
        let mut calls = 0;
        while fired == 0 {
            let mut out = [None; BATCH];
            let (n, again) = t.expire_cpu_again(hits, &mut out);
            fired += n;
            calls += 1;
            assert!(
                calls <= 100,
                "subject {subject}: not found in {calls} interrupts"
            );
            // (the interrupt raises what is left, and a new cause arrives each time)
            hits = again;
            hits.merge(kcore::cpuclock::CpuHits::all());
        }
        t.audit().unwrap();
    }
    // (more due on one subject than a batch, among many: a walk finds them all)
    let (mut t, f) = fake_tab(300, 1);
    for i in 0..(5 * BATCH as u64) {
        let s = t.alloc(0, 0).unwrap();
        let (spec, cs) = cpu_spec(Subject::Thread(7), 100 + i);
        t.set_cpu(s, spec, cs).unwrap();
    }
    for i in 100..300u64 {
        let s = t.alloc(0, 0).unwrap();
        let (spec, cs) = cpu_spec(Subject::Thread(i), 1_000_000);
        t.set_cpu(s, spec, cs).unwrap();
    }
    f.thread[7].store(10_000, Ordering::SeqCst);
    let fired = expire_all(&mut t, kcore::cpuclock::CpuHits::all());
    assert_eq!(fired.len(), 5 * BATCH);
    t.audit().unwrap();
}

/// The scheduler's alarm of a subject is its earliest deadline that waits, found in the index after every change: a pop, a cancel, a re-set, a take.
#[test]
fn the_alarm_follows_the_earliest_deadline_through_the_index() {
    let (mut t, f) = fake_tab(3, 1);
    let alarm = |t: u64| f.alarm[t as usize].load(Ordering::SeqCst);
    let slots: Vec<u32> = [500u64, 300, 700, 300]
        .iter()
        .map(|&d| {
            let s = t.alloc(0, 0).unwrap();
            let (spec, cs) = cpu_spec(Subject::Thread(1), d);
            t.set_cpu(s, spec, cs).unwrap();
            s
        })
        .collect();
    // (another subject's timers do not move it)
    let other = t.alloc(0, 0).unwrap();
    let (spec, cs) = cpu_spec(Subject::Thread(2), 100);
    t.set_cpu(other, spec, cs).unwrap();
    assert_eq!((alarm(1), alarm(2)), (300, 100));
    t.cancel(slots[1]);
    assert_eq!(alarm(1), 300, "the second timer at 300 is still there");
    t.cancel(slots[3]);
    assert_eq!(alarm(1), 500);
    let (spec, cs) = cpu_spec(Subject::Thread(1), 900);
    t.set_cpu(slots[0], spec, cs).unwrap();
    assert_eq!(alarm(1), 700);
    f.thread[1].store(750, Ordering::SeqCst);
    let mut out = [None; BATCH];
    let mut hit = kcore::cpuclock::CpuHits::NONE;
    hit.add(Subject::Thread(1));
    assert_eq!(t.expire_cpu_again(hit, &mut out).0, 1);
    assert_eq!(alarm(1), 900, "the fired one-shot left the index");
    assert_eq!(alarm(2), 100);
    t.audit().unwrap();
}

/// The core of KLIM2: every timer is charged to its job for the heap its three places in the CPU list hold, and the heap the buckets hold grows by no more
/// than that. The marginal bytes of the second 10,000 timers (the fixed first chunks of the 64 buckets cancel) are at most their charge, and not a small
/// part of it (the charge is not a figure out of the air), and the bytes the buckets hold after every timer is cancelled are the fixed floor again.
#[test]
fn the_heap_the_buckets_hold_is_what_the_charge_pays_for() {
    let _g = TURN.lock().unwrap();
    const N: usize = 10_000;
    let (mut t, _f) = fake_tab(256, 1);
    let slots: Vec<u32> = (0..2 * N).map(|_| t.alloc(0, 0).unwrap()).collect();
    let arm = |t: &mut Tab, range: std::ops::Range<usize>| {
        for i in range {
            let (spec, cs) = cpu_spec(Subject::Thread(1 + (i % 256) as u64), 1_000 + i as u64);
            t.set_cpu(slots[i], spec, cs).unwrap();
        }
    };
    let base = live();
    arm(&mut t, 0..N);
    let first = live() - base;
    arm(&mut t, N..2 * N);
    let second = live() - base - first;
    let charge = (N as u64 * kcore::timer::cpu_list_bytes()) as i64;
    assert!(
        second <= charge,
        "10,000 timers held {second} bytes of the heap but pay for {charge}"
    );
    assert!(
        second * 4 >= charge,
        "10,000 timers hold {second} bytes of the heap but are charged {charge}: the charge is far above what they hold"
    );
    t.audit().unwrap();
    // every one cancelled: the room their places held goes back (the maps keep their floor, which the first timers' charge paid)
    for &s in &slots {
        t.cancel(s);
    }
    let left = live() - base;
    assert!(
        left <= first.max(charge / 4),
        "after every timer was cancelled the buckets still hold {left} bytes (first 10,000 held {first})"
    );
    assert_eq!(t.ts.cpu_armed(), 0);
    t.audit().unwrap();
}

/// Two harts' interrupts walk every subject at once (a racing `walk` cursor): every due timer is raised exactly once between them, and both stop.
#[test]
fn two_walkers_racing_on_the_cursor_raise_every_due_timer_once() {
    let _g = TURN.lock().unwrap();
    for round in 0..20u64 {
        let (mut t, f) = fake_tab(300, 1);
        let mut want = std::collections::BTreeSet::new();
        for i in 0..1_500u64 {
            let s = t.alloc(0, 0).unwrap();
            let (spec, cs) = cpu_spec(Subject::Thread(1 + i % 300), 100 + i);
            t.set_cpu(s, spec, cs).unwrap();
            want.insert(s);
        }
        for c in f.thread.iter().skip(1) {
            c.store(10_000 + round, Ordering::SeqCst);
        }
        let ts = &t.ts;
        let (a, b) = std::thread::scope(|sc| {
            let walk = || {
                let mut got = Vec::new();
                let mut hits = kcore::cpuclock::CpuHits::all();
                for _ in 0..10_000 {
                    let mut out = [None; BATCH];
                    let (n, again) = ts.expire_cpu_again(hits, &mut out);
                    got.extend(out[..n].iter().flatten().map(|p| p.obj));
                    if !again.any() {
                        return got;
                    }
                    hits = again;
                }
                panic!("a walker did not stop");
            };
            let ha = sc.spawn(walk);
            let hb = sc.spawn(walk);
            (ha.join().unwrap(), hb.join().unwrap())
        });
        // (a walker that found the pass finished by the other returns with what it had: a late hit then picks up what is left)
        let mut all: Vec<ObjId> = a.into_iter().chain(b).collect();
        let mut rest = vec![];
        let mut hits = kcore::cpuclock::CpuHits::all();
        for _ in 0..10_000 {
            let mut out = [None; BATCH];
            let (n, again) = ts.expire_cpu_again(hits, &mut out);
            rest.extend(out[..n].iter().flatten().map(|p| p.obj));
            if !again.any() {
                break;
            }
            hits = again;
        }
        all.extend(rest);
        let mut seen = std::collections::BTreeSet::new();
        for o in &all {
            assert!(
                seen.insert(o.to_words()[0] as u32),
                "round {round}: raised twice"
            );
        }
        assert_eq!(seen, want, "round {round}: some due timer was never raised");
    }
}

/// A timer destroyed while an expiry had popped it is taken out of the bucket the pop found it in: a look in another bucket changes nothing.
#[test]
fn a_destroyed_popped_timer_is_forgotten_from_its_bucket_alone() {
    let _g = TURN.lock().unwrap();
    let (mut t, f) = fake_tab(8, 1);
    let s = t.alloc(0, 0).unwrap();
    let (spec, cs) = cpu_spec(Subject::Thread(5), 100);
    t.set_cpu(s, spec, cs).unwrap();
    let other = t.alloc(0, 0).unwrap();
    let (spec, cs) = cpu_spec(Subject::Thread(6), 1_000_000);
    t.set_cpu(other, spec, cs).unwrap();
    assert_eq!(t.ts.cpu_armed(), 2);
    f.thread[5].store(500, Ordering::SeqCst);
    let mut hit = kcore::cpuclock::CpuHits::NONE;
    hit.add(Subject::Thread(5));
    let mut out = [None; BATCH];
    let (n, _) = t.ts.expire_cpu_again(hit, &mut out);
    assert_eq!(n, 1);
    let p = out[0].unwrap();
    // (popped, then its object is destroyed before the raise)
    t.ts.cpu_forget(p.obj, p.bucket.wrapping_add(1) % 64);
    assert_eq!(t.ts.cpu_armed(), 2, "another bucket's look took something");
    t.ts.cpu_forget(p.obj, p.bucket);
    assert_eq!(t.ts.cpu_armed(), 1, "its own bucket's look took it out");
    t.ts.cpu_forget(p.obj, p.bucket);
    assert_eq!(t.ts.cpu_armed(), 1, "a second forget finds nothing");
    // (the other subject's timer is untouched, and later fires)
    f.thread[6].store(2_000_000, Ordering::SeqCst);
    let mut hit = kcore::cpuclock::CpuHits::NONE;
    hit.add(Subject::Thread(6));
    let mut out = [None; BATCH];
    let (n, _) = t.ts.expire_cpu_again(hit, &mut out);
    assert_eq!(n, 1);
}

/// A timer is charged its places in the CPU list as kernel bytes of its job when it is made, so the CPU timers a job can arm are the objects its kernel bytes
/// pay for: a job with a small limit makes timers until QUOTA, and every one of them arms on a CPU clock (there is no other count to refuse the arm).
#[test]
fn timer_create_is_quota_at_the_jobs_kernel_bytes() {
    use kcore::ipc::{timer_create_in, timer_set_cpu_in, KOwned};
    use kcore::job::{JobId, Jobs, Limits, Resource};
    let f: &'static Fake = Box::leak(Box::new(Fake {
        thread: (0..4).map(|_| AtomicU64::new(0)).collect(),
        process: vec![AtomicU64::new(0)],
        alarm: (0..4).map(|_| AtomicU64::new(u64::MAX)).collect(),
    }));
    let mut own = KOwned::new();
    own.reg.timers.set_harts(1).unwrap();
    own.reg.timers.set_cpu_source(f);
    let mut reg = own.cx();
    let mut table = kcore::handle::HandleTable::new(kcore::handle::MAX_SLOTS);
    let env = kcore::timer::Env {
        now: 0,
        hart: 0,
        slack: 0,
    };
    let mut jobs = Jobs::new();
    let per = kcore::ipc::OBJECT_BYTES + kcore::timer::record_bytes();
    // the places in the list are part of what a timer costs: the figure is more than the object and its queue entries
    assert!(kcore::timer::cpu_list_bytes() >= 300);
    assert!(per >= kcore::ipc::OBJECT_BYTES + kcore::timer::cpu_list_bytes());
    let fits = 400u64;
    let mut l = Limits::UNLIMITED;
    l.kernel_bytes = fits * per;
    let job = jobs.create(JobId::ROOT, l).unwrap();
    let mut handles = Vec::new();
    let refused = loop {
        let payer = jobs.admit(job, abi::deny::TIMER).unwrap();
        match timer_create_in(
            &mut reg,
            &mut table,
            &env,
            &mut kcore::ipc::Quota::new(&mut jobs, payer),
        ) {
            Ok(h) => handles.push(h),
            Err(e) => break e,
        }
        assert!(handles.len() < 10_000);
    };
    assert_eq!(refused, abi::status::Status::Quota);
    assert_eq!(handles.len() as u64, fits, "exactly the job's bytes' worth");
    assert_eq!(
        jobs.usage(job).unwrap().get(Resource::KernelBytes),
        fits * per
    );
    // more than the old system-wide 256 of them, every one armed on a CPU clock
    for (i, &h) in handles.iter().enumerate() {
        let (spec, cs) = cpu_spec(Subject::Thread(1 + (i % 3) as u64), 1_000 + i as u64);
        timer_set_cpu_in(&mut reg, &table, h, spec, cs).unwrap();
    }
    assert_eq!(reg.timers.cpu_armed(), fits as usize);
    reg.timers.audit().unwrap();
    // closing them gives the bytes back, and the places in the list with them
    for h in handles {
        table.close(&mut reg, h).unwrap();
    }
    assert_eq!(reg.timers.cpu_armed(), 0);
    reg.timers.audit().unwrap();
    // (exactly what they took: the job's kernel bytes are back at zero)
    assert_eq!(jobs.usage(job).unwrap().get(Resource::KernelBytes), 0);
}

#[test]
fn a_batch_that_is_full_leaves_the_rest_due() {
    let _t = TURN.lock().unwrap_or_else(|e| e.into_inner());
    let mut w = World::new(1, 1, 7, 0);
    let a = w.spawn(0, 0, 10);
    let sub = Subject::Thread(w.th[a].tid);
    let n = 3 * BATCH;
    let slots: Vec<u32> = (0..n).map(|_| w.make_timer()).collect();
    for &s in &slots {
        w.set(s, sub, 10 * MS).unwrap();
    }
    // all 48 are due at 10 ms of CPU time: each interrupt fires one batch and says it is not finished, so the next event is now
    w.run_to(w.now + 11 * MS);
    assert!(w.tm.iter().all(|m| m.fired.is_some()), "every timer fired");
    assert_eq!(w.t.cpu_armed(), 0);
}

// ---- the random model ----

#[test]
fn random_runs_agree_with_the_reference() {
    let _t = TURN.lock().unwrap_or_else(|e| e.into_inner());
    FIRED.store(0, Ordering::Relaxed);
    for seed in 0..SEEDS {
        run_random(seed);
    }
    let fired = FIRED.load(Ordering::Relaxed);
    assert!(
        fired >= SEEDS,
        "the random runs fired {fired} timers: they are not testing the firing"
    );
}

fn run_random(seed: u64) {
    let mut rng = Rng::new(seed ^ 0x5eed);
    let harts = 1 + rng.below(4) as usize;
    let procs = 1 + rng.below(2) as usize;
    let lat = if rng.chance(30) { 0 } else { LAT };
    let mut w = World::new(harts, procs, seed, lat);
    for h in 0..harts {
        let p = rng.below(procs as u64) as usize;
        w.spawn(h, p, 10);
    }
    let slots: Vec<u32> = (0..6).map(|_| w.make_timer()).collect();
    let end = w.now + 600 * MS;
    while w.now < end {
        let step = 1 + rng.below(40) * MS / 4 + rng.below(1000);
        w.run_to((w.now + step).min(end));
        match rng.below(10) {
            // a timer on a thread or a process, at a deadline some CPU time ahead
            0..=3 => {
                let slot = slots[rng.below(slots.len() as u64) as usize];
                let sub = if rng.chance(50) {
                    Subject::Thread(w.th[rng.below(w.th.len() as u64) as usize].tid)
                } else {
                    Subject::Process(w.tags[rng.below(procs as u64) as usize])
                };
                if w.th.iter().any(|t| t.act == Act::Ended) {
                    continue;
                }
                w.s.0.charge_all();
                let ahead = if rng.chance(10) {
                    0
                } else {
                    1 + rng.below(60) * MS / 2
                };
                let deadline = w.ref_cpu(sub) + ahead;
                w.set(slot, sub, deadline).unwrap();
            }
            // a cancel
            4 => {
                let slot = slots[rng.below(slots.len() as u64) as usize];
                w.t.cancel(slot);
                w.tm.retain(|m| m.slot != slot);
                w.settle();
            }
            // a take (the table reads the clock): a fired one-shot is counted once
            5 => {
                let slot = slots[rng.below(slots.len() as u64) as usize];
                let now = w.t.clock_time(slot, w.now);
                let (n, _) = w.t.take_on(slot, 0, now);
                if n > 0 {
                    w.tm.retain(|m| m.slot != slot);
                }
                w.settle();
            }
            // a thread blocks, or wakes
            6 | 7 => {
                let i = rng.below(w.th.len() as u64) as usize;
                let (h, tid) = (w.th[i].hart, w.th[i].tid);
                match w.th[i].act {
                    Act::Spin if w.s.0.current_on(h) == tid => {
                        w.s.0.charge_all();
                        w.s.0.prepare_block_on(h).unwrap();
                        if rng.chance(50) {
                            let until = w.now + 1 + rng.below(80) * MS;
                            if w.s.0.sleep_until_on(h, until).unwrap() {
                                w.th[i].act = Act::Sleep;
                            }
                        } else if w.s.0.block_on(h).unwrap() {
                            w.th[i].act = Act::Blocked;
                        }
                        w.settle();
                    }
                    Act::Blocked => {
                        w.s.0.wake_on(h, tid).unwrap();
                        w.th[i].act = Act::Spin;
                        w.settle();
                    }
                    _ => {}
                }
            }
            _ => {}
        }
        w.sync_sleepers();
        w.check();
    }
    // every timer that was set and whose subject ran long enough fired (checked as it went: `check` is the "late" test)
    w.run_to(end + 100 * MS);
}

// ---- KW1: allocation-free ----

/// A source with no scheduler behind it: thread 7 has run 10 ms, the process with tag 5 20 ms.
struct Stub;
impl CpuSource for Stub {
    fn sync(&self) {}
    fn thread_cpu(&self, tid: u64) -> Option<u64> {
        (tid == 7).then_some(10 * MS)
    }
    fn process_cpu(&self, tag: u32) -> Option<u64> {
        (tag == 5).then_some(20 * MS)
    }
    fn thread_alarm(&self, _tid: u64, _at: u64) {}
    fn process_alarm(&self, _tag: u32, _at: u64) {}
}

/// What KLIM2 promises of the room: with thousands of records in a few buckets (so that the chunks of the maps split and merge), the moves of an expiry
/// between `by_due` and `popped` (and a periodic timer's put back), a cancel, a take and the end of a subject allocate nothing, and no insert found no room
/// made (the audit reads `short_inserts`). The sets that made the room are before the count.
#[test]
fn the_moves_between_the_maps_allocate_nothing_with_thousands_of_records() {
    let (mut t, f) = fake_tab(4, 1);
    let subs = [
        Subject::Thread(1),
        Subject::Thread(2),
        Subject::Thread(3),
        Subject::Process(1),
    ];
    let mut slots = Vec::new();
    for i in 0..4_000u64 {
        let s = t.alloc(0, 0).unwrap();
        let sub = subs[(i % 4) as usize];
        let (mut spec, cs) = cpu_spec(sub, 1_000 + (i * 31) % 3_000);
        if i % 5 == 0 {
            spec.period = 50;
        }
        t.set_cpu(s, spec, cs).unwrap();
        slots.push(s);
    }
    t.audit().unwrap();
    for c in f.thread.iter().chain(f.process.iter()) {
        c.store(2_000, Ordering::SeqCst);
    }
    let before = allocs();
    let mut hits = kcore::cpuclock::CpuHits::all();
    let mut fired = 0usize;
    for _ in 0..10_000 {
        let mut out = [None; BATCH];
        let (n, again) = t.expire_cpu_again(hits, &mut out);
        fired += n;
        if !again.any() {
            break;
        }
        hits = again;
    }
    assert!(fired > 1_000, "{fired}");
    for &s in slots.iter().step_by(3) {
        t.cancel(s);
    }
    for &s in slots.iter().skip(1).step_by(7) {
        let _ = t.take_on(s, 0, 5_000);
    }
    let mut out = [None; BATCH];
    while t.subject_gone(subs[0], &mut out) == BATCH {}
    assert_eq!(
        allocs(),
        before,
        "an expiry, a cancel, a take or the end of a subject allocated"
    );
    t.audit().unwrap();
}

#[test]
fn the_timer_tables_cpu_paths_allocate_nothing() {
    let _t = TURN.lock().unwrap_or_else(|e| e.into_inner());
    let mut t = Tab::new(2);
    t.set_cpu_source(&Stub);
    let slots: Vec<u32> = (0..8).map(|_| t.alloc(0, 0).unwrap()).collect();
    let spec = |c, d| Spec {
        clock: c,
        deadline: d,
        period: 0,
        slack: None,
    };
    // set (later, reached, never), re-set: **a set makes the room for its place in the list** (KLIM2: it may allocate, and can say NO_MEMORY, as the
    // call that makes it may), and everything after it allocates nothing: expire, take, cancel, the subject going away, the clock reading, destroy
    t.set_cpu(
        slots[0],
        spec(abi::timer::CLOCK_THREAD_CPU, 50 * MS),
        CpuSubject::Thread(7),
    )
    .unwrap();
    t.set_cpu(
        slots[1],
        spec(abi::timer::CLOCK_PROCESS_CPU, 20 * MS),
        CpuSubject::Process(5),
    )
    .unwrap();
    t.set_cpu(
        slots[2],
        spec(abi::timer::CLOCK_THREAD_CPU, 10 * MS),
        CpuSubject::Thread(7),
    )
    .unwrap();
    t.set_cpu(
        slots[3],
        spec(abi::timer::CLOCK_THREAD_CPU, 1_000 * MS),
        CpuSubject::Thread(7),
    )
    .unwrap();
    t.set_cpu(
        slots[3],
        spec(abi::timer::CLOCK_THREAD_CPU, NEVER),
        CpuSubject::Thread(7),
    )
    .unwrap();
    t.set_cpu(
        slots[4],
        spec(abi::timer::CLOCK_THREAD_CPU, 99 * MS),
        CpuSubject::Gone,
    )
    .unwrap();
    t.set_cpu(
        slots[5],
        spec(abi::timer::CLOCK_PROCESS_CPU, 90 * MS),
        CpuSubject::Process(5),
    )
    .unwrap();
    let before = allocs();
    let mut out = [None; BATCH];
    let _ = t.expire_cpu(&mut out);
    let _ = t.clock_time(slots[0], 0);
    let _ = t.take_on(slots[2], 0, 10 * MS);
    t.cancel(slots[0]);
    let _ = t.subject_gone(Subject::Process(5), &mut out);
    let _ = t.reading(slots[5], 0);
    t.destroy(slots[6]);
    assert_eq!(
        allocs(),
        before,
        "the CPU timer paths made a heap allocation"
    );
    t.audit().unwrap();
}

#[test]
fn the_hook_on_a_charge_and_the_alarm_arming_allocate_nothing() {
    let _t = TURN.lock().unwrap_or_else(|e| e.into_inner());
    let mut w = World::new(2, 1, 9, 0);
    let a = w.spawn(0, 0, 10);
    let b = w.spawn(1, 0, 10);
    let slot = w.make_timer();
    w.set(slot, Subject::Process(w.tags[0]), 10_000 * MS)
        .unwrap();
    let s2 = w.make_timer();
    w.set(s2, Subject::Thread(w.th[a].tid), 10_000 * MS)
        .unwrap();
    let _ = b;
    NOW.store(w.now + MS, Ordering::SeqCst);
    // (warm: the first charge of a thread may grow the scheduler's own maps)
    w.s.0.charge_now(0);
    let before = allocs();
    NOW.store(w.now + 2 * MS, Ordering::SeqCst);
    let table = w.s.0.clock_table().clone();
    let tag = w.tags[0];
    for _ in 0..100 {
        let _ = table.charge(tag, 1);
        let _ = table.until_alarm(tag, 4);
        table.set_alarm(tag, 10_000 * MS);
    }
    assert_eq!(
        allocs(),
        before,
        "the process clock's charge and arming allocated"
    );
}

// ---- the object call: the subject handle ----

#[test]
fn the_subject_handle_is_resolved_and_an_ended_subject_fires_in_the_call() {
    use abi::status::Status;
    use kcore::handle::HandleTable;
    use kcore::ipc::{self, Quota};
    use kcore::timer::Env;
    let _t = TURN.lock().unwrap_or_else(|e| e.into_inner());
    static STUB: Stub = Stub;
    let mut own_reg = kcore::ipc::KOwned::new();
    own_reg.reg.timers.set_harts(2).unwrap();
    own_reg.reg.timers.set_cpu_source(&STUB);
    let mut reg = own_reg.cx();
    let mut t = HandleTable::new(kcore::handle::MAX_SLOTS);
    let env = Env {
        now: 1_000,
        hart: 0,
        slack: 0,
    };
    let mut jobs = kcore::job::Jobs::new();
    let tm =
        ipc::timer_create_in(&mut reg, &mut t, &env, &mut Quota::uncharged(&mut jobs)).unwrap();
    let (ph, pobj) = ipc::process_object_create(&mut reg, &mut t, 1, false).unwrap();
    let (xh, xobj) = ipc::thread_object_create(&mut reg, &mut t, 1).unwrap();
    let ev = ipc::event_create(&mut reg, &mut t).unwrap();
    let spec = |clock, deadline| Spec {
        clock,
        deadline,
        period: 0,
        slack: None,
    };
    let (thr, prc) = (abi::timer::CLOCK_THREAD_CPU, abi::timer::CLOCK_PROCESS_CPU);
    let set = |reg: &mut kcore::ipc::Kobjs<'_>, clock, deadline, subject: abi::Handle| {
        ipc::timer_set_in(reg, &t, tm, &env, (spec(clock, deadline), subject.0))
    };
    let sig = |reg: &kcore::object::Registry<kcore::ipc::KObj>| {
        ipc::signals_of(reg, &t, tm).unwrap() & abi::signals::SIGNALED != 0
    };
    // a handle that is none, the wrong kind of object, an event
    assert_eq!(
        set(&mut reg, thr, 50 * MS, abi::Handle(0)),
        Err(Status::BadHandle)
    );
    assert_eq!(set(&mut reg, thr, 50 * MS, ph), Err(Status::WrongType));
    assert_eq!(set(&mut reg, prc, 50 * MS, xh), Err(Status::WrongType));
    assert_eq!(set(&mut reg, prc, 50 * MS, ev), Err(Status::WrongType));
    // a process the table of clocks had no record for (its clock is 0): NO_MEMORY, and nothing changed
    assert_eq!(set(&mut reg, prc, 50 * MS, ph), Err(Status::NoMemory));
    assert_eq!(reg.timers.cpu_armed(), 0);
    // with a record (the stub's 5 has run 20 ms): the timer waits for 50 ms
    ipc::process_set_clock(&mut reg, pobj, 5);
    assert_eq!(set(&mut reg, prc, 50 * MS, ph), Ok(()));
    assert!(!sig(&reg));
    assert_eq!(reg.timers.cpu_armed(), 1);
    // a deadline already reached fires in the call
    assert_eq!(set(&mut reg, prc, 20 * MS, ph), Ok(()));
    assert!(sig(&reg));
    assert_eq!(reg.timers.cpu_armed(), 0);
    // a thread with no thread yet (never started) and an ended process are gone: the timer fires in the call
    assert_eq!(set(&mut reg, thr, 500 * MS, xh), Ok(()));
    assert!(sig(&reg), "an unstarted thread is not running: gone");
    ipc::thread_set_tid(&mut reg, xobj, 7);
    assert_eq!(set(&mut reg, thr, 500 * MS, xh), Ok(()));
    assert!(!sig(&reg), "the stub's thread 7 has run 10 ms");
    ipc::thread_mark_terminated(&mut reg, xobj, 0);
    assert_eq!(set(&mut reg, thr, 500 * MS, xh), Ok(()));
    assert!(sig(&reg), "a terminated thread: gone");
    ipc::process_mark_terminated(&mut reg, pobj, 0);
    assert_eq!(set(&mut reg, prc, 500 * MS, ph), Ok(()));
    assert!(sig(&reg), "a terminated process: gone");
    reg.timers.audit().unwrap();
}

// ---- found in review ----

#[test]
fn a_thread_that_joins_the_process_late_does_not_leave_the_timer_late() {
    let _t = TURN.lock().unwrap_or_else(|e| e.into_inner());
    // one thread runs from the start and the timer is set for 100 ms of the process's CPU time (armed for 100 ms of wall time: one thread); another thread
    // starts on the second hart at 49 ms, so the clock reaches 100 ms at 74.5 ms: the timer must fire then (within the latency), not at 100
    let mut w = World::new(2, 1, 8, 0);
    w.spawn(0, 0, 10);
    let s = w.make_timer();
    let sub = Subject::Process(w.tags[0]);
    let t0 = w.now;
    w.set(s, sub, 100 * MS).unwrap();
    w.run_to(t0 + 49 * MS);
    w.spawn(1, 0, 10);
    w.run_to(t0 + 120 * MS);
    let at =
        w.tm.iter()
            .find(|m| m.slot == s)
            .unwrap()
            .fired
            .expect("fires");
    let ideal = t0 + 49 * MS + 51 * MS / 2;
    assert!(
        at <= ideal + LAT + kcore::cpuclock::MIN_STEP + 1,
        "fired at {} ms, the clock reached the deadline at {} ms",
        (at - t0) / MS,
        (ideal - t0) / MS
    );
}

#[test]
fn a_periodic_cpu_timer_whose_deadline_is_reached_fires_and_stays_armed() {
    let _t = TURN.lock().unwrap_or_else(|e| e.into_inner());
    let mut w = World::new(1, 1, 9, 0);
    let a = w.spawn(0, 0, 10);
    w.run_to(w.now + 30 * MS);
    w.s.0.charge_all();
    let sub = Subject::Thread(w.th[a].tid);
    let s = w.make_timer();
    w.set_every(s, sub, 10 * MS, 10 * MS).unwrap(); // (30 ms have run: due now, with periods to come)
    assert!(w.t.signaled(s));
    let now = w.t.clock_time(s, 0);
    let r = w.t.reading(s, now).unwrap();
    assert!(r.armed, "a periodic timer stays armed");
    assert_eq!(r.expirations, 3);
    let (n, _) = w.t.take_on(s, 0, now);
    assert_eq!(n, 3);
    assert_eq!(w.t.cpu_armed(), 1);
    let r = w.t.reading(s, now).unwrap();
    assert_eq!(r.deadline, 40 * MS);
    w.t.audit().unwrap();
}

/// T335 F (review): the tag a process object keeps after its clock was freed names nothing, whatever uses the slots since, and a generation that wraps
/// (10 bits) on one slot still never matches a tag handed out before the wrap while that tag's holder keeps its slot.
#[test]
fn a_released_tag_names_nothing_and_a_wrapped_generation_is_a_new_use() {
    use kcore::cpuclock::{ClockTable, RELEASED};
    let t = ClockTable::new(2);
    let a = t.alloc().unwrap();
    t.free(a);
    for _ in 0..5000 {
        let b = t.alloc().unwrap();
        assert!(t.accrued(RELEASED).is_none() && !t.charge(RELEASED, 1));
        t.free(b);
    }
    assert_eq!(t.alarm(RELEASED), kcore::cpuclock::NEVER);
    assert!(t.slots() < kcore::cpuclock::MAX_PROC_CLOCKS);
}

/// KLIM3: a clock's tag has 22 bits of slot and 10 of generation. The table's last slot (2^22 - 2: one short of the end, so that no tag is `RELEASED`) names its
/// record and no other, and a generation that wraps after 1023 uses is a new use.
#[test]
fn tags_round_trip_at_the_last_slot_of_a_table_of_two_to_the_twenty_second() {
    use kcore::cpuclock::{ClockTable, MAX_PROC_CLOCKS, RELEASED, SLOT_MASK};
    assert_eq!(MAX_PROC_CLOCKS, 1 << 22);
    assert_eq!(SLOT_MASK, (1 << 22) - 1);
    let t = ClockTable::new(MAX_PROC_CLOCKS);
    assert_eq!(t.slots(), MAX_PROC_CLOCKS - 1, "one short of 2^22 records");
    let mut last = 0;
    for _ in 0..t.slots() {
        last = t.alloc().expect("a record");
    }
    assert!(t.alloc().is_none(), "every record is in use");
    assert_eq!(last & SLOT_MASK, (1 << 22) - 2, "the last slot");
    assert_eq!(last >> 22, 1, "the first use of it");
    assert_ne!(last, RELEASED);
    t.charge(last, 7);
    assert_eq!(t.accrued(last), Some(7));
    // the slot's generation is 10 bits and skips 0: the next use is a new one (the old tag is stale), and the 1023rd use after is generation 1 again
    t.free(last);
    let second = t.alloc().expect("the freed record");
    assert_eq!(second & SLOT_MASK, (1 << 22) - 2);
    assert_eq!(second >> 22, 2);
    assert!(
        t.accrued(last).is_none(),
        "a tag of an earlier use is stale"
    );
    let mut tag = second;
    for _ in 0..1021 {
        t.free(tag);
        tag = t.alloc().expect("the freed record");
    }
    assert_eq!(tag >> 22, 1023, "the last generation");
    t.free(tag);
    tag = t.alloc().expect("the freed record");
    assert_eq!(tag >> 22, 1, "it wraps to 1, never 0 (no tag is 0)");
    assert_ne!(tag, 0);
}
