//! A timer armed on a clock object (D41, CLK1) against a reference model: the object calls `kcore::ipc` runs (`clock_set`'s publish and walk, `timer_set`
//! on a clock, take, cancel, close of a timer or of its clock, expiry, a hart's queue moved to another) in random order. The model holds no queue, no
//! generation of an entry and no cached setting: a clock is an offset, a rate correction and a count of steps, a timer a wall deadline, an expiry not taken
//! and the step count it last answered for. The wall time is worked out here, by the model's own sum, not by `clockmodel`.

mod common;
use abi::signals;
use common::{Rng, SEEDS, STEPS};
use kcore::handle::HandleTable;
use kcore::ipc::*;
use kcore::timer::{Env, Spec, NEVER};

const HARTS: usize = 3;
const CLOCKS: usize = 2;
const TIMERS: usize = 5;

#[derive(Clone, Copy, Debug, Default)]
struct Clock {
    offset: i64,
    ppb: i64,
    steps: u64,
}

impl Clock {
    fn wall(&self, mono: u64) -> u64 {
        let correction = i128::from(mono) * i128::from(self.ppb) / 1_000_000_000;
        u64::try_from((i128::from(mono) + i128::from(self.offset) + correction).max(0)).unwrap()
    }
}

#[derive(Clone, Copy, Debug)]
struct Armed {
    /// The clock, by its number among those ever made.
    clock: usize,
    cancel_on_set: bool,
    seen: u64,
}

#[derive(Clone, Copy, Debug, Default)]
struct M {
    on: Option<Armed>,
    armed: bool,
    deadline: u64,
    period: u64,
    pending: bool,
}

struct World {
    reg: KOwned,
    table: HandleTable,
    env: Env,
    /// Every clock ever made: its setting, frozen once it is closed.
    clocks: Vec<Clock>,
    /// The two live ones: handle and number.
    live: [(abi::Handle, usize); CLOCKS],
    timers: [(abi::Handle, M); TIMERS],
}

impl World {
    fn new_clock(
        reg: &mut KOwned,
        table: &mut HandleTable,
        clocks: &mut Vec<Clock>,
    ) -> (abi::Handle, usize) {
        let mut jobs = kcore::job::Jobs::new();
        let h = clock_create_in(&mut reg.cx(), table, &mut Quota::uncharged(&mut jobs)).unwrap();
        clocks.push(Clock::default());
        (h, clocks.len() - 1)
    }

    fn new_timer(reg: &mut KOwned, table: &mut HandleTable, env: &Env) -> abi::Handle {
        let mut jobs = kcore::job::Jobs::new();
        timer_create_in(&mut reg.cx(), table, env, &mut Quota::uncharged(&mut jobs)).unwrap()
    }

    fn new() -> World {
        let mut reg = KOwned::new();
        reg.reg.timers.set_harts(HARTS).unwrap();
        let mut table = HandleTable::new(kcore::handle::MAX_SLOTS);
        let env = Env {
            now: 1_000_000,
            hart: 0,
            slack: 0,
        };
        let mut clocks = Vec::new();
        let live = [(); CLOCKS].map(|()| Self::new_clock(&mut reg, &mut table, &mut clocks));
        let timers =
            [(); TIMERS].map(|()| (Self::new_timer(&mut reg, &mut table, &env), M::default()));
        World {
            reg,
            table,
            env,
            clocks,
            live,
            timers,
        }
    }

    fn told(&self, m: &M) -> bool {
        m.on.is_some_and(|a| a.cancel_on_set && self.clocks[a.clock].steps != a.seen)
    }

    fn now_of(&self, m: &M) -> u64 {
        match m.on {
            Some(a) => self.clocks[a.clock].wall(self.env.now),
            None => self.env.now,
        }
    }

    /// Fire every timer whose time has come.
    fn model_expire(&mut self) {
        for i in 0..TIMERS {
            let mut m = self.timers[i].1;
            if m.armed && !m.pending && m.deadline <= self.now_of(&m) {
                m.pending = true;
                m.armed = m.period != 0;
                self.timers[i].1 = m;
            }
        }
    }

    fn expire(&mut self) {
        for hart in 0..HARTS {
            while timers_expire(&mut self.reg.cx(), hart, self.env.now) != 0 {}
        }
        self.model_expire();
    }

    fn set(&mut self, i: usize, c: usize, ahead: i64, period: u64, cancel_on_set: bool) {
        let (h, old) = self.timers[i];
        let (ch, number) = self.live[c];
        let deadline = self.clocks[number]
            .wall(self.env.now)
            .saturating_add_signed(ahead);
        let spec = Spec {
            clock: abi::timer::CLOCK_WALL,
            deadline,
            period,
            slack: Some(0),
        };
        let told = cancel_on_set && self.told(&old);
        let got = timer_set_wall_in(
            &mut self.reg.cx(),
            &self.table,
            h,
            &self.env,
            (spec, ch.0, cancel_on_set),
        );
        assert_eq!(got, Ok(told), "the cancelled answer of timer_set");
        let fired = deadline <= self.clocks[number].wall(self.env.now);
        self.timers[i].1 = M {
            on: Some(Armed {
                clock: number,
                cancel_on_set,
                seen: self.clocks[number].steps,
            }),
            armed: !(fired && period == 0),
            deadline,
            period,
            pending: fired,
        };
    }

    fn set_mono(&mut self, i: usize, ahead: u64) {
        let h = self.timers[i].0;
        let deadline = self.env.now + ahead;
        let spec = Spec {
            clock: 0,
            deadline,
            period: 0,
            slack: Some(0),
        };
        timer_set_in(&mut self.reg.cx(), &self.table, h, &self.env, (spec, 0)).unwrap();
        self.timers[i].1 = M {
            on: None,
            armed: ahead != 0,
            deadline,
            period: 0,
            pending: ahead == 0,
        };
    }

    fn clock_set(&mut self, c: usize, offset: i64, ppb: i64, step: bool) {
        let (h, number) = self.live[c];
        clock_set_in(
            &mut self.reg.cx(),
            &self.table,
            h,
            offset,
            ppb,
            step,
            self.env.now,
        )
        .unwrap();
        self.clocks[number].offset = offset;
        self.clocks[number].ppb = ppb;
        self.clocks[number].steps += u64::from(step);
        // (every timer armed on it fires by the new setting by the time the call returns; no tick runs here)
        for i in 0..TIMERS {
            let mut m = self.timers[i].1;
            if m.on.is_some_and(|a| a.clock == number)
                && m.armed
                && !m.pending
                && m.deadline <= self.now_of(&m)
            {
                m.pending = true;
                m.armed = m.period != 0;
                self.timers[i].1 = m;
            }
        }
    }

    fn take(&mut self, i: usize) {
        let (h, mut m) = self.timers[i];
        let got = timer_take_answer_in(&mut self.reg.cx(), &self.table, h, &self.env).unwrap();
        if self.told(&m) {
            assert_eq!(got, (0, true), "the step is told to this taker");
            if let Some(a) = m.on.as_mut() {
                a.seen = self.clocks[a.clock].steps;
            }
        } else {
            let now = self.now_of(&m);
            let n = if !(m.pending || (m.armed && m.deadline <= now)) {
                0
            } else if m.period == 0 || !m.armed {
                1
            } else {
                now.checked_sub(m.deadline).map_or(1, |e| e / m.period + 1)
            };
            assert_eq!(got, (n, false), "the count of {m:?} at {now}");
            if n != 0 {
                m.pending = false;
                if m.period == 0 || !m.armed {
                    m.armed = false;
                } else {
                    m.deadline += n * m.period;
                }
            }
        }
        self.timers[i].1 = m;
    }

    fn cancel(&mut self, i: usize) {
        let h = self.timers[i].0;
        timer_cancel_in(&mut self.reg.cx(), &self.table, h).unwrap();
        let m = &mut self.timers[i].1;
        (m.on, m.armed, m.pending) = (None, false, false);
    }

    fn close_timer(&mut self, i: usize) {
        self.table
            .close(&mut self.reg.cx(), self.timers[i].0)
            .unwrap();
        let h = Self::new_timer(&mut self.reg, &mut self.table, &self.env);
        self.timers[i] = (h, M::default());
    }

    fn close_clock(&mut self, c: usize) {
        self.table
            .close(&mut self.reg.cx(), self.live[c].0)
            .unwrap();
        // (the new one may take the closed one's cell: the timers armed on the old one must not hear it)
        self.live[c] = Self::new_clock(&mut self.reg, &mut self.table, &mut self.clocks);
    }

    fn check(&mut self, what: &str) {
        timers_audit(&self.reg.reg).unwrap();
        for (i, (h, m)) in self.timers.iter().enumerate() {
            let up = signals_of(&self.reg.reg, &self.table, *h).unwrap() & signals::SIGNALED != 0;
            assert_eq!(
                up,
                m.pending || self.told(m),
                "signal of timer {i} {m:?} after {what}"
            );
        }
    }
}

#[test]
fn timers_on_clocks_agree_with_the_reference() {
    for seed in 0..SEEDS {
        let mut rng = Rng::new(seed ^ 0xc10c);
        let mut w = World::new();
        for step in 0..STEPS {
            let i = (rng.next() % TIMERS as u64) as usize;
            let c = (rng.next() % CLOCKS as u64) as usize;
            w.env.hart = (rng.next() % HARTS as u64) as usize;
            let around = |rng: &mut Rng| (rng.next() % 4_000) as i64 - 1_000;
            let op = rng.next() % 12;
            match op {
                0 | 1 => {
                    let period = if rng.next().is_multiple_of(4) {
                        1 + rng.next() % 700
                    } else {
                        0
                    };
                    let ahead = around(&mut rng);
                    w.set(i, c, ahead, period, rng.next().is_multiple_of(2));
                }
                2 => w.set_mono(i, rng.next() % 2_000),
                3 | 4 => {
                    let offset = (rng.next() % 10_000) as i64 - 5_000;
                    // (half without a correction, half anywhere in what is believed)
                    let ppb = if rng.next().is_multiple_of(2) {
                        0
                    } else {
                        (rng.next() % 1_000_001) as i64 - 500_000
                    };
                    w.clock_set(c, offset, ppb, !rng.next().is_multiple_of(3));
                }
                5 => w.take(i),
                6 => w.cancel(i),
                7 => {
                    if rng.next().is_multiple_of(4) {
                        w.close_timer(i);
                    }
                }
                8 => {
                    if rng.next().is_multiple_of(4) {
                        w.close_clock(c);
                    }
                }
                9 => {
                    let from = (rng.next() % HARTS as u64) as usize;
                    let to = (from + 1) % HARTS;
                    let mut k = w.reg.cx();
                    let mut v = k.view();
                    timers_migrate_in(&mut v, from, to, TIMERS);
                }
                _ => {
                    w.env.now += rng.next() % 900;
                    w.expire();
                }
            }
            w.check(&format!("seed {seed} step {step} op {op}"));
        }
    }
}

#[test]
fn a_clock_set_returns_with_every_timer_of_a_full_hart_turned() {
    // more timers on one hart than one slice of the walk looks at or names
    let mut w = World::new();
    let (ch, _) = w.live[0];
    let spec = Spec {
        clock: abi::timer::CLOCK_WALL,
        deadline: 2_000_000,
        period: 0,
        slack: Some(0),
    };
    let many: Vec<abi::Handle> = (0..300)
        .map(|_| {
            let h = World::new_timer(&mut w.reg, &mut w.table, &w.env);
            timer_set_wall_in(&mut w.reg.cx(), &w.table, h, &w.env, (spec, ch.0, false)).unwrap();
            h
        })
        .collect();
    clock_set_in(&mut w.reg.cx(), &w.table, ch, 1_000_000, 0, true, w.env.now).unwrap();
    for h in many {
        assert_eq!(
            signals_of(&w.reg.reg, &w.table, h).unwrap() & signals::SIGNALED,
            signals::SIGNALED
        );
    }
    assert_eq!(
        signals_of(&w.reg.reg, &w.table, ch).unwrap() & signals::STEPPED,
        signals::STEPPED
    );
    assert!(NEVER > spec.deadline);
}

/// A clock whose last handle is closed between the publish and the walk: its timers still take what was published, and fire by it.
#[test]
fn a_clock_that_ends_during_its_walk_has_said_what_it_published() {
    let mut w = World::new();
    let (ch, _) = w.live[0];
    let h = w.timers[0].0;
    let spec = Spec {
        clock: abi::timer::CLOCK_WALL,
        deadline: 2_000_000,
        period: 0,
        slack: Some(0),
    };
    timer_set_wall_in(&mut w.reg.cx(), &w.table, h, &w.env, (spec, ch.0, false)).unwrap();
    let mut walk = clock_publish_in(&mut w.reg.cx(), &w.table, ch, 1_000_000, 0, true).unwrap();
    w.table.close(&mut w.reg.cx(), ch).unwrap();
    {
        let mut k = w.reg.cx();
        let mut v = k.view();
        while !clock_walk_step(&mut v, &mut walk, w.env.now).done {}
    }
    assert_eq!(
        signals_of(&w.reg.reg, &w.table, h).unwrap() & signals::SIGNALED,
        signals::SIGNALED
    );
}

/// A wall timer popped on a hart that then goes offline, before its raise: the move is a new arming, so the old pop raises nothing and the new hart's tick
/// fires it, once.
#[test]
fn a_wall_timer_carried_after_its_pop_fires_once_from_its_new_hart() {
    let mut w = World::new();
    let (ch, _) = w.live[0];
    let h = w.timers[0].0;
    let spec = Spec {
        clock: abi::timer::CLOCK_WALL,
        deadline: w.env.now + 10,
        period: 0,
        slack: Some(0),
    };
    let env = Env { hart: 1, ..w.env };
    timer_set_wall_in(&mut w.reg.cx(), &w.table, h, &env, (spec, ch.0, false)).unwrap();
    let qs = w.reg.reg.timers.queues().unwrap().clone();
    let due = w.env.now + 10;
    let mut popped = [None; kcore::timer::BATCH];
    assert_eq!(qs.pop(1, due, &mut popped), 1);
    {
        let mut k = w.reg.cx();
        let mut v = k.view();
        assert_eq!(timers_migrate_in(&mut v, 1, 0, TIMERS), 0);
    }
    let mut fired = [None; kcore::timer::BATCH];
    assert_eq!(timers_raise(&w.reg.reg, &popped[..1], due, &mut fired), 0);
    assert_eq!(timers_expire(&mut w.reg.cx(), 0, due), 1);
    assert_eq!(timers_expire(&mut w.reg.cx(), 0, due), 0);
    timers_audit(&w.reg.reg).unwrap();
}

/// Many chunks' worth of clocks: a cell given back below the chunks being filled is the next one taken, and no chunk is made while one has room.
#[test]
fn a_cell_given_back_is_used_before_a_new_chunk_is_made() {
    let w = World::new();
    let qs = w.reg.reg.timers.queues().unwrap().clone();
    let cells: Vec<_> = (0..200).map(|_| qs.clock_new().unwrap()).collect();
    let made = qs.clock_chunks_made();
    qs.clock_retire(cells[0]);
    let again = qs.clock_new().unwrap();
    assert!(qs.clock_read(again).is_some() && qs.clock_read(cells[0]).is_none());
    let room = made * kcore::wallclock::CHUNK - (CLOCKS + cells.len());
    for _ in 0..room {
        qs.clock_new().unwrap();
    }
    assert_eq!(qs.clock_chunks_made(), made);
    qs.clock_new().unwrap();
    assert_eq!(qs.clock_chunks_made(), made + 1);
}
