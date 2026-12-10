//! The CPU list against the timer's own lock, under shuttle (K19, P17; ORG2). Run with
//!   RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test cpu_list_model --target-dir target/shuttle
//! One periodic timer on one thread's CPU clock, with the body under a mutex (the timer's `OBJ`): a setter arms it twice (a second arming moves the deadline),
//! an expirer pops and raises it, and the thread's end takes its records out and fires it as gone. **The body and the list change in one hold of the body's
//! lock** (`CpuTimers::sync` is called inside it), so the syncs of one timer are in the order of its changes: at rest the list's record is what the body says
//! (`cpu_entry == cpu_wait`), the count is the entries, and no record is left for a disarmed timer. Negative control `fault-cpu-sync-outside-obj`: the sync after
//! the lock is let go, which loses an armed timer (the raise's stale sync removes the record a later `timer_set` made) or leaves a record of a disarmed one.
#![cfg(shuttle)]

use kcore::cpuclock::CpuHits;
use kcore::object::ObjId;
use kcore::timer::{CpuSource, CpuSubject, Popped, Spec, Subject, Timer, TimerSet, BATCH};
use shuttle::sync::{Arc, Mutex};
use shuttle::thread;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

struct Src(AtomicU64);

impl CpuSource for Src {
    fn sync(&self) {}
    fn thread_cpu(&self, _: u64) -> Option<u64> {
        Some(self.0.load(Ordering::SeqCst))
    }
    fn process_cpu(&self, _: u32) -> Option<u64> {
        None
    }
    fn thread_alarm(&self, _: u64, _: u64) {}
    fn process_alarm(&self, _: u32, _: u64) {}
}

fn id() -> ObjId {
    ObjId::from_words([1, 0]).unwrap()
}

fn spec(deadline: u64) -> Spec {
    Spec {
        clock: abi::timer::CLOCK_THREAD_CPU,
        deadline,
        period: 10,
        slack: Some(0),
    }
}

/// The sync after the change: inside the body's lock, or (the fault) after it is let go.
fn with_body<R>(
    b: &Mutex<Timer>,
    f: impl FnOnce(&mut Timer) -> (R, Box<dyn FnOnce() + 'static>),
) -> R {
    if cfg!(feature = "fault-cpu-sync-outside-obj") {
        let (r, after) = {
            let mut t = b.lock().unwrap();
            f(&mut t)
        };
        after();
        r
    } else {
        let mut t = b.lock().unwrap();
        let (r, after) = f(&mut t);
        after();
        r
    }
}

/// One expiry of the timer armed for 100 against `setters` rearmings and, if `end`, the end of its subject: the window is the whole model.
fn model(rearms: &'static [u64], end: bool) {
    let f = move || {
        let src: &'static Src = Box::leak(Box::new(Src(AtomicU64::new(0))));
        let mut ts = TimerSet::new();
        ts.set_cpu_source(src);
        let qs = ts.queues().unwrap().clone();
        ts.reserve().unwrap();
        let mut t = Timer::new(0, 0);
        t.enter(&qs, id());
        let ts = Arc::new(ts);
        let body = Arc::new(Mutex::new(t));

        // (the first arming is made before the threads start: the list holds the timer when the expiry looks)
        {
            let plan = ts
                .cpu_plan(id(), spec(100), CpuSubject::Thread(1), false)
                .unwrap();
            let mut t = body.lock().unwrap();
            t.set_cpu(&qs, id(), spec(100), plan);
            assert!(ts.cpu_sync_snapshot(id(), None, t.cpu_wait(), Some(&plan)));
        }
        let rearmed = Arc::new(AtomicBool::new(false));
        let setter = {
            let (ts, qs, body, rearmed) = (ts.clone(), qs.clone(), body.clone(), rearmed.clone());
            thread::spawn(move || {
                for &d in rearms {
                    thread::yield_now();
                    let listed = body.lock().unwrap().cpu_wait().is_some();
                    let plan = ts
                        .cpu_plan(id(), spec(d), CpuSubject::Thread(1), listed)
                        .unwrap();
                    with_body(&body, |t| {
                        let was = t.cpu_wait().map(|w| w.subject);
                        t.set_cpu(&qs, id(), spec(d), plan);
                        let w = t.cpu_wait();
                        let ts = ts.clone();
                        (
                            (),
                            Box::new(move || drop(ts.cpu_sync_snapshot(id(), was, w, Some(&plan)))),
                        )
                    });
                }
            })
        };
        let expirer = {
            let (ts, body, src, rearmed) = (ts.clone(), body.clone(), src, rearmed.clone());
            thread::spawn(move || {
                let mut hit = CpuHits::NONE;
                hit.add(Subject::Thread(1));
                for step in 1..=1u64 {
                    src.0.store(step * 200, Ordering::SeqCst);
                    let mut out = [None::<Popped>; BATCH];
                    let n = ts.expire_cpu(hit, &mut out);
                    thread::yield_now();
                    for p in out.iter().take(n).flatten() {
                        with_body(&body, |t| {
                            let was = t.cpu_wait().map(|w| w.subject);
                            t.raise_cpu(p.gen, p.gone);
                            let w = t.cpu_wait();
                            let (ts, obj) = (ts.clone(), p.obj);
                            (
                                (),
                                Box::new(move || drop(ts.cpu_sync_snapshot(obj, was, w, None))),
                            )
                        });
                    }
                }
            })
        };
        let ender = {
            let (ts, body) = (ts.clone(), body.clone());
            thread::spawn(move || {
                if !end {
                    return;
                }
                let mut out = [None::<Popped>; BATCH];
                let n = ts.subject_gone(Subject::Thread(1), &mut out);
                for p in out.iter().take(n).flatten() {
                    body.lock().unwrap().raise_gone(p.gen);
                }
            })
        };
        setter.join().unwrap();
        expirer.join().unwrap();
        ender.join().unwrap();
        let t = body.lock().unwrap();
        assert_eq!(
            ts.cpu_entry(id()),
            t.cpu_wait(),
            "the list and the body disagree at rest"
        );
        assert_eq!(ts.cpu_armed(), usize::from(t.cpu_wait().is_some()));
        ts.audit().unwrap();
    };
    // (T346, OD160: schedules known to show `fault-cpu-sync-outside-obj`, each the "failing seed" a run that caught it printed, before the random search, which alone caught
    // it on most runs and not all; when a change moves the schedules, take new ones from `--nocapture` of the control)
    let f = std::sync::Arc::new(f);
    for seed in [
        10506379150357055953u64,
        11346631901011723058u64,
        12235824790947187355u64,
        13086857085453626156u64,
        14938711607634259907u64,
        1504618406728371648u64,
    ] {
        let f = f.clone();
        shuttle::check_random_with_seed(move || f(), seed, 1);
    }
    shuttle::check_random(move || f(), 2000);
}

#[test]
fn a_rearming_against_an_expiry_leaves_the_list_as_the_body() {
    model(&[500], false);
}

#[test]
fn two_rearmings_and_the_end_of_the_subject_leave_the_list_as_the_body() {
    model(&[500, 150], true);
}
