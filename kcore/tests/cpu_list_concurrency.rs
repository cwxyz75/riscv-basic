//! The CPU-clock timer list in buckets (K19, P17; ORG2): the list is split into `CPU_BUCKETS` buckets by a hash of the subject, each under its own lock, and
//! a CPU expiry takes only the buckets of the subjects whose alarms passed. Four threads arm, cancel and expire the timers of eight subjects (four threads' clocks
//! and four processes') at once, with the timer bodies under a lock of their own as the objects' `OBJ`s are. What must hold:
//!
//! * a timer fires at most once per arming (TM1: the generation), however the list's sync and the expiry's raise interleave;
//! * the cap is exact: of any number of concurrent arms past [`MAX_CPU_TIMERS`], exactly that many succeed (the rest are QUOTA), and the count equals the
//!   entries;
//! * at rest the list holds nothing a disarmed timer left (a record that raced a cancel is taken out by the next expiry of its subject), the audit is clean,
//!   and the count is 0;
//! * **a hit that names a process takes the process's bucket** (negative control `fault-cpu-tick-thread-only`: an expiry that looks at the running thread's
//!   bucket and not at its process's misses the process's timers; `a_hit_naming_a_process_takes_its_bucket` must then fail).
use kcore::cpuclock::CpuHits;
use kcore::object::ObjId;
use kcore::timer::{
    CpuPlan, CpuSource, CpuSubject, Popped, Queues, Spec, Subject, Timer, TimerSet, BATCH,
    MAX_CPU_TIMERS,
};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// The clocks of the eight subjects (thread ids 1 to 4, process tags 1 to 4), and the scheduler's alarms (not looked at here).
struct Src {
    thread: [AtomicU64; 8],
    process: [AtomicU64; 8],
}

impl CpuSource for Src {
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
    fn thread_alarm(&self, _: u64, _: u64) {}
    fn process_alarm(&self, _: u32, _: u64) {}
}

fn src() -> &'static Src {
    Box::leak(Box::new(Src {
        thread: Default::default(),
        process: Default::default(),
    }))
}

fn id(s: u32) -> ObjId {
    ObjId::from_words([u64::from(s), 0]).unwrap()
}

fn spec(clock: u64, deadline: u64) -> Spec {
    Spec {
        clock,
        deadline,
        period: 0,
        slack: Some(0),
    }
}

/// A timer set with a source, and the queues' share.
fn set(src: &'static Src) -> (Arc<TimerSet>, Arc<Queues>) {
    let mut ts = TimerSet::new();
    ts.set_cpu_source(src);
    let qs = ts.queues().unwrap().clone();
    (Arc::new(ts), qs)
}

/// A timer body of slot `s`, entered in the queues.
fn body(ts: &TimerSet, qs: &Queues, s: u32) -> Mutex<Timer> {
    ts.reserve().unwrap();
    let mut t = Timer::new(0, 0);
    t.enter(qs, id(s));
    Mutex::new(t)
}

/// What `timer_set` on a CPU clock does (`kcore::ipc::timer_set_cpu`): the plan, the change under the body's lock, the list's sync after it.
fn arm(
    ts: &TimerSet,
    qs: &Queues,
    s: u32,
    b: &Mutex<Timer>,
    sp: Spec,
    sub: CpuSubject,
) -> Result<bool, abi::status::Status> {
    let listed = b.lock().unwrap().cpu_wait().is_some();
    let plan: CpuPlan = ts.cpu_plan(id(s), sp, sub, listed)?;
    let (c, was, w) = {
        let mut t = b.lock().unwrap();
        let was = t.cpu_wait().map(|w| w.subject);
        let c = t.set_cpu(qs, id(s), sp, plan);
        (c, was, t.cpu_wait())
    };
    ts.cpu_sync(id(s), was, w, Some(&plan));
    Ok(c)
}

fn cancel(ts: &TimerSet, qs: &Queues, s: u32, b: &Mutex<Timer>) {
    let (was, w) = {
        let mut t = b.lock().unwrap();
        let was = t.cpu_wait().map(|w| w.subject);
        t.cancel(qs, id(s));
        (was, t.cpu_wait())
    };
    ts.cpu_sync(id(s), was, w, None);
}

/// The expiry's two steps for the buckets `hits` names: the pop, then each raise under the body's lock and the sync after it. Returns the slots raised.
fn expire(ts: &TimerSet, bodies: &[Mutex<Timer>], hits: CpuHits) -> Vec<u32> {
    let mut out = [None::<Popped>; BATCH];
    let n = ts.expire_cpu(hits, &mut out);
    let mut fired = Vec::new();
    for p in out.iter().take(n).flatten() {
        let s = p.obj.to_words()[0] as u32;
        let (up, was, w) = {
            let mut t = bodies[s as usize].lock().unwrap();
            let was = t.cpu_wait().map(|w| w.subject);
            let up = t.raise_cpu(p.gen, p.gone);
            (up, was, t.cpu_wait())
        };
        ts.cpu_sync(p.obj, was, w, None);
        if up {
            fired.push(s);
        }
    }
    fired
}

fn subject(i: usize) -> (Subject, CpuSubject, u64) {
    let n = (i % 4) as u64 + 1;
    if i < 4 {
        (
            Subject::Thread(n),
            CpuSubject::Thread(n),
            abi::timer::CLOCK_THREAD_CPU,
        )
    } else {
        (
            Subject::Process(n as u32),
            CpuSubject::Process(n as u32),
            abi::timer::CLOCK_PROCESS_CPU,
        )
    }
}

fn set_clock(src: &Src, i: usize, v: u64) {
    let n = i % 4 + 1;
    if i < 4 {
        src.thread[n].store(v, Ordering::SeqCst);
    } else {
        src.process[n].store(v, Ordering::SeqCst);
    }
}

#[test]
fn the_cap_is_exact_under_concurrent_arms() {
    let src = src();
    let (ts, qs) = set(src);
    let n = MAX_CPU_TIMERS * 2;
    let bodies: Arc<Vec<Mutex<Timer>>> =
        Arc::new((0..n as u32).map(|s| body(&ts, &qs, s)).collect());
    let ok = Arc::new(AtomicU64::new(0));
    let quota = Arc::new(AtomicU64::new(0));
    let hs: Vec<_> = (0..4usize)
        .map(|k| {
            let (ts, qs, bodies, ok, quota) = (
                ts.clone(),
                qs.clone(),
                bodies.clone(),
                ok.clone(),
                quota.clone(),
            );
            std::thread::spawn(move || {
                for s in (k..n).step_by(4) {
                    // (every timer on its own subject's clock: spread over the buckets, and a few subjects share one)
                    let (_, cs, clock) = subject(s % 8);
                    match arm(&ts, &qs, s as u32, &bodies[s], spec(clock, 1000), cs) {
                        Ok(_) => ok.fetch_add(1, Ordering::SeqCst),
                        Err(abi::status::Status::Quota) => quota.fetch_add(1, Ordering::SeqCst),
                        Err(e) => panic!("{e:?}"),
                    };
                }
            })
        })
        .collect();
    for h in hs {
        h.join().unwrap();
    }
    assert_eq!(ok.load(Ordering::SeqCst), MAX_CPU_TIMERS as u64, "the cap");
    assert_eq!(quota.load(Ordering::SeqCst), (n - MAX_CPU_TIMERS) as u64);
    assert_eq!(ts.cpu_armed(), MAX_CPU_TIMERS);
    ts.audit().unwrap();
}

#[test]
fn arming_cancelling_and_expiring_the_timers_of_eight_subjects_fires_at_most_once_per_arming() {
    let src = src();
    let (ts, qs) = set(src);
    // three timers a subject
    let n = 24usize;
    let bodies: Arc<Vec<Mutex<Timer>>> =
        Arc::new((0..n as u32).map(|s| body(&ts, &qs, s)).collect());
    let arms: Arc<Vec<AtomicU64>> = Arc::new((0..n).map(|_| AtomicU64::new(0)).collect());
    let fired: Arc<Vec<AtomicU64>> = Arc::new((0..n).map(|_| AtomicU64::new(0)).collect());
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let workers: Vec<_> = (0..4usize)
        .map(|k| {
            let (ts, qs, bodies, arms, fired) = (
                ts.clone(),
                qs.clone(),
                bodies.clone(),
                arms.clone(),
                fired.clone(),
            );
            std::thread::spawn(move || {
                // thread k owns the timers of subjects k and k + 4
                for round in 0..400u64 {
                    for sj in [k, k + 4] {
                        for j in 0..3usize {
                            let s = sj * 3 + j;
                            let (_, cs, clock) = subject(sj);
                            if round % 3 == 2 {
                                cancel(&ts, &qs, s as u32, &bodies[s]);
                            } else {
                                arms[s].fetch_add(1, Ordering::SeqCst);
                                if arm(
                                    &ts,
                                    &qs,
                                    s as u32,
                                    &bodies[s],
                                    spec(clock, 50 + round * 7),
                                    cs,
                                )
                                .unwrap()
                                {
                                    // (a deadline already reached fires in the call)
                                    fired[s].fetch_add(1, Ordering::SeqCst);
                                }
                            }
                        }
                    }
                }
            })
        })
        .collect();
    let expirer = {
        let (ts, bodies, fired, stop) = (ts.clone(), bodies.clone(), fired.clone(), stop.clone());
        std::thread::spawn(move || {
            let mut t = 0u64;
            while !stop.load(Ordering::SeqCst) {
                t += 40;
                for sj in 0..8 {
                    set_clock(src, sj, t);
                }
                // (hits naming the subjects of two threads' timers, then every bucket)
                let mut h = CpuHits::NONE;
                h.add(Subject::Thread(1 + t % 4));
                h.add(Subject::Process(1 + (t / 40 % 4) as u32));
                for hits in [h, CpuHits::all()] {
                    for s in expire(&ts, &bodies, hits) {
                        fired[s as usize].fetch_add(1, Ordering::SeqCst);
                    }
                }
            }
        })
    };
    for w in workers {
        w.join().unwrap();
    }
    stop.store(true, Ordering::SeqCst);
    expirer.join().unwrap();
    // at rest: every clock far past every deadline, the expiry takes whatever the list still holds (a record that raced a cancel included)
    for sj in 0..8 {
        set_clock(src, sj, u64::MAX - 1);
    }
    loop {
        let more = expire(&ts, &bodies, CpuHits::all());
        for &s in &more {
            fired[s as usize].fetch_add(1, Ordering::SeqCst);
        }
        if more.is_empty() {
            break;
        }
    }
    for s in 0..n {
        let (f, a) = (
            fired[s].load(Ordering::SeqCst),
            arms[s].load(Ordering::SeqCst),
        );
        assert!(f <= a, "timer {s} fired {f} times in {a} armings");
    }
    ts.audit().unwrap();
    assert_eq!(ts.cpu_armed(), 0, "a record of a disarmed timer is left");
    for s in 0..n as u32 {
        assert_eq!(
            ts.cpu_entry(id(s)),
            bodies[s as usize].lock().unwrap().cpu_wait()
        );
    }
}

/// A hit that names a process takes the process's bucket, whatever the thread's: the timer on the process's clock fires. Negative control
/// `fault-cpu-tick-thread-only`: the expiry looks at the threads' buckets alone.
#[test]
fn a_hit_naming_a_process_takes_its_bucket() {
    let src = src();
    let (ts, qs) = set(src);
    let bodies: Vec<Mutex<Timer>> = (0..2).map(|s| body(&ts, &qs, s)).collect();
    // a timer on a thread's clock and one on a process's, both at their deadlines
    arm(
        &ts,
        &qs,
        0,
        &bodies[0],
        spec(abi::timer::CLOCK_THREAD_CPU, 100),
        CpuSubject::Thread(1),
    )
    .unwrap();
    arm(
        &ts,
        &qs,
        1,
        &bodies[1],
        spec(abi::timer::CLOCK_PROCESS_CPU, 100),
        CpuSubject::Process(2),
    )
    .unwrap();
    src.thread[1].store(100, Ordering::SeqCst);
    src.process[2].store(100, Ordering::SeqCst);
    // (the running thread 1 of process 2 was charged: both alarms passed)
    let mut h = CpuHits::NONE;
    h.add(Subject::Thread(1));
    h.add(Subject::Process(2));
    let mut got = expire(&ts, &bodies, h);
    got.sort_unstable();
    assert_eq!(
        got,
        vec![0, 1],
        "a timer whose subject's alarm passed did not fire"
    );
    ts.audit().unwrap();
}

/// A hit names at most two subjects; a third, or a hit of no subject, takes every bucket; the same subject twice is one.
#[test]
fn a_hit_names_two_subjects_and_a_third_means_every_bucket() {
    let mut h = CpuHits::NONE;
    assert!(!h.any());
    h.add(Subject::Thread(1));
    h.add(Subject::Thread(1));
    h.add(Subject::Process(2));
    assert!(h.any() && !h.scan_all());
    assert_eq!(h.subjects().count(), 2);
    h.add(Subject::Thread(3));
    assert!(h.scan_all());
    let mut g = CpuHits::NONE;
    g.merge(CpuHits::all());
    assert!(g.any() && g.scan_all());
}
