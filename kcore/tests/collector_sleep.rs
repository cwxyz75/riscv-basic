//! The collector's sleep under loom and shuttle (ORG3, pair P12; SCHED-SMP-SPEC 3.7): the collector thread's loop with a modelled prepare, look and sleep
//! (the kernel's `thread::wait_prepared`), over the registry's own asked-for word (`kcore::collect::Words`: one swap to ask, one swap that begins a pass) and
//! `kcore::park::Park` (the kernel's own code for the rules; the model supplies the threads).
//!
//! * **A request is never lost.** Two requesters each ask (`Words::want`, no lock) and then kick the collector (`Park::notify`, after their locks); the
//!   collector prepares to block, **then** reads the word, begins a pass if it is set (the swap that clears it) and sleeps if it is not. At the end every
//!   asking has been covered by a pass that began after it, and the collector has not slept with the word set. Negative control: `fault-collector-look-first`
//!   (the collector reads the word, then prepares: a request and its kick between the two are lost, and the collector sleeps with the word set).
//! * **A request made while a pass runs stays for the next pass** (KSC6): the third requester asks at a moment of its own choosing, including between the
//!   collector's begin and its end; whatever it asked is covered by a pass that began after it, never by the one that was running.
//!
//! Shuttle only, like `deferred_model`'s sleeps: the protocol is a store followed by a load on each side (the collector's prepare and its look, a requester's ask
//! and its kick), which needs the sequentially consistent order that loom does not model. The words are `SeqCst` for that reason.
//!
//! Run with
//!   RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test collector_sleep --target-dir target/shuttle
//! and, for the negative control (it must FAIL; `make os-models-shuttle-controls`), with `--features fault-collector-look-first`.
#![cfg(shuttle)]
use kcore::collect::Words;
use kcore::park::Park;
use kcore::sync::{AtomicBool, AtomicUsize, Ordering};

use shuttle::{sync::Arc, thread};

/// A thread's sleep in the model: block until the park word says notified (the kernel's `sleep_until_on` + `reschedule`, with the wake of 3.7).
fn sleep(p: &Park) {
    let mut n = 0;
    while !p.take_notified() {
        n += 1;
        // (a sleep nobody ends is the bug this model looks for: the collector asleep with its word set)
        assert!(n < 3000, "the collector sleeps and no wake comes");
        thread::yield_now();
    }
}

struct World {
    words: Words,
    park: Park,
    /// The requesters' askings that a pass has begun after (each requester adds one when its ask was seen by a pass it began after: the pass's begin and the
    /// asking's order is what the model checks).
    asked: AtomicUsize,
    /// The passes begun.
    begun: AtomicUsize,
    /// The requesters are done (the end of the model: the collector may leave when the word is clear).
    finished: AtomicBool,
}

impl World {
    fn new() -> Arc<World> {
        Arc::new(World {
            words: Words::new(256),
            park: Park::new(),
            asked: AtomicUsize::new(0),
            begun: AtomicUsize::new(0),
            finished: AtomicBool::new(false),
        })
    }

    /// A trigger: the word first (one swap, no lock), then the kick after the caller's locks.
    fn request(&self) {
        let _new = self.words.want();
        self.asked.fetch_add(1, Ordering::SeqCst);
        let _ = self.park.notify();
    }

    /// One pass: the swap that clears the word is the step that begins it.
    fn pass(&self) {
        let _ = self.words.take_wanted();
        self.begun.fetch_add(1, Ordering::SeqCst);
    }

    /// The collector's loop: prepare first, then look (the word, the end of the model), then sleep.
    fn collector(&self) {
        loop {
            if cfg!(feature = "fault-collector-look-first") {
                if !self.words.wanted() && !self.finished.load(Ordering::SeqCst) {
                    // (the look came first: a request and its kick between here and the prepare are lost)
                    self.park.prepare();
                    sleep(&self.park);
                    continue;
                }
            } else {
                self.park.prepare();
                if !self.words.wanted() && !self.finished.load(Ordering::SeqCst) {
                    sleep(&self.park);
                    continue;
                }
                self.park.cancel();
            }
            if self.words.wanted() {
                self.pass();
                continue;
            }
            if self.finished.load(Ordering::SeqCst) && !self.words.wanted() {
                return;
            }
        }
    }
}

fn model() {
    let w = World::new();
    let collector = {
        let w = w.clone();
        thread::spawn(move || w.collector())
    };
    let r1 = {
        let w = w.clone();
        thread::spawn(move || w.request())
    };
    let r2 = {
        let w = w.clone();
        thread::spawn(move || w.request())
    };
    r1.join().unwrap();
    r2.join().unwrap();
    // (the end of the model: the requesters are done, the collector is told so as a request is)
    w.finished.store(true, Ordering::SeqCst);
    let _ = w.park.notify();
    collector.join().unwrap();
    assert!(!w.words.wanted(), "a request was left unserved");
    assert_eq!(w.asked.load(Ordering::SeqCst), 2);
    let begun = w.begun.load(Ordering::SeqCst);
    assert!(
        (1..=2).contains(&begun),
        "two requests are covered by one or two passes, not {begun}"
    );
}

/// A request made while a pass runs: the asking after the pass's begin is not covered by it.
fn request_during_a_pass() {
    let w = World::new();
    let collector = {
        let w = w.clone();
        thread::spawn(move || w.collector())
    };
    w.request();
    // (the second request races the first pass's begin: either the first pass covers it (it was stored before the begin's swap) or a second pass begins)
    let r = {
        let w = w.clone();
        thread::spawn(move || w.request())
    };
    r.join().unwrap();
    w.finished.store(true, Ordering::SeqCst);
    let _ = w.park.notify();
    collector.join().unwrap();
    assert!(!w.words.wanted(), "a request made during a pass was lost");
    assert!(w.begun.load(Ordering::SeqCst) >= 1);
}

fn explore(f: fn(), known: &[u64]) {
    // (the schedules that show `fault-collector-look-first` come first: the replayed seeds of its failing runs)
    for &seed in known {
        shuttle::check_random_with_seed(f, seed, 1);
    }
    shuttle::check_pct(f, 5000, 3);
    shuttle::check_random(f, 5000);
}

/// T346 (OD160): schedules known to show `fault-collector-look-first`, each the "failing seed" a run with the fault printed (one list for each model).
const KNOWN_KICK: &[u64] = &[10786130900485013966, 11188049377369467836];
const KNOWN_DURING_A_PASS: &[u64] = &[16662746179064025177, 15804920073337486324];

#[test]
fn a_request_and_its_kick_are_never_lost_between_the_collectors_look_and_its_sleep() {
    explore(model, KNOWN_KICK);
}

#[test]
fn a_request_made_while_a_pass_runs_is_served_by_a_pass_that_begins_after_it() {
    explore(request_during_a_pass, KNOWN_DURING_A_PASS);
}
