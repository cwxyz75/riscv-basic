//! The shared port under shuttle's random schedules (LSC5): threads wait for objects of their own and for changes while others make
//! the objects ready, post changes and poll. **Every wait ends**: a wake that is lost leaves a thread asleep for good, which shuttle
//! reports as a deadlock. The two negative controls drop a kick and an unpark, and the model must fail with each.

use shuttle::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use shuttle::sync::{Arc, Condvar, Mutex};
use shuttle::thread;
use std::collections::{BTreeMap, VecDeque};
use waitcore::*;

const WAITERS: usize = 3;
const CHANGES: u64 = 2;

#[derive(Default)]
struct Port {
    /// Keys ready to be taken.
    ready: VecDeque<u64>,
    kick: bool,
    /// Armed one-shot bindings: key to object.
    bound: BTreeMap<u64, u64>,
    /// Objects that have their signal.
    up: Vec<u64>,
}

struct Sim {
    state: Mutex<State<usize>>,
    port: Mutex<Port>,
    readable: Condvar,
    parks: Vec<(Mutex<bool>, Condvar)>,
    changed: AtomicU64,
    /// A signal with a handler is pending.
    urgent: AtomicBool,
    changes: AtomicU64,
    taking: AtomicBool,
    fault_no_flag: bool,
    fault_no_kick: bool,
    fault_no_unpark: bool,
}

const SOURCE: u64 = child_key(KIND_CHILD_END, 7);
/// The child's process handle, which recording its end closes.
const CHILD: u64 = 500;
/// An object there is no room to bind.
const FULL: u64 = 501;

impl Sim {
    fn new(fault_no_kick: bool, fault_no_unpark: bool) -> Sim {
        Sim {
            state: Mutex::new(State::new()),
            port: Mutex::new(Port::default()),
            readable: Condvar::new(),
            parks: (0..WAITERS)
                .map(|_| (Mutex::new(false), Condvar::new()))
                .collect(),
            changed: AtomicU64::new(0),
            urgent: AtomicBool::new(false),
            changes: AtomicU64::new(0),
            taking: AtomicBool::new(false),
            fault_no_flag: false,
            fault_no_kick,
            fault_no_unpark,
        }
    }

    /// Object `o` gets its signal.
    fn signal(&self, o: u64) {
        let mut p = self.port.lock().unwrap();
        p.up.push(o);
        let keys: Vec<u64> = p
            .bound
            .iter()
            .filter(|&(_, &b)| b == o)
            .map(|(&k, _)| k)
            .collect();
        for k in keys {
            p.bound.remove(&k);
            p.ready.push_back(k);
        }
        self.readable.notify_all();
    }

    /// A child ends.
    fn end_child(&self) {
        let mut p = self.port.lock().unwrap();
        p.ready.push_back(SOURCE);
        self.readable.notify_all();
    }
}

impl Env for Sim {
    type Waker = usize;

    fn locked<R>(&self, f: impl FnOnce(&mut State<usize>) -> R) -> R {
        f(&mut self.state.lock().unwrap())
    }

    fn bind(&self, key: u64, object: u64, _mask: u32) -> Bound {
        let mut p = self.port.lock().unwrap();
        if object == FULL {
            return Bound::NoRoom;
        }
        if object == CHILD && self.changed.load(Ordering::SeqCst) != 0 {
            return Bound::Gone;
        }
        // (the child's stop does not come with its end)
        if p.up.contains(&object) && split_key(key).0 != KIND_CHILD_STOP {
            p.ready.push_back(key);
            self.readable.notify_all();
        } else {
            p.bound.insert(key, object);
        }
        Bound::Ok
    }

    fn bind_bytes(&self, key: u64, object: u64, mask: u32, _bytes: u32) -> Bound {
        self.bind(key, object, mask)
    }

    // (the one edge binding the library makes is a child's stop, which this child never does)
    fn bind_edge(&self, key: u64, object: u64, mask: u32) -> Bound {
        self.bind(key, object, mask)
    }

    fn unbind(&self, key: u64) {
        let mut p = self.port.lock().unwrap();
        p.bound.remove(&key);
        p.ready.retain(|&k| k != key);
    }

    fn take(&self, keys: &mut [u64; BATCH]) -> usize {
        let mut p = self.port.lock().unwrap();
        let mut n = 0;
        if p.kick {
            keys[n] = KEY_KICK;
            n += 1;
        }
        while n < BATCH {
            let Some(k) = p.ready.pop_front() else { break };
            keys[n] = k;
            n += 1;
        }
        n
    }

    fn source(&self, key: u64) -> bool {
        if key == KEY_SIGNALS {
            self.urgent.store(true, Ordering::SeqCst);
            return true;
        }
        assert_eq!(key, SOURCE);
        self.changed.fetch_add(1, Ordering::SeqCst);
        true
    }

    fn urgent(&self) -> bool {
        self.urgent.load(Ordering::SeqCst)
    }

    fn changes(&self) -> u64 {
        self.changes.load(Ordering::SeqCst)
    }

    fn add_change(&self) {
        self.changes.fetch_add(1, Ordering::SeqCst);
    }

    fn port_ready(&self) -> bool {
        let p = self.port.lock().unwrap();
        p.kick || !p.ready.is_empty()
    }

    fn set_taking(&self, on: bool) {
        self.taking.store(on, Ordering::SeqCst);
    }

    fn taking(&self) -> bool {
        !self.fault_no_flag && self.taking.load(Ordering::SeqCst)
    }

    fn kick(&self, on: bool) {
        if on && self.fault_no_kick {
            return;
        }
        let mut p = self.port.lock().unwrap();
        p.kick = on;
        self.readable.notify_all();
    }

    fn wait_port(&self, _deadline: u64) {
        let mut p = self.port.lock().unwrap();
        while p.ready.is_empty() && !p.kick {
            p = self.readable.wait(p).unwrap();
        }
    }

    fn prepare_park(&self, w: usize) {
        *self.parks[w].0.lock().unwrap() = false;
    }

    fn park(&self, w: usize, _deadline: u64) {
        let (m, c) = &self.parks[w];
        let mut woken = m.lock().unwrap();
        while !*woken {
            woken = c.wait(woken).unwrap();
        }
    }

    fn unpark(&self, w: usize) {
        if self.fault_no_unpark {
            return;
        }
        *self.parks[w].0.lock().unwrap() = true;
        self.parks[w].1.notify_all();
    }

    fn expired(&self, deadline: u64) -> bool {
        deadline == 0
    }
}

/// Waiter `i` waits twice for an object of its own; the last one instead waits for every child to have ended. Another thread makes
/// the objects ready and ends the children, and one polls meanwhile.
fn run(fault_no_kick: bool, fault_no_unpark: bool) {
    let sim = Arc::new(Sim::new(fault_no_kick, fault_no_unpark));
    let mut threads = Vec::new();
    for i in 0..WAITERS {
        let sim = sim.clone();
        threads.push(thread::spawn(move || {
            if i + 1 == WAITERS {
                loop {
                    let seen = sim.changes();
                    check(&*sim);
                    if sim.changed.load(Ordering::SeqCst) == CHANGES {
                        break;
                    }
                    wait(&*sim, i, &[], u64::MAX, seen);
                }
                return;
            }
            for round in 0..2 {
                let object = (i * 2 + round) as u64;
                loop {
                    let seen = sim.changes();
                    let out = wait(&*sim, i, &[(object, 1)], u64::MAX, seen);
                    match out {
                        Outcome::Ready(0) => break,
                        Outcome::Changed => {}
                        o => panic!("{o:?}"),
                    }
                }
                assert!(sim.port.lock().unwrap().up.contains(&object));
            }
        }));
    }
    let producer = {
        let sim = sim.clone();
        thread::spawn(move || {
            for round in 0..2 {
                for i in (0..WAITERS - 1).rev() {
                    sim.signal((i * 2 + round) as u64);
                }
                sim.end_child();
            }
        })
    };
    let poller = {
        let sim = sim.clone();
        thread::spawn(move || {
            for _ in 0..3 {
                check(&*sim);
                thread::yield_now();
            }
        })
    };
    for t in threads {
        t.join().unwrap();
    }
    producer.join().unwrap();
    poller.join().unwrap();
    let p = sim.port.lock().unwrap();
    assert!(p.bound.is_empty(), "a wait left a binding behind");
}

#[test]
fn every_wait_ends() {
    shuttle::check_random(|| run(false, false), 20_000);
}

#[test]
#[should_panic]
fn a_leader_that_is_not_kicked_is_caught() {
    shuttle::check_random(|| run(true, false), 20_000);
}

#[test]
#[should_panic]
fn a_waiter_that_is_not_unparked_is_caught() {
    shuttle::check_random(|| run(false, true), 20_000);
}

/// A signal with a handler ends a wait for an object that never gets ready, whoever takes it from the port; a child's end does not.
fn interrupted(fault_no_kick: bool, fault_no_unpark: bool) {
    let sim = Arc::new(Sim::new(fault_no_kick, fault_no_unpark));
    let mut threads = Vec::new();
    for i in 0..2 {
        let sim = sim.clone();
        threads.push(thread::spawn(move || loop {
            let seen = sim.changes();
            check(&*sim);
            if sim.urgent() {
                break;
            }
            match wait(&*sim, i, &[(100 + i as u64, 1)], u64::MAX, seen) {
                Outcome::Changed => assert!(sim.urgent(), "woken for nothing"),
                o => panic!("{o:?}"),
            }
        }));
    }
    let producer = {
        let sim = sim.clone();
        thread::spawn(move || {
            sim.end_child();
            let mut p = sim.port.lock().unwrap();
            p.ready.push_back(KEY_SIGNALS);
            sim.readable.notify_all();
        })
    };
    let poller = {
        let sim = sim.clone();
        thread::spawn(move || check(&*sim))
    };
    for t in threads {
        t.join().unwrap();
    }
    producer.join().unwrap();
    poller.join().unwrap();
}

#[test]
fn a_signal_ends_every_wait_for_an_object() {
    shuttle::check_random(|| interrupted(false, false), 20_000);
}

/// Two threads check while a child's end is on the port: a check returns only once it is recorded, whoever took it.
fn checked(fault_no_flag: bool) {
    let mut sim = Sim::new(false, false);
    sim.fault_no_flag = fault_no_flag;
    let sim = Arc::new(sim);
    sim.end_child();
    let checkers: Vec<_> = (0..2)
        .map(|_| {
            let sim = sim.clone();
            thread::spawn(move || {
                check(&*sim);
                assert_eq!(sim.changed.load(Ordering::SeqCst), 1, "not yet recorded");
            })
        })
        .collect();
    for t in checkers {
        t.join().unwrap();
    }
}

#[test]
fn a_check_returns_with_what_was_on_the_port_recorded() {
    shuttle::check_random(|| checked(false), 20_000);
}

#[test]
#[should_panic]
fn a_check_that_does_not_look_at_the_flag_is_caught() {
    shuttle::check_random(|| checked(true), 20_000);
}

/// A check with nothing on the port takes no lock: it goes through while another thread holds it.
#[test]
fn a_quiet_check_takes_no_lock() {
    shuttle::check_random(
        || {
            let sim = Arc::new(Sim::new(false, false));
            let held = sim.state.lock().unwrap();
            let checker = {
                let sim = sim.clone();
                thread::spawn(move || check(&*sim))
            };
            checker.join().unwrap(); // (a deadlock if the check takes the lock)
            drop(held);
        },
        100,
    );
}

/// A child that is over when it is bound, with another thread checking: both bindings are made before anyone can close the handle.
fn adopted(end_first: bool) {
    let sim = Arc::new(Sim::new(false, false));
    sim.signal(CHILD);
    let checker = {
        let sim = sim.clone();
        thread::spawn(move || check(&*sim))
    };
    let (end, stop) = ((SOURCE, 1), (child_key(KIND_CHILD_STOP, 7), 2));
    let bound = if end_first {
        // (the order that is wrong, by hand)
        sim.bind(end.0, CHILD, end.1) == Bound::Ok && {
            thread::yield_now();
            sim.bind(stop.0, CHILD, stop.1) == Bound::Ok
        }
    } else {
        watch(&*sim, CHILD, end, stop)
    };
    assert!(bound, "the start failed for a child that ran");
    checker.join().unwrap();
}

#[test]
fn a_child_that_ends_at_once_is_still_taken() {
    shuttle::check_random(|| adopted(false), 20_000);
}

#[test]
#[should_panic]
fn binding_the_end_first_is_caught() {
    shuttle::check_random(|| adopted(true), 20_000);
}

/// A wait with no room for its objects and a poll (a deadline that has passed, which `park` and `wait_port` here would sleep
/// through) beside a wait that sleeps: whichever of them leads hands the lead on as it goes.
#[test]
fn a_wait_that_leaves_without_sleeping_hands_the_lead_on() {
    shuttle::check_random(
        || {
            let sim = Arc::new(Sim::new(false, false));
            let full = {
                let sim = sim.clone();
                thread::spawn(move || {
                    let out = wait(&*sim, 0, &[(10, 1), (FULL, 1)], u64::MAX, 0);
                    assert_eq!(out, Outcome::NoRoom);
                })
            };
            let polls = {
                let sim = sim.clone();
                thread::spawn(move || {
                    assert_eq!(wait(&*sim, 1, &[(11, 1)], 0, 0), Outcome::Timeout);
                })
            };
            let sleeps = {
                let sim = sim.clone();
                thread::spawn(move || {
                    assert_eq!(wait(&*sim, 2, &[(12, 1)], u64::MAX, 0), Outcome::Ready(0));
                })
            };
            sim.signal(12);
            full.join().unwrap();
            polls.join().unwrap();
            sleeps.join().unwrap();
            assert!(
                sim.port.lock().unwrap().bound.is_empty(),
                "a wait left a binding behind"
            );
        },
        20_000,
    );
}
