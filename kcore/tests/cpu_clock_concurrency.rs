//! The CPU clocks' concurrency (OF2, INVARIANTS TM3) under the model checkers. Run with
//!   RUSTFLAGS="--cfg loom"    cargo test -p kcore --release --test cpu_clock_concurrency
//!   RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test cpu_clock_concurrency
//! (`make os-test` does both). Without either cfg this file is empty. loom explores the weak-memory orderings of the process clocks (`ClockTable`); shuttle
//! explores the scheduler's locks (`set_cpu_alarm` against a thread that moves between harts).
//!
//! * **A deadline crossed between a charge and an arming is seen** (loom): the charge adds to the total and reads the alarm, the arming stores the alarm and reads
//!   the total. The forbidden outcome is both missing it (a store buffer would allow it with weaker orderings). Negative control: `fault-cpuclock-relaxed`.
//! * **Tags and slots** (loom, shuttle): a charge to a live clock is exact while other slots are freed and handed out again; a tag of a slot that was freed and
//!   reused names nothing; the count of armed alarms balances; threads started and ended at once leave the right count.
//! * **The free list of slots** (loom, shuttle; T335 F): slots are handed out and taken back by any hart with no lock; a slot is never live twice, however a pop
//!   races the pops and pushes of others (the ABA of a stack whose top was taken and put back). Negative control: `fault-clock-pop-aba`.
//! * **`set_cpu_alarm` against migration** (shuttle): a thread pulled to another hart while its alarm is set (or cleared, as expiry does) still ends with the alarm
//!   that was set last, and a deadline already reached when it is set raises the hit on some hart. Negative control: `fault-cpu-alarm-no-retry`.
#![cfg(any(loom, shuttle))]

use kcore::cpuclock::{ClockTable, NEVER};
use kcore::sync::{AtomicBool, Ordering};

#[cfg(loom)]
use loom::{sync::Arc, thread};
#[cfg(shuttle)]
use shuttle::{sync::Arc, thread};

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

fn explore(f: impl Fn() + Send + Sync + 'static) {
    #[cfg(loom)]
    loom::model(f);
    #[cfg(shuttle)]
    shuttle::check_random(f, 3000);
}

/// The arming of a CPU timer (the alarm moves from far to near, as a second timer's does) against a charge that crosses the near deadline.
#[test]
fn a_deadline_crossed_between_a_charge_and_an_arming_is_seen() {
    explore(|| {
        let t = Arc::new(ClockTable::new(2));
        let tag = t.alloc().unwrap();
        t.set_alarm(tag, 1000); // (a timer already waits: the charge takes its checked path)
        let c = {
            let t = t.clone();
            thread::spawn(move || t.charge(tag, 100))
        };
        t.set_alarm(tag, 100);
        let armer_sees = t.reached(tag, 100);
        let charger_sees = c.join().unwrap();
        assert!(
            armer_sees || charger_sees,
            "the deadline was crossed and neither the charge nor the arming saw it"
        );
    });
}

/// A live clock is charged exactly while other slots are handed out, armed and freed; the count of armed alarms comes back to 0.
#[test]
fn a_live_clock_is_exact_while_other_slots_come_and_go() {
    explore(|| {
        let t = Arc::new(ClockTable::new(2));
        let live = t.alloc().unwrap();
        let a = {
            let t = t.clone();
            thread::spawn(move || {
                t.charge(live, 1);
                t.charge(live, 2);
            })
        };
        let b = {
            let t = t.clone();
            thread::spawn(move || {
                if let Some(q) = t.alloc() {
                    t.set_alarm(q, 5);
                    t.charge(q, 1);
                    t.free(q);
                }
            })
        };
        a.join().unwrap();
        b.join().unwrap();
        assert_eq!(t.accrued(live), Some(3));
        assert!(
            !t.any_alarm(),
            "an alarm freed with its record is still counted"
        );
    });
}

/// The slot a tag names.
fn slot(tag: u32) -> u32 {
    tag & kcore::cpuclock::SLOT_MASK
}

/// The free list's ABA: one thread pops while another pops twice and puts the first back (the top the first thread read is then the top again, with a different
/// next). However the steps fall, no slot is live twice, and every slot is handed out in the end.
#[test]
fn a_slot_is_never_live_twice_however_the_pops_and_pushes_race() {
    explore(|| {
        let t = Arc::new(ClockTable::new(2));
        let a = {
            let t = t.clone();
            thread::spawn(move || t.alloc())
        };
        let b = {
            let t = t.clone();
            thread::spawn(move || {
                let x = t.alloc();
                let y = t.alloc();
                if let Some(x) = x {
                    t.free(x);
                }
                y
            })
        };
        let mut live: Vec<u32> = Vec::new();
        live.extend(a.join().unwrap());
        live.extend(b.join().unwrap());
        // (what the two hold now, and what is left: every one of the two slots is handed out once, never twice)
        while let Some(tag) = t.alloc() {
            live.push(tag);
        }
        let mut slots: Vec<u32> = live.iter().map(|&g| slot(g)).collect();
        slots.sort_unstable();
        slots.dedup();
        assert_eq!(
            slots.len(),
            live.len(),
            "a slot was handed out twice: {live:?}"
        );
        assert!(live.len() <= 2, "more live clocks than slots: {live:?}");
    });
}

/// A tag of a slot that was freed and handed out again names nothing; the new tag names the fresh record.
#[test]
fn a_stale_tag_names_nothing_once_the_slot_is_reused() {
    explore(|| {
        let t = Arc::new(ClockTable::new(1));
        let old = t.alloc().unwrap();
        t.charge(old, 7);
        let done = Arc::new(AtomicBool::new(false));
        let new = Arc::new(kcore::sync::AtomicU32::new(0));
        let a = {
            let (t, done, new) = (t.clone(), done.clone(), new.clone());
            thread::spawn(move || {
                t.free(old);
                let n = t.alloc().unwrap();
                t.set_alarm(n, 50);
                new.store(n, Ordering::Relaxed);
                done.store(true, Ordering::Release);
            })
        };
        if done.load(Ordering::Acquire) {
            let n = new.load(Ordering::Relaxed);
            assert_ne!(n, old, "a reused slot has the old tag");
            assert_eq!(t.accrued(old), None);
            assert_eq!(t.alarm(old), NEVER);
            assert!(!t.charge(old, 1), "a stale tag was charged");
            assert_eq!(t.accrued(n), Some(0), "a stale tag charged the new record");
        }
        a.join().unwrap();
    });
}

/// A thread killed with its process can still be charged after the process's record was freed: the slot is held until the thread's scheduler record is reaped, so
/// a record handed out again never gets the dead process's charge (review of OF2, finding 9).
#[test]
fn a_freed_clock_is_not_reused_while_a_killed_thread_can_still_charge_it() {
    explore(|| {
        let t = Arc::new(ClockTable::new(1));
        let tag = t.alloc().unwrap();
        t.thread_ref(tag);
        let killed = {
            let t = t.clone();
            thread::spawn(move || {
                t.charge(tag, 5); // (its last interval)
                t.thread_unref(tag); // (reaped)
            })
        };
        t.free(tag); // (the process ends under the object lock, with the thread still running)
        let again = t.alloc();
        killed.join().unwrap();
        if let Some(n) = again {
            assert_eq!(
                t.accrued(n),
                Some(0),
                "the dead process's charge reached the record handed out again"
            );
        } else {
            // (the slot was held for the thread: free again now it is reaped)
            assert!(t.alloc().is_some(), "the slot was never released");
        }
    });
}

/// Threads of a process begin and end at once: the count is exact (it never goes below 0) and so is what the alarm's arming divides by.
#[test]
fn threads_started_and_ended_at_once_leave_the_right_count() {
    explore(|| {
        let t = Arc::new(ClockTable::new(1));
        let tag = t.alloc().unwrap();
        t.thread_started(tag);
        t.thread_started(tag);
        let a = {
            let t = t.clone();
            thread::spawn(move || {
                t.thread_started(tag);
                t.thread_ended(tag);
            })
        };
        let b = {
            let t = t.clone();
            thread::spawn(move || t.thread_ended(tag))
        };
        a.join().unwrap();
        b.join().unwrap();
        t.set_alarm(tag, 1 << 20);
        // (one thread is left: the whole time is to be waited for)
        assert_eq!(t.until_alarm(tag, 8), Some(1 << 20));
    });
}

#[cfg(shuttle)]
mod sched {
    use super::*;
    use kcore::cpuclock::NEVER;
    use kcore::sched2::{FixedPrio, HartRq, SchedAttr};
    use kcore::sched_smp::{Rqs, Sched2, Table};
    use shuttle::sync::{Mutex, MutexGuard};
    use std::sync::atomic::AtomicU64;

    /// The clock: every reading is one microsecond after the one before.
    static NOW: AtomicU64 = AtomicU64::new(0);
    static TURN: std::sync::Mutex<()> = std::sync::Mutex::new(());
    fn clock() -> u64 {
        NOW.fetch_add(1_000, Ordering::SeqCst) + 1_000
    }

    struct SRqs {
        rq: Vec<Mutex<HartRq<FixedPrio>>>,
        table: Mutex<Table>,
    }
    impl Rqs<FixedPrio> for SRqs {
        type Guard<'a> = MutexGuard<'a, HartRq<FixedPrio>>;
        fn len(&self) -> usize {
            self.rq.len()
        }
        fn lock(&self, x: usize) -> Self::Guard<'_> {
            self.rq[x].lock().unwrap()
        }
        fn home(&self, tid: u64) -> Option<usize> {
            self.table.lock().unwrap().get(&tid).map(|h| h.get())
        }
        fn count(&self) -> usize {
            self.table.lock().unwrap().len()
        }
        fn tids(&self) -> Vec<u64> {
            self.table.lock().unwrap().keys().copied().collect()
        }
    }

    impl kcore::sched_smp::ModelRqs<FixedPrio> for SRqs {
        fn insert(&self, tid: u64, home: std::sync::Arc<kcore::sched2::Home>) {
            self.table.lock().unwrap().insert(tid, home);
        }
        fn remove(&self, tid: u64) {
            self.table.lock().unwrap().remove(&tid);
        }
    }

    fn attr() -> SchedAttr {
        SchedAttr {
            prio: 10,
            rr: false,
        }
    }

    /// Hart 0 yields `T` to `U` and hart 1 pulls it, while a third thread sets (and, if `clear`, then clears) `T`'s CPU alarm, as the timer table does under the
    /// object lock. `reached`: the alarm is already behind `T`'s CPU time when it is set.
    fn model(clear: bool, reached: bool) {
        NOW.store(0, Ordering::SeqCst);
        let rqs = SRqs {
            rq: (0..2)
                .map(|_| Mutex::new(HartRq::new(FixedPrio::new())))
                .collect(),
            table: Mutex::new(Table::new()),
        };
        let s = Arc::new(Sched2::over_model(rqs).with_clock(clock));
        let t = s.adopt_current_on(0, attr(), None).unwrap();
        let _u = s.spawn_on(0, attr(), Some(0)).unwrap();
        s.switched(0);
        s.charge_all();
        let at = if reached { 1 } else { 1 << 40 };
        let h0 = {
            let s = s.clone();
            thread::spawn(move || {
                s.yield_on(0).unwrap();
                s.switched(0);
            })
        };
        let h1 = {
            let s = s.clone();
            thread::spawn(move || {
                for _ in 0..4 {
                    s.reschedule_on(1);
                    s.switched(1);
                    if s.current_on(1) == t {
                        break;
                    }
                    thread::yield_now();
                }
            })
        };
        let setter = {
            let s = s.clone();
            thread::spawn(move || {
                s.set_cpu_alarm(t, at).unwrap();
                if clear {
                    s.set_cpu_alarm(t, NEVER).unwrap();
                }
            })
        };
        h0.join().unwrap();
        h1.join().unwrap();
        setter.join().unwrap();
        let want = if clear { NEVER } else { at };
        assert_eq!(
            s.record(t).unwrap().cpu_alarm,
            want,
            "the alarm that was set last is not the thread's (lost to a migration)"
        );
        if reached && !clear {
            assert!(
                s.take_cpu_hit(0).any() | s.take_cpu_hit(1).any(),
                "a deadline already reached when the alarm was set raised no hit"
            );
        }
    }

    #[test]
    fn an_alarm_set_while_the_thread_is_pulled_is_not_lost() {
        let _t = TURN.lock().unwrap_or_else(|e| e.into_inner());
        shuttle::check_random(|| model(false, false), 3000);
    }

    #[test]
    fn an_alarm_cleared_while_the_thread_is_pulled_stays_cleared() {
        let _t = TURN.lock().unwrap_or_else(|e| e.into_inner());
        // (`fault-cpu-alarm-no-retry`)
        known_schedules(
            || model(true, false),
            &[
                12058957631532105674,
                12203135304308433625,
                11350902253896402055,
            ],
        );
        shuttle::check_random(|| model(true, false), 3000);
    }

    #[test]
    fn a_reached_deadline_raises_the_hit_wherever_the_thread_went() {
        let _t = TURN.lock().unwrap_or_else(|e| e.into_inner());
        shuttle::check_random(|| model(false, true), 3000);
    }
}
