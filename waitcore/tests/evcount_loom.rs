//! `evcount` under loom (EPL2): every interleaving of writers and takers leaves the levels matching the counter, counts every write
//! once, and leaves no writer asleep with room for it. `RUSTFLAGS="--cfg loom" cargo test --release --test evcount_loom`.
#![cfg(loom)]

use loom::sync::atomic::{fence, AtomicU64, Ordering::SeqCst};
use loom::sync::{Arc, Condvar, Mutex};
use loom::thread;
use waitcore::evcount::{self, Counter, Wake, MAX};

const READABLE: u64 = 1;
const WRITABLE: u64 = 2;
const PULSED: u64 = 4;

#[derive(Default)]
struct Model {
    v: AtomicU64,
    stuck: AtomicU64,
    signals: AtomicU64,
    /// Publications that set READABLE: what an edge-triggered reader is told.
    read_asserts: AtomicU64,
    /// Rising edges of the pulse's signal: what an edge-triggered binding has been told. The port it sleeps on.
    edges: Mutex<u64>,
    port: Condvar,
}

impl Model {
    fn new(v: u64) -> Arc<Model> {
        let m = Arc::new(Model::default());
        m.v.store(v, SeqCst);
        evcount::sync(&*m);
        m
    }
    fn check(&self) {
        let (r, w) = evcount::levels(self.v.load(SeqCst));
        let s = self.signals.load(SeqCst);
        assert_eq!(
            (s & READABLE != 0, s & WRITABLE != 0),
            (r, w),
            "the levels are stale"
        );
    }
}

impl Counter for Model {
    // (loom reads a `SeqCst` access as acquire/release: the fence before each load gives it the one order the protocol asks for)
    fn load(&self) -> u64 {
        fence(SeqCst);
        self.v.load(SeqCst)
    }
    fn cas(&self, old: u64, new: u64) -> bool {
        self.v.compare_exchange(old, new, SeqCst, SeqCst).is_ok()
    }
    // (the machine reads the signals, then signals: two steps, as here)
    fn publish(&self, readable: bool, writable: bool, wake: Wake) {
        let up = self.signals.load(SeqCst);
        let up = (up & READABLE != 0, up & WRITABLE != 0);
        let raise = evcount::raises((readable, writable), up, wake);
        let set = u64::from(raise.0) * READABLE | u64::from(raise.1) * WRITABLE;
        let clear = u64::from(!readable) * READABLE | u64::from(!writable) * WRITABLE;
        let mut old = self.signals.load(SeqCst);
        while let Err(now) = self
            .signals
            .compare_exchange(old, old & !clear | set, SeqCst, SeqCst)
        {
            old = now;
        }
        if raise.0 {
            self.read_asserts.fetch_add(1, SeqCst);
        }
    }
    fn stuck_add(&self) {
        self.stuck.fetch_add(1, SeqCst);
    }
    fn stuck_sub(&self) {
        self.stuck.fetch_sub(1, SeqCst);
    }
    fn stuck(&self) -> u64 {
        fence(SeqCst);
        self.stuck.load(SeqCst)
    }
    fn pulse(&self) {
        self.signals.fetch_and(!PULSED, SeqCst);
        if self.signals.fetch_or(PULSED, SeqCst) & PULSED == 0 {
            *self.edges.lock().unwrap() += 1;
            self.port.notify_all();
        }
    }
}

fn model(f: impl Fn() + Sync + Send + 'static) {
    let mut b = loom::model::Builder::new();
    b.preemption_bound = Some(3);
    b.check(f);
}

#[test]
fn a_write_racing_a_read_leaves_the_levels_right() {
    model(|| {
        let m = Model::new(1);
        let w = {
            let m = m.clone();
            thread::spawn(move || assert!(evcount::add(&*m, 2)))
        };
        let got = evcount::take(&*m, false).expect("1 was there");
        w.join().unwrap();
        m.check();
        assert_eq!(got + m.load(), 3, "each write is counted once");
    });
}

#[test]
fn a_semaphore_and_two_writers() {
    model(|| {
        let m = Model::new(0);
        let w = {
            let m = m.clone();
            thread::spawn(move || assert!(evcount::add(&*m, 1)))
        };
        let t = {
            let m = m.clone();
            thread::spawn(move || u64::from(evcount::take(&*m, true).is_some()))
        };
        assert!(evcount::add(&*m, 1));
        w.join().unwrap();
        let got = t.join().unwrap();
        m.check();
        assert_eq!(got + m.load(), 2);
    });
}

/// The pulse's wait: the binding was made when `seen` was read.
fn wait_pulse(m: &Model, seen: &mut u64) -> Result<(), ()> {
    let mut edges = m.edges.lock().unwrap();
    while *edges == *seen {
        edges = m.port.wait(edges).unwrap();
    }
    *seen = *edges;
    Ok(())
}

#[test]
fn a_writer_with_no_room_is_woken_by_the_take_that_makes_it() {
    model(|| {
        let m = Model::new(MAX - 1);
        let w = {
            let m = m.clone();
            thread::spawn(move || {
                let mut seen = *m.edges.lock().unwrap();
                evcount::add_waiting(&*m, 5, || wait_pulse(&m, &mut seen)).unwrap();
            })
        };
        assert_eq!(evcount::take(&*m, false).map(|_| ()), Some(()));
        w.join().unwrap();
        m.check();
    });
}

#[test]
fn two_stuck_writers_and_two_takes() {
    model(|| {
        let m = Model::new(MAX);
        let writers: Vec<_> = (0..2)
            .map(|_| {
                let m = m.clone();
                thread::spawn(move || {
                    let mut seen = *m.edges.lock().unwrap();
                    evcount::add_waiting(&*m, 1, || wait_pulse(&m, &mut seen)).unwrap();
                })
            })
            .collect();
        // (two units of room, one at a time: each writer needs one)
        for _ in 0..2 {
            assert!(evcount::take(&*m, true).is_some(), "full or nearly");
        }
        for w in writers {
            w.join().unwrap();
        }
        m.check();
        assert_eq!(m.load(), MAX);
    });
}

/// An edge reader is told of a write that lands in a counter already readable, while a take races it: unless the take had it.
#[test]
fn a_write_is_an_edge_for_the_reader_or_is_taken() {
    model(|| {
        let m = Model::new(1);
        let before = m.read_asserts.load(SeqCst);
        let t = {
            let m = m.clone();
            thread::spawn(move || evcount::take(&*m, false).expect("1 was there"))
        };
        assert!(evcount::add(&*m, 2));
        let got = t.join().unwrap();
        m.check();
        assert!(got == 3 || m.read_asserts.load(SeqCst) > before);
    });
}
