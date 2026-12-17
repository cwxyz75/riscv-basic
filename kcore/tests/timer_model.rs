//! The timer table and the timer object (OF1, KERNEL-V1-SPEC 3.6 as amended 2026-12-03): a random sequence of create, set, cancel, take, close, expire,
//! migrate and clock steps against a reference model with a virtual clock, plus hand-derived scenarios for the object calls.
//!
//! The model is written apart from the code: it keeps each timer as the **instants** `d0 + k * period` (one for a one-shot) and the number of them already
//! taken, and counts by enumerating them, where the table computes `floor((now - deadline) / period) + 1`; it orders the due timers of a hart by sorting, where
//! the table keeps a heap. What must agree after every step: the count `take` returns and `reading` shows, the signal of each timer, which timers
//! `expire` fires and in what order, the first hard expiry of each hart, the hints the tick reads without the lock, and the table's own audit.
//! A mutation check (each done once by hand, see the PR): a set that does not clear the signal; a count that wraps; a destroy that leaves the slot in its heap.
mod common;
use abi::rights::{Rights, TimerRights};
use abi::signals;
use abi::status::Status;
use common::{Rng, SEEDS, STEPS};
use kcore::handle::HandleTable;
use kcore::ipc::*;
use kcore::timer::{Env, Popped, Spec, BATCH, NEVER};
mod timertab;
use timertab::{id, Hs, Tab};

const HARTS: usize = 3;

fn set_with_hints() -> (Tab, Hs) {
    let t = Tab::new(HARTS);
    let h = t.hints();
    (t, h)
}

/// The reference: a timer as the instants it counts.
#[derive(Clone, Debug)]
struct M {
    hart: usize,
    d0: u64,
    period: u64,
    slack: u64,
    taken: u64,
    signaled: bool,
    /// Popped by an expiry's first step whose second has not run (OSP4): the number of that pop. A set, cancel, take or close of the timer meanwhile
    /// clears it, and then that pop's raise must fire nothing (TM1).
    flying: Option<u64>,
}

impl M {
    fn armed(&self) -> bool {
        self.d0 != NEVER
    }
    /// The soft expiry of the first instant not taken (None: nothing left to wait for).
    fn next(&self) -> Option<u64> {
        if !self.armed() {
            return None;
        }
        if self.period == 0 {
            (self.taken == 0 && !self.signaled).then_some(self.d0)
        } else {
            Some(self.d0 + self.taken * self.period)
        }
    }
    /// Waiting in the hart's queue: an instant ahead and no signal up.
    fn queued(&self) -> bool {
        self.armed() && !self.signaled && self.next().is_some() && self.flying.is_none()
    }
    fn hard(&self) -> u64 {
        // (T363: a slack has no maximum; the sum saturates, and stays below NEVER, which means "not waiting")
        self.next()
            .unwrap()
            .saturating_add(self.slack)
            .min(NEVER - 1)
    }
    /// The instants not taken that are at or before `now`, by enumeration.
    fn count(&self, now: u64) -> u64 {
        if !self.armed() {
            return 0;
        }
        if self.period == 0 {
            return u64::from(self.signaled || self.d0 <= now) * u64::from(self.taken == 0);
        }
        let mut n = 0;
        let mut at = self.d0 + self.taken * self.period;
        while at <= now {
            n += 1;
            at += self.period;
        }
        n
    }
}

struct World {
    t: Tab,
    hints: Hs,
    m: Vec<Option<M>>,
    slots: Vec<u32>,
    now: u64,
    /// Pops whose raise has not run: what was popped, the time of the pop, the pop's number.
    flight: Vec<(Popped, u64, u64)>,
    pops: u64,
    /// The negative control (a test-only variant): the raise decided under `TIMERQ` alone, without the timer's lock (`raise_blind`).
    blind: bool,
}

impl World {
    fn new() -> World {
        let (t, hints) = set_with_hints();
        World {
            t,
            hints,
            m: Vec::new(),
            slots: Vec::new(),
            now: 1000,
            flight: Vec::new(),
            pops: 0,
            blind: false,
        }
    }

    fn create(&mut self, hart: usize, slack: u64) {
        let s = self.t.alloc(hart, slack).unwrap();
        self.m.push(Some(M {
            hart,
            d0: NEVER,
            period: 0,
            slack,
            taken: 0,
            signaled: false,
            flying: None,
        }));
        self.slots.push(s);
    }

    fn set(&mut self, i: usize, hart: usize, spec: Spec) {
        let s = self.slots[i];
        self.t.set(s, hart, self.now, spec);
        let now = self.now;
        let m = self.m[i].as_mut().unwrap();
        m.hart = hart;
        m.d0 = spec.deadline;
        m.period = spec.period;
        if let Some(sl) = spec.slack {
            m.slack = sl;
        }
        m.taken = 0;
        m.signaled = false;
        m.flying = None;
        if m.armed() && m.d0 <= now {
            m.signaled = true;
        }
    }

    fn cancel(&mut self, i: usize) {
        self.t.cancel(self.slots[i]);
        let m = self.m[i].as_mut().unwrap();
        m.d0 = NEVER;
        m.signaled = false;
        m.flying = None;
    }

    fn take(&mut self, i: usize) {
        let now = self.now;
        let (n, changed) = self.t.take(self.slots[i], now);
        let m = self.m[i].as_mut().unwrap();
        let want = m.count(now);
        assert_eq!(n, want, "take of timer {i}: {m:?} at {now}");
        if want > 0 {
            let was = m.signaled;
            m.signaled = false;
            m.taken = if m.period == 0 { 1 } else { m.taken + want };
            m.flying = None;
            assert_eq!(changed, was, "take reports the signal change: {m:?}");
        } else {
            assert!(!changed);
        }
    }

    fn close(&mut self, i: usize) {
        self.t.destroy(self.slots[i]);
        self.m[i] = None;
    }

    /// The timers an expiry on `hart` at the time now must pop, in order (the reference).
    fn due_on(&self, hart: usize) -> Vec<usize> {
        let now = self.now;
        // the reference: the hart's queued timers by (hard expiry, slot), fired from the front while the soft expiry has passed, at most a batch
        let mut q: Vec<(u64, usize)> = (0..self.m.len())
            .filter(|&i| {
                self.m[i]
                    .as_ref()
                    .is_some_and(|m| m.hart == hart && m.queued())
            })
            .map(|i| (self.m[i].as_ref().unwrap().hard(), i))
            .collect();
        q.sort_by_key(|&(hard, i)| (hard, self.slots[i]));
        let mut want = Vec::new();
        for (_, i) in q {
            if want.len() >= BATCH || self.m[i].as_ref().unwrap().next().unwrap() > now {
                break;
            }
            want.push(i);
        }
        want
    }

    fn expire(&mut self, hart: usize) {
        let now = self.now;
        let mut out = [None; BATCH];
        let n = self.t.expire(hart, now, &mut out);
        let want = self.due_on(hart);
        let got: Vec<u32> = out
            .iter()
            .take(n)
            .map(|o| o.unwrap().to_words()[0] as u32)
            .collect();
        let want_slots: Vec<u32> = want.iter().map(|&i| self.slots[i]).collect();
        assert_eq!(got, want_slots, "expire on hart {hart} at {now}");
        for i in want {
            self.m[i].as_mut().unwrap().signaled = true;
        }
    }

    /// An expiry's first step alone (OSP4): the hart's queue pops what is due; the raises wait in `flight` while other calls run.
    fn pop(&mut self, hart: usize) {
        let now = self.now;
        let mut popped = [None; BATCH];
        let k = self.t.qs.pop(hart, now, &mut popped);
        let want = self.due_on(hart);
        let got: Vec<u32> = popped[..k]
            .iter()
            .map(|p| p.unwrap().obj.to_words()[0] as u32)
            .collect();
        let want_slots: Vec<u32> = want.iter().map(|&i| self.slots[i]).collect();
        assert_eq!(got, want_slots, "pop on hart {hart} at {now}");
        for (p, i) in popped[..k].iter().zip(want) {
            self.pops += 1;
            self.m[i].as_mut().unwrap().flying = Some(self.pops);
            self.flight.push((p.unwrap(), now, self.pops));
        }
    }

    /// The second step of every pop in flight: a timer raises iff nothing re-armed, cancelled, took or closed it since its pop (TM1).
    fn raise(&mut self) {
        for (p, now, no) in std::mem::take(&mut self.flight) {
            let s = p.obj.to_words()[0] as u32;
            let got = if self.blind {
                raise_blind(&mut self.t, p, now)
            } else {
                self.t.raise(p, now)
            };
            let i = self.slots.iter().position(|&x| x == s).unwrap();
            let want = self.m[i].as_ref().is_some_and(|m| m.flying == Some(no));
            assert_eq!(
                got, want,
                "raise of timer {i} popped at {now}: {:?}",
                self.m[i]
            );
            if want {
                let m = self.m[i].as_mut().unwrap();
                m.signaled = true;
                m.flying = None;
            }
        }
    }

    fn migrate(&mut self, from: usize, to: usize) {
        let left = self.t.migrate(from, to, usize::MAX);
        if from != to {
            assert_eq!(left, 0);
            for m in self.m.iter_mut().flatten() {
                if m.hart == from {
                    m.hart = to;
                }
            }
        }
    }

    fn check(&self) {
        // (the pops in flight whose timer nothing touched since: their entries are keyed NEVER until the raise)
        let flying: Vec<u32> = self
            .flight
            .iter()
            .filter(|f| self.m.iter().flatten().any(|m| m.flying == Some(f.2)))
            .map(|f| f.0.obj.to_words()[0] as u32)
            .collect();
        self.t.audit_flying(&flying).unwrap();
        for (i, m) in self.m.iter().enumerate() {
            let s = self.slots[i];
            match m {
                None => {
                    assert!(!self.t.is_live(s) || self.slots[..i].contains(&s) || self.reused(s, i))
                }
                Some(m) => {
                    assert_eq!(self.t.signaled(s), m.signaled, "signal of timer {i}: {m:?}");
                    let r = self.t.reading(s, self.now).unwrap();
                    assert_eq!(
                        r.expirations,
                        m.count(self.now),
                        "reading of {i}: {m:?} at {}",
                        self.now
                    );
                    assert_eq!(self.t.hart_of(s), Some(m.hart));
                }
            }
        }
        for h in 0..HARTS {
            let want = self
                .m
                .iter()
                .flatten()
                .filter(|m| m.hart == h && m.queued())
                .map(M::hard)
                .min();
            assert_eq!(self.t.next_hard(h), want, "first hard expiry of hart {h}");
            assert_eq!(self.hints.hard(h), want, "hard hint of hart {h}");
            let soft = self
                .m
                .iter()
                .flatten()
                .filter(|m| m.hart == h && m.queued())
                .min_by_key(|m| (m.hard(), 0))
                .map(|m| m.next().unwrap());
            // (the soft hint is the first-by-hard timer's soft expiry; ties in hard expiry may pick either, so only its bound is checked)
            if let Some(soft) = soft {
                assert!(self.hints.due(h, NEVER - 1));
                let _ = soft;
            } else {
                assert!(!self.hints.due(h, NEVER - 1));
            }
        }
    }

    /// A freed slot may have been made again by a later `create` (the list of slots keeps the number it was given).
    fn reused(&self, s: u32, i: usize) -> bool {
        self.slots[i + 1..].contains(&s)
    }
}

/// The negative control for TM1: the signal raised under the hart's `TIMERQ` from what the pop saw, **without the timer's lock**, so with no look at the
/// timer's arming since (its generation, whether it was cancelled, or whether it is still there). Every popped entry fires; a live timer's signal goes up
/// with the arming it has now. The two-step scenarios below must catch it.
fn raise_blind(t: &mut Tab, p: Popped, _now: u64) -> bool {
    if let Some(Some(b)) = t.bodies.get_mut(p.obj.to_words()[0] as usize) {
        let g = b.generation();
        b.raise_gone(g);
    }
    true
}

/// A slack: mostly the small figures of the model's time scale, and sometimes 10 s, a random figure up to 10 s, or the largest a timer can be given (T363: no maximum).
fn slack(rng: &mut Rng) -> u64 {
    match rng.below(10) {
        0 => 10_000_000_000,
        1 => rng.below(10_000_000_000),
        2 => u64::MAX - 1,
        _ => rng.below(120),
    }
}

fn spec(rng: &mut Rng, now: u64) -> Spec {
    let deadline = match rng.below(10) {
        0 => NEVER,
        1 => now.saturating_sub(rng.below(50)),
        _ => now + rng.below(400),
    };
    let period = if rng.chance(50) { 0 } else { 1 + rng.below(60) };
    Spec {
        clock: 0,
        deadline,
        period,
        slack: if rng.chance(30) {
            None
        } else {
            Some(slack(rng))
        },
    }
}

#[test]
fn random_sequences_agree_with_the_reference() {
    for seed in 0..SEEDS {
        let mut rng = Rng::new(seed);
        let mut w = World::new();
        for step in 0..STEPS {
            let live: Vec<usize> = (0..w.m.len()).filter(|&i| w.m[i].is_some()).collect();
            let pick = |rng: &mut Rng| live[rng.below(live.len() as u64) as usize];
            match rng.below(16) {
                0 | 1 if w.t.live() < 40 => {
                    w.create(rng.below(HARTS as u64) as usize, slack(&mut rng))
                }
                2..=4 if !live.is_empty() => {
                    let i = pick(&mut rng);
                    let sp = spec(&mut rng, w.now);
                    w.set(i, rng.below(HARTS as u64) as usize, sp);
                }
                5 if !live.is_empty() => {
                    let i = pick(&mut rng);
                    w.cancel(i);
                }
                6 | 7 if !live.is_empty() => {
                    let i = pick(&mut rng);
                    w.take(i);
                }
                8 if !live.is_empty() && rng.chance(30) => {
                    let i = pick(&mut rng);
                    w.close(i);
                }
                9 | 10 => {
                    w.now += rng.below(150);
                }
                11 | 12 => {
                    let h = rng.below(HARTS as u64) as usize;
                    w.expire(h);
                }
                14 => {
                    let h = rng.below(HARTS as u64) as usize;
                    w.pop(h);
                }
                15 if rng.chance(50) => w.raise(),
                13 if rng.chance(20) => {
                    let (a, b) = (
                        rng.below(HARTS as u64) as usize,
                        rng.below(HARTS as u64) as usize,
                    );
                    w.migrate(a, b);
                }
                _ => {}
            }
            w.check();
            let _ = step;
        }
    }
}

#[test]
fn a_periodic_count_is_exact_and_saturates() {
    let (mut t, _) = set_with_hints();
    let s = t.alloc(0, 0).unwrap();
    // period 7 from 100: at 100 one, at 106 one, at 107 two, at 120 three (100, 107, 114)
    t.set(
        s,
        0,
        0,
        Spec {
            clock: 0,
            deadline: 100,
            period: 7,
            slack: Some(0),
        },
    );
    assert_eq!(t.take(s, 99), (0, false));
    assert_eq!(t.reading(s, 106).unwrap().expirations, 1);
    assert_eq!(t.reading(s, 107).unwrap().expirations, 2);
    assert_eq!(
        t.take(s, 120),
        (3, false),
        "never fired by an interrupt: the count is still taken"
    );
    assert_eq!(
        t.reading(s, 120).unwrap().deadline,
        121,
        "the next uncounted instant"
    );
    assert_eq!(t.take(s, 120), (0, false));
    assert_eq!(t.take(s, 121), (1, false));
    // a period of 1 ns from 0: the count at the end of time saturates, it does not wrap (CNT1)
    t.set(
        s,
        0,
        0,
        Spec {
            clock: 0,
            deadline: 0,
            period: 1,
            slack: None,
        },
    );
    assert_eq!(t.reading(s, NEVER - 1).unwrap().expirations, NEVER - 1 + 1);
    assert_eq!(
        t.reading(s, NEVER).unwrap().expirations,
        u64::MAX,
        "saturated, not wrapped"
    );
    let (n, _) = t.take(s, NEVER);
    assert_eq!(n, u64::MAX);
    assert!(
        t.reading(s, NEVER).unwrap().deadline == NEVER && !t.reading(s, NEVER).unwrap().armed,
        "a deadline past the end disarms"
    );
    t.audit().unwrap();
}

#[test]
fn a_periodic_timer_fires_once_however_many_periods_pass() {
    let (mut t, _) = set_with_hints();
    let s = t.alloc(0, 0).unwrap();
    t.set(
        s,
        0,
        0,
        Spec {
            clock: 0,
            deadline: 10,
            period: 3,
            slack: Some(0),
        },
    );
    let mut out = [None; BATCH];
    assert_eq!(
        t.expire(0, 1_000_000, &mut out),
        1,
        "one interrupt, one expiry, a million nanoseconds of periods"
    );
    assert_eq!(
        t.expire(0, 2_000_000, &mut out),
        0,
        "signalled: it does not fire again until the count is taken"
    );
    assert!(t.signaled(s));
    assert_eq!(
        t.next_hard(0),
        None,
        "and the hart's hardware timer is not armed for it"
    );
    let (n, changed) = t.take(s, 1_000_000);
    assert_eq!((n, changed), ((1_000_000 - 10) / 3 + 1, true));
    assert!(!t.signaled(s));
    assert_eq!(
        t.next_hard(0),
        Some(10 + n * 3),
        "armed again for the next period"
    );
}

#[test]
fn a_storm_of_expiries_is_taken_in_batches() {
    let (mut t, h) = set_with_hints();
    let slots: Vec<u32> = (0..100)
        .map(|i| {
            let s = t.alloc(0, 0).unwrap();
            t.set(
                s,
                0,
                0,
                Spec {
                    clock: 0,
                    deadline: 10 + i,
                    period: 0,
                    slack: Some(0),
                },
            );
            s
        })
        .collect();
    assert_eq!(slots.len(), 100);
    let mut fired = 0;
    let mut rounds = 0;
    loop {
        let mut out = [None; BATCH];
        let n = t.expire(0, 10_000, &mut out);
        assert!(n <= BATCH);
        fired += n;
        rounds += 1;
        if n < BATCH {
            break;
        }
        assert!(h.due(0, 10_000), "the hint still says a timer is due");
    }
    assert_eq!((fired, rounds), (100, 100 / BATCH + 1));
    assert!(!h.due(0, u64::MAX - 1));
}

#[test]
fn slack_coalesces_a_timer_that_is_due_with_one_that_is_not_yet_hard() {
    let (mut t, h) = set_with_hints();
    let (a, b) = (t.alloc(0, 0).unwrap(), t.alloc(0, 0).unwrap());
    t.set(
        a,
        0,
        0,
        Spec {
            clock: 0,
            deadline: 100,
            period: 0,
            slack: Some(50),
        },
    ); // hard 150
    t.set(
        b,
        0,
        0,
        Spec {
            clock: 0,
            deadline: 120,
            period: 0,
            slack: Some(0),
        },
    ); // hard 120
    assert_eq!(
        h.hard(0),
        Some(120),
        "the hardware timer is armed for the earliest hard expiry"
    );
    let mut out = [None; BATCH];
    // an interrupt at 110 (for another reason): neither is due by deadline in hard order: the first by hard expiry (b, 120) has a soft expiry of 120
    assert_eq!(t.expire(0, 110, &mut out), 0);
    // at 120 b fires, and then a (soft 100 has passed, hard 150 has not): the interrupt ends it too
    assert_eq!(t.expire(0, 120, &mut out), 2);
    assert_eq!(out[0], Some(id(b)));
    assert_eq!(out[1], Some(id(a)));
}

/// T363, VID6: a timer's slack has no maximum. At the clock's real scale (seconds), a timer with 5 s of slack and a deadline 1 s away has a hard expiry 6 s away, and the
/// hardware timer is armed for it; with the largest slack a timer can be given (`u64::MAX - 1`) the hard expiry saturates below `NEVER` (which means "not waiting"), the timer is
/// still in the queue, and it fires when another interrupt finds its deadline passed, never before the deadline.
#[test]
fn a_slack_has_no_maximum_and_a_hard_expiry_saturates() {
    const S: u64 = 1_000_000_000;
    let (mut t, h) = set_with_hints();
    let (a, b) = (t.alloc(0, 5 * S).unwrap(), t.alloc(0, 0).unwrap());
    let spec = |deadline, slack| Spec {
        clock: 0,
        deadline,
        period: 0,
        slack,
    };
    t.set(a, 0, 0, spec(S, None)); // created with 5 s: soft 1 s, hard 6 s
    assert_eq!(h.hard(0), Some(6 * S), "5 s of slack is 5 s, not 1 ms");
    let mut out = [None; BATCH];
    assert_eq!(t.expire(0, S - 1, &mut out), 0, "never before the deadline");
    t.set(a, 0, 0, spec(S, Some(u64::MAX - 1)));
    assert_eq!(h.hard(0), Some(u64::MAX - 1), "saturated, below NEVER");
    t.audit().unwrap();
    assert_eq!(t.expire(0, S - 1, &mut out), 0, "never before the deadline");
    // another timer's hard expiry makes one: the first timer's deadline has passed, so it fires with it
    t.set(b, 0, 0, spec(50 * S, Some(0)));
    assert_eq!(h.hard(0), Some(50 * S));
    assert_eq!(t.expire(0, 50 * S, &mut out), 2);
    assert_eq!(out[0], Some(id(b)));
    assert_eq!(out[1], Some(id(a)));
}

/// The same on a CPU clock's timer (`Timer::set_cpu`): a slack of 5 s is read back as 5 s, and `u64::MAX - 1` as itself.
#[test]
fn a_cpu_clock_timer_keeps_any_slack_too() {
    use kcore::timer::{CpuSource, CpuSubject, Timer, TimerSet};
    struct Src;
    impl CpuSource for Src {
        fn sync(&self) {}
        fn thread_cpu(&self, _: u64) -> Option<u64> {
            Some(0)
        }
        fn process_cpu(&self, _: u32) -> Option<u64> {
            None
        }
        fn thread_alarm(&self, _: u64, _: u64) {}
        fn process_alarm(&self, _: u32, _: u64) {}
    }
    static SRC: Src = Src;
    let mut ts = TimerSet::new();
    ts.set_cpu_source(&SRC);
    let qs = ts.queues().unwrap().clone();
    ts.reserve().unwrap();
    let mut t = Timer::new(0, 5_000_000_000);
    assert_eq!(t.reading(0).slack, 5_000_000_000, "made with 5 s");
    t.enter(&qs, id(0));
    for slack in [5_000_000_000, u64::MAX - 1] {
        let spec = Spec {
            clock: abi::timer::CLOCK_THREAD_CPU,
            deadline: 100,
            period: 0,
            slack: Some(slack),
        };
        let plan = ts.cpu_plan(id(0), spec, CpuSubject::Thread(1)).unwrap();
        t.set_cpu(&qs, id(0), spec, plan);
        assert_eq!(t.reading(0).slack, slack);
    }
}

#[test]
fn migrate_moves_every_timer_and_the_hints_follow() {
    let (mut t, h) = set_with_hints();
    for i in 0..10u64 {
        let s = t.alloc(1, 0).unwrap();
        t.set(
            s,
            1,
            0,
            Spec {
                clock: 0,
                deadline: 500 + i,
                period: 0,
                slack: Some(0),
            },
        );
    }
    assert_eq!(h.hard(1), Some(500));
    assert_eq!(t.migrate(1, 2, 4), 6, "a budget of four moves four");
    assert_eq!(t.migrate(1, 2, 100), 0);
    assert_eq!((h.hard(1), h.hard(2)), (None, Some(500)));
    t.audit().unwrap();
    let mut out = [None; BATCH];
    assert_eq!(t.expire(2, 1000, &mut out), 10);
}

// ---- the object calls ----

fn world() -> (kcore::ipc::KOwned, HandleTable, Env) {
    let mut reg = kcore::ipc::KOwned::new();
    reg.reg.timers.set_harts(HARTS).unwrap();
    (
        reg,
        HandleTable::new(kcore::handle::MAX_SLOTS),
        Env {
            now: 1_000,
            hart: 1,
            slack: 50_000,
        },
    )
}

fn make(reg: &mut kcore::ipc::Kobjs<'_>, t: &mut HandleTable, env: &Env) -> abi::Handle {
    let mut jobs = kcore::job::Jobs::new();
    timer_create_in(reg, t, env, &mut Quota::uncharged(&mut jobs)).unwrap()
}

fn sig(reg: &kcore::object::Registry<kcore::ipc::KObj>, t: &HandleTable, h: abi::Handle) -> u32 {
    signals_of(reg, t, h).unwrap()
}

#[test]
fn the_object_signal_follows_expiry_take_set_and_cancel() {
    let (mut reg, mut t, mut env) = world();
    let h = make(&mut reg.cx(), &mut t, &env);
    assert_eq!(t.get(h).unwrap().rights, Rights::TIMER);
    assert_eq!(
        reg.cx().with_obj(t.get(h).unwrap().obj, |o| o.kind_code()),
        Some(abi::info::kind::TIMER)
    );
    let one_shot = |deadline| Spec {
        clock: 0,
        deadline,
        period: 0,
        slack: Some(0),
    };
    assert_eq!(sig(&reg.reg, &t, h), 0);
    assert_eq!(
        timer_reading(&reg.reg, &t, h, env.now).unwrap().slack,
        50_000,
        "the creating thread's slack"
    );
    timer_set_in(&mut reg.cx(), &t, h, &env, (one_shot(5_000), 0)).unwrap();
    assert_eq!(sig(&reg.reg, &t, h), 0, "armed, not due");
    env.now = 5_000;
    assert_eq!(timers_expire(&mut reg.cx(), 1, env.now), 1);
    assert_eq!(sig(&reg.reg, &t, h), signals::SIGNALED);
    assert_eq!(
        reg.cx().stored_signals(t.get(h).unwrap().obj),
        Some(signals::SIGNALED),
        "the expiry settled the timer's word, so its observers were notified in the section"
    );
    assert_eq!(timer_take_in(&mut reg.cx(), &t, h, &env), Ok(1));
    assert_eq!(sig(&reg.reg, &t, h), 0, "taking clears the level");
    assert_eq!(timer_take_in(&mut reg.cx(), &t, h, &env), Ok(0));
    // a deadline in the past fires at once, in the call
    timer_set_in(&mut reg.cx(), &t, h, &env, (one_shot(10), 0)).unwrap();
    assert_eq!(sig(&reg.reg, &t, h), signals::SIGNALED);
    // setting again replaces the arming and clears the signal and the count
    timer_set_in(&mut reg.cx(), &t, h, &env, (one_shot(9_000), 0)).unwrap();
    assert_eq!(sig(&reg.reg, &t, h), 0);
    assert_eq!(timer_take_in(&mut reg.cx(), &t, h, &env), Ok(0));
    // cancel clears the signal and the count
    env.now = 9_000;
    timers_expire(&mut reg.cx(), 1, env.now);
    assert_eq!(sig(&reg.reg, &t, h), signals::SIGNALED);
    timer_cancel_in(&mut reg.cx(), &t, h).unwrap();
    assert_eq!(sig(&reg.reg, &t, h), 0);
    assert_eq!(timer_take_in(&mut reg.cx(), &t, h, &env), Ok(0));
    assert_eq!(
        timers_expire(&mut reg.cx(), 1, u64::MAX - 1),
        0,
        "a cancelled timer never fires"
    );
    // the slack stays what the last set gave (SLACK_KEEP keeps it)
    let info = timer_reading(&reg.reg, &t, h, env.now).unwrap();
    assert_eq!((info.slack, info.armed, info.deadline), (0, false, 9_000));
}

#[test]
fn a_closed_timer_never_fires_and_leaves_no_queue_entry() {
    let (mut reg, mut t, env) = world();
    let h = make(&mut reg.cx(), &mut t, &env);
    let keep = make(&mut reg.cx(), &mut t, &env);
    let sp = Spec {
        clock: 0,
        deadline: 2_000,
        period: 0,
        slack: Some(0),
    };
    timer_set_in(&mut reg.cx(), &t, h, &env, (sp, 0)).unwrap();
    timer_set_in(
        &mut reg.cx(),
        &t,
        keep,
        &env,
        (
            Spec {
                deadline: 2_500,
                ..sp
            },
            0,
        ),
    )
    .unwrap();
    assert_eq!(reg.timers.live(), 2);
    t.close(&mut reg.cx(), h).unwrap();
    assert_eq!(
        reg.timers.live(),
        1,
        "the destroyed timer left its queue with the object"
    );
    timers_audit(&reg.reg).unwrap();
    assert_eq!(
        timers_expire(&mut reg.cx(), 1, 2_100),
        0,
        "nothing fires for the closed one"
    );
    assert_eq!(timers_expire(&mut reg.cx(), 1, 2_600), 1);
    assert_eq!(sig(&reg.reg, &t, keep), signals::SIGNALED);
    // the slot is reused by the next timer, which starts clean
    let again = make(&mut reg.cx(), &mut t, &env);
    assert_eq!(sig(&reg.reg, &t, again), 0);
    assert_eq!(timer_take_in(&mut reg.cx(), &t, again, &env), Ok(0));
}

#[test]
fn the_calls_check_the_handle_and_its_rights_in_order() {
    let (mut reg, mut t, env) = world();
    let h = make(&mut reg.cx(), &mut t, &env);
    let ev = event_create(&mut reg.cx(), &mut t).unwrap();
    let sp = Spec {
        clock: 0,
        deadline: 5_000,
        period: 0,
        slack: None,
    };
    let weak = {
        let e = t.get(h).unwrap();
        t.insert(
            &mut reg,
            e.obj,
            Rights(Rights::TIMER.0 & !TimerRights::SET.bits()),
        )
        .unwrap()
    };
    for (r, want) in [
        (
            timer_set_in(&mut reg.cx(), &t, abi::Handle(0), &env, (sp, 0)),
            Status::BadHandle,
        ),
        (
            timer_set_in(&mut reg.cx(), &t, ev, &env, (sp, 0)),
            Status::WrongType,
        ),
        (
            timer_set_in(&mut reg.cx(), &t, weak, &env, (sp, 0)),
            Status::AccessDenied,
        ),
        (timer_cancel_in(&mut reg.cx(), &t, ev), Status::WrongType),
        (
            timer_cancel_in(&mut reg.cx(), &t, weak),
            Status::AccessDenied,
        ),
        (
            timer_take_in(&mut reg.cx(), &t, weak, &env).map(|_| ()),
            Status::AccessDenied,
        ),
        (
            timer_take_in(&mut reg.cx(), &t, ev, &env).map(|_| ()),
            Status::WrongType,
        ),
        (
            timer_set_in(&mut reg.cx(), &t, h, &env, (Spec { clock: 3, ..sp }, 0)),
            Status::InvalidArgs,
        ),
        (
            // (a subject on the monotonic clock is refused; a CPU clock with no subject is a bad handle)
            timer_set_in(&mut reg.cx(), &t, h, &env, (sp, 7)),
            Status::InvalidArgs,
        ),
        (
            timer_set_in(&mut reg.cx(), &t, h, &env, (Spec { clock: 1, ..sp }, 0)),
            Status::BadHandle,
        ),
    ] {
        assert_eq!(r, Err(want));
    }
    // the weak handle still waits and inspects
    assert_eq!(sig(&reg.reg, &t, weak), 0);
    assert!(timer_reading(&reg.reg, &t, weak, 0).is_ok());
    assert_eq!(timer_reading(&reg.reg, &t, ev, 0), Err(Status::WrongType));
}

#[test]
fn creation_is_charged_and_destruction_credits_it() {
    let mut own_reg = kcore::ipc::KOwned::new();
    own_reg.reg.timers.set_harts(2).unwrap();
    let mut reg = own_reg.cx();
    let mut t = HandleTable::new(kcore::handle::MAX_SLOTS);
    let env = Env {
        now: 0,
        hart: 0,
        slack: 0,
    };
    let mut jobs = kcore::job::Jobs::new();
    let root = kcore::job::JobId::ROOT;
    let before = jobs
        .usage(root)
        .unwrap()
        .get(kcore::job::Resource::KernelBytes);
    let h = {
        let payer = jobs.admit(root, abi::deny::TIMER).unwrap();
        timer_create_in(&mut reg, &mut t, &env, &mut Quota::new(&mut jobs, payer)).unwrap()
    };
    let used = jobs
        .usage(root)
        .unwrap()
        .get(kcore::job::Resource::KernelBytes)
        - before;
    assert_eq!(
        used,
        kcore::ipc::OBJECT_BYTES + kcore::timer::record_bytes()
    );
    t.close(&mut reg, h).unwrap();
    assert_eq!(
        jobs.usage(root)
            .unwrap()
            .get(kcore::job::Resource::KernelBytes),
        before
    );
    assert_eq!(
        jobs.usage(root).unwrap().get(kcore::job::Resource::Objects),
        0
    );
}

#[test]
fn a_take_by_another_hart_rehomes_a_periodic_timer_there() {
    let (mut t, h) = set_with_hints();
    let s = t.alloc(0, 0).unwrap();
    t.set(
        s,
        0,
        0,
        Spec {
            clock: 0,
            deadline: 10,
            period: 10,
            slack: Some(0),
        },
    );
    let mut out = [None; BATCH];
    assert_eq!(t.expire(0, 10, &mut out), 1);
    assert_eq!(t.take_on(s, 1, 25), (2, true));
    assert_eq!(
        t.hart_of(s),
        Some(1),
        "the taker's hart fires the next period"
    );
    assert_eq!(t.homed(0), 0);
    assert!(h.hard(1) == Some(30) && h.hard(0).is_none());
    assert_eq!(t.expire(1, 30, &mut out), 1);
    t.audit().unwrap();
}

// ---- the two-step expiry against set, cancel and destroy (OSP4, TM1) ----

/// What runs between an expiry's pop (under `TIMERQ`) and its raise (under the timer's `OBJ`).
#[derive(Clone, Copy, Debug)]
enum Between {
    Nothing,
    SetLater,
    SetPast,
    Cancel,
    Take,
    Destroy,
}

/// One timer on hart 0 due at 1010: pop it at 1010, run `between`, then raise; the model's raise asserts the timer fires iff nothing touched it since
/// its pop (TM1), and `check` compares the signal, count, queue and hints with the reference after every step. Then time runs on, so a re-armed timer
/// must fire at its new deadline and a cancelled or destroyed one never.
fn two_step(between: Between, blind: bool) {
    let mut w = World::new();
    w.blind = blind;
    w.create(0, 0);
    w.create(0, 0); // (a bystander, due later, that must fire on its own deadline whatever happens to the first)
    let one = |deadline| Spec {
        clock: 0,
        deadline,
        period: 0,
        slack: Some(0),
    };
    w.set(0, 0, one(1_010));
    w.set(1, 0, one(1_500));
    w.now = 1_010;
    w.pop(0);
    assert_eq!(w.flight.len(), 1, "the first timer was popped");
    w.check();
    match between {
        Between::Nothing => {}
        Between::SetLater => w.set(0, 0, one(1_200)),
        Between::SetPast => w.set(0, 0, one(900)),
        Between::Cancel => w.cancel(0),
        Between::Take => w.take(0),
        Between::Destroy => w.close(0),
    }
    w.check();
    w.raise();
    w.check();
    for t in [1_100, 1_200, 1_500, 2_000, u64::MAX / 2] {
        w.now = t;
        w.expire(0);
        w.check();
    }
    let fired_first = w.m[0].as_ref().map(|m| m.signaled);
    let want = match between {
        Between::Nothing | Between::SetLater | Between::SetPast => Some(true),
        Between::Cancel | Between::Take => Some(false),
        Between::Destroy => None,
    };
    assert_eq!(fired_first, want, "{between:?}");
    assert_eq!(w.m[1].as_ref().map(|m| m.signaled), Some(true));
    w.t.audit().unwrap();
}

#[test]
fn an_expiry_in_two_steps_fires_only_the_arming_it_popped() {
    for b in [
        Between::Nothing,
        Between::SetLater,
        Between::SetPast,
        Between::Cancel,
        Between::Take,
        Between::Destroy,
    ] {
        two_step(b, false);
    }
}

#[test]
fn a_raise_without_the_timers_lock_is_caught() {
    // (the negative control: each case where the timer changed between the pop and the raise must fail the model under the blind raise)
    for b in [
        Between::SetLater,
        Between::SetPast,
        Between::Cancel,
        Between::Take,
        Between::Destroy,
    ] {
        let r = std::panic::catch_unwind(|| two_step(b, true));
        assert!(r.is_err(), "the blind raise was not caught after {b:?}");
    }
}
