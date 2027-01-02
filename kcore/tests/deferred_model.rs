//! Deferred work's worker protocol under loom and shuttle (ODV1): the worker's loop with a modelled prepare, look and sleep (the kernel's `wait_prepared`),
//! the owed-kick word, the lift, the help case and the pending set, over `kcore::deferred` and `kcore::park` (the kernel's own code for the rules; the
//! model supplies the threads and the queue's "is it empty").
//!
//! Checked:
//! * **The worker never sleeps with a queued item**, whoever queues and however: a producer with no lock held wakes the worker at once; a producer under a
//!   lock owes the kick in its hart's word and the hart makes it at its next `kick_owed` point (the modelled return). Controls: the worker looks
//!   before it prepares (a lost wake: `fault-deferred-look-first`); an owed kick never made (`fault-deferred-kick-lost`).
//! * **The lift.** Two waiters and the worker's reset race; at quiescence the worker's priority is `max(8, highest waiting priority)` and the word counts
//!   the waiters that are left. Control: the reset as a plain store (`fault-lift-plain-store`).
//! * **Help.** A helper while the worker is held up mid-item: for a helpable kind the helper claims and runs the units itself (progress); for the device
//!   kind it sleeps with the lift and is woken by the item's end. Control: the helper `try`s the worker's `running` flag and is refused
//!   (`fault-help-try-running`).
//! * **The pending set**: two setters and the taker; every index newly set is taken exactly once after its set, or is still set at the end.
//!
//! Run with (loom runs the help case and the pending set; the rest need the sequentially consistent order only shuttle has, see below)
//!   RUSTFLAGS="--cfg loom"    cargo test -p kcore --release --test deferred_model --target-dir target/loom
//!   RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test deferred_model --target-dir target/shuttle
//! and, for each negative control (each must FAIL; `make os-models-loom`, `make os-models-shuttle`), with `--features`:
//!   fault-deferred-look-first  fault-deferred-kick-lost  fault-lift-plain-store  fault-help-try-running
#![cfg(any(loom, shuttle))]
use kcore::deferred::PendingSet;
use kcore::sync::{AtomicBool, AtomicUsize, Ordering};
#[cfg(shuttle)]
use kcore::{
    deferred::{KickWord, Lift, KIND_DEVICE},
    park::Park,
};

#[cfg(loom)]
use loom::{sync::Arc, thread};
#[cfg(shuttle)]
use shuttle::{sync::Arc, thread};

#[cfg(shuttle)]
/// A thread's sleep in the model: block until the park word says notified (the kernel's `sleep_until_on` + `reschedule`, with the wake of 3.7).
fn sleep(p: &Park) {
    while !p.take_notified() {
        thread::yield_now();
    }
}

#[cfg(shuttle)]
struct World {
    /// The queue's items, as a count (the model's "is it empty").
    queued: AtomicUsize,
    park: Park,
    /// The producer-under-a-lock's hart word.
    kicks: KickWord,
    /// Items the worker ran.
    ran: AtomicUsize,
}

#[cfg(shuttle)]
impl World {
    fn new() -> Arc<World> {
        Arc::new(World {
            queued: AtomicUsize::new(0),
            park: Park::new(),
            kicks: KickWord::new(),
            ran: AtomicUsize::new(0),
        })
    }

    /// `queue_and_kick` with no lock held: queue, then wake.
    fn queue_and_kick_now(&self) {
        self.queued.fetch_add(1, Ordering::SeqCst);
        let _ = self.park.notify();
    }

    /// `queue_and_kick` under a lock: queue, owe the kick.
    fn queue_and_owe(&self) {
        self.queued.fetch_add(1, Ordering::SeqCst);
        self.kicks.owe(KIND_DEVICE);
    }

    /// `kick_owed`, at a point where the hart holds nothing.
    fn kick_owed(&self) {
        if cfg!(feature = "fault-deferred-kick-lost") {
            return;
        }
        if self.kicks.take() & KIND_DEVICE != 0 {
            let _ = self.park.notify();
        }
    }

    /// The worker's loop until it has run `n` items: prepare first, then look, then sleep.
    fn worker(&self, n: usize) {
        while self.ran.load(Ordering::SeqCst) < n {
            if cfg!(feature = "fault-deferred-look-first") {
                if self.queued.load(Ordering::SeqCst) == 0 {
                    // (the look came first: a push and its wake between here and the prepare are lost)
                    self.park.prepare();
                    sleep(&self.park);
                }
            } else {
                self.park.prepare();
                if self.queued.load(Ordering::SeqCst) == 0 {
                    sleep(&self.park);
                } else {
                    self.park.cancel();
                }
            }
            let k = self.queued.swap(0, Ordering::SeqCst);
            self.ran.fetch_add(k, Ordering::SeqCst);
        }
    }
}

#[cfg(shuttle)]
fn worker_never_sleeps_with_an_item() {
    let w = World::new();
    let worker = {
        let w = w.clone();
        thread::spawn(move || w.worker(2))
    };
    // producer 1: no lock held
    let p1 = {
        let w = w.clone();
        thread::spawn(move || w.queue_and_kick_now())
    };
    // producer 2: under a lock, so it owes the kick, and makes it at its return
    let p2 = {
        let w = w.clone();
        thread::spawn(move || {
            w.queue_and_owe();
            assert!(
                w.kicks.owed(),
                "an owed kick is in the word until the hart makes it"
            );
            w.kick_owed();
        })
    };
    p1.join().unwrap();
    p2.join().unwrap();
    worker.join().unwrap();
    assert_eq!(w.ran.load(Ordering::SeqCst), 2);
    assert!(!w.kicks.owed(), "the owed kick was made at the return");
}

#[cfg(shuttle)]
/// The lift: W1 raises to 20 and stays; W2 raises to 12 and goes; the worker resets. Quiescent priority: 20.
fn lift_model(w1_leaves: bool) {
    let lift = Arc::new(Lift::new());
    let prio = Arc::new(AtomicUsize::new(8));
    let w1 = {
        let (lift, prio) = (lift.clone(), prio.clone());
        thread::spawn(move || {
            lift.raise(20);
            lift.apply(8, |p| prio.store(usize::from(p), Ordering::SeqCst));
            if w1_leaves {
                lift.lower();
                lift.apply(8, |p| prio.store(usize::from(p), Ordering::SeqCst));
            }
        })
    };
    let w2 = {
        let (lift, prio) = (lift.clone(), prio.clone());
        thread::spawn(move || {
            lift.raise(12);
            lift.apply(8, |p| prio.store(usize::from(p), Ordering::SeqCst));
            lift.lower();
            lift.apply(8, |p| prio.store(usize::from(p), Ordering::SeqCst));
        })
    };
    // (the worker's own reset after an item)
    lift.apply(8, |p| prio.store(usize::from(p), Ordering::SeqCst));
    w1.join().unwrap();
    w2.join().unwrap();
    let (waiters, want) = if w1_leaves { (0, 8) } else { (1, 20) };
    assert_eq!(
        Lift::waiters_of(lift.word()),
        waiters,
        "a raise or a lower was lost"
    );
    assert_eq!(Lift::prio_of(lift.word()), if w1_leaves { 0 } else { 20 });
    assert_eq!(
        prio.load(Ordering::SeqCst),
        want,
        "at quiescence the worker's priority is max(8, highest waiting priority)"
    );
}

#[cfg(shuttle)]
fn lift_one_stays() {
    lift_model(false);
}

#[cfg(shuttle)]
fn lift_both_leave() {
    lift_model(true);
}

/// Help, helpable kind: `units` units of work; the worker is held up mid-item (it holds the claim flag `running` until the helper is done). The helper runs
/// the units itself.
fn help_helpable() {
    let units = Arc::new(AtomicUsize::new(3));
    let done = Arc::new(AtomicUsize::new(0));
    let running = Arc::new(AtomicBool::new(true)); // the worker is mid-item and preempted
    let release = Arc::new(AtomicBool::new(false));
    let by_helper = Arc::new(AtomicUsize::new(0));
    let worker = {
        let (units, done, release) = (units.clone(), done.clone(), release.clone());
        thread::spawn(move || {
            // preempted: it comes back only when the helper has finished
            while !release.load(Ordering::SeqCst) {
                thread::yield_now();
            }
            while claim(&units) {
                done.fetch_add(1, Ordering::SeqCst);
            }
        })
    };
    let helper = {
        let (units, done, running, release, by_helper) = (
            units.clone(),
            done.clone(),
            running.clone(),
            release.clone(),
            by_helper.clone(),
        );
        thread::spawn(move || {
            // the old `try` on `running`: refused while the worker holds it
            if cfg!(feature = "fault-help-try-running")
                && running
                    .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                    .is_err()
            {
                release.store(true, Ordering::SeqCst);
                return;
            }
            while claim(&units) {
                done.fetch_add(1, Ordering::SeqCst);
                by_helper.fetch_add(1, Ordering::SeqCst);
            }
            release.store(true, Ordering::SeqCst);
        })
    };
    helper.join().unwrap();
    worker.join().unwrap();
    assert_eq!(
        done.load(Ordering::SeqCst),
        3,
        "a unit ran twice or not at all"
    );
    // (progress: every unit was run by the helper while the worker was held up, which came back only when it was done)
    assert_eq!(
        by_helper.load(Ordering::SeqCst),
        3,
        "the helper made no progress while the worker was preempted"
    );
}

/// One unit claimed by compare-and-swap.
fn claim(units: &AtomicUsize) -> bool {
    let mut u = units.load(Ordering::SeqCst);
    while u > 0 {
        match units.compare_exchange(u, u - 1, Ordering::SeqCst, Ordering::SeqCst) {
            Ok(_) => return true,
            Err(now) => u = now,
        }
    }
    false
}

#[cfg(shuttle)]
/// Help, device kind: the helper sleeps on the completion with the lift and is woken by the item's end.
fn help_device() {
    let lift = Arc::new(Lift::new());
    let park = Arc::new(Park::new());
    let registered = Arc::new(AtomicBool::new(false));
    let done = Arc::new(AtomicBool::new(false));
    let worker = {
        let (lift, park, registered, done) =
            (lift.clone(), park.clone(), registered.clone(), done.clone());
        thread::spawn(move || {
            // the item ends: completion first, then the wake of whoever registered
            done.store(true, Ordering::SeqCst);
            if registered.swap(false, Ordering::SeqCst) {
                let _ = park.notify();
            }
            lift.apply(8, |_| {});
        })
    };
    // the helper (this thread): the lift, then prepare, register, look, sleep
    lift.raise(30);
    lift.apply(8, |_| {});
    loop {
        park.prepare();
        registered.store(true, Ordering::SeqCst);
        if done.load(Ordering::SeqCst) {
            park.cancel();
            break;
        }
        sleep(&park);
    }
    lift.lower();
    lift.apply(8, |_| {});
    worker.join().unwrap();
    assert_eq!(lift.word(), 0, "the lift is given back");
}

fn pending_set_model() {
    let set = Arc::new(PendingSet::new(70));
    let newly = Arc::new([AtomicUsize::new(0), AtomicUsize::new(0)]);
    let taken = Arc::new([AtomicUsize::new(0), AtomicUsize::new(0)]);
    let idx = [1usize, 66usize];
    let s1 = {
        let (set, newly) = (set.clone(), newly.clone());
        thread::spawn(move || {
            if set.set(1) {
                newly[0].fetch_add(1, Ordering::SeqCst);
            }
            if set.set(66) {
                newly[1].fetch_add(1, Ordering::SeqCst);
            }
        })
    };
    let s2 = {
        let (set, newly) = (set.clone(), newly.clone());
        thread::spawn(move || {
            if set.set(66) {
                newly[1].fetch_add(1, Ordering::SeqCst);
            }
            if set.set(1) {
                newly[0].fetch_add(1, Ordering::SeqCst);
            }
        })
    };
    let t = {
        let (set, taken) = (set.clone(), taken.clone());
        thread::spawn(move || {
            for _ in 0..2 {
                if let Some(i) = set.take_from(0) {
                    let k = if i == 1 { 0 } else { 1 };
                    taken[k].fetch_add(1, Ordering::SeqCst);
                }
            }
        })
    };
    s1.join().unwrap();
    s2.join().unwrap();
    t.join().unwrap();
    for (k, &i) in idx.iter().enumerate() {
        let left = usize::from(set.contains(i));
        assert_eq!(
            newly[k].load(Ordering::SeqCst),
            taken[k].load(Ordering::SeqCst) + left,
            "index {i}: every index newly set is taken exactly once, or still set"
        );
    }
}

/// T346 (OD160): schedules known to show a planted fault, run before the random search so that the fault's negative control is caught on every run,
/// not on most. Each seed is one schedule of shuttle's random scheduler: the one it prints as "failing seed" when a run catches the fault, replayed with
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

fn explore(f: fn(), seeds: &[u64]) {
    #[cfg(loom)]
    {
        let mut b = loom::model::Builder::new();
        b.preemption_bound = Some(2);
        b.max_branches = 100_000;
        b.check(f);
        let _ = seeds;
    }
    #[cfg(shuttle)]
    {
        known_schedules(f, seeds);
        shuttle::check_pct(f, 5000, 3);
        shuttle::check_random(f, 5000);
    }
}

#[cfg(shuttle)]
#[test]
fn the_worker_never_sleeps_with_a_queued_item() {
    // (`fault-deferred-kick-lost`, then `fault-deferred-look-first`)
    explore(
        worker_never_sleeps_with_an_item,
        &[
            11395173081141846667,
            9328830128526114100,
            12214874393039082224,
            17132118846042736833,
        ],
    );
}

// (loom's `SeqCst` is acquire and release: it has no total order of them, and no sequentially consistent fence. The park word's prepare-then-look against a
// waker's queue-then-notify, and the lift's set-then-look against a change of the word, are store-buffering shapes that rest on that order, so loom reports a
// lost wake that cannot happen; shuttle's runs are sequentially consistent, and check them. The help of a helpable kind and the pending set have no such
// shape, and run under both.)
#[cfg(shuttle)]
#[test]
fn the_lift_is_the_highest_waiter_at_quiescence() {
    explore(lift_one_stays, &[8724590111873323314, 12252682269399123104]); // (`fault-lift-plain-store`)
}

#[cfg(shuttle)]
#[test]
fn the_lift_is_given_back_when_every_waiter_leaves() {
    explore(lift_both_leave, &[]);
}

#[test]
fn a_helper_runs_the_units_while_the_worker_is_preempted() {
    explore(help_helpable, &[10327027548488922955, 6417130977613759347]); // (`fault-help-try-running`)
}

#[cfg(shuttle)]
#[test]
fn a_helper_of_the_device_kind_sleeps_with_the_lift_and_is_woken() {
    explore(help_device, &[]);
}

#[test]
fn every_index_set_is_taken_once_or_is_still_set() {
    explore(pending_set_model, &[]);
}
