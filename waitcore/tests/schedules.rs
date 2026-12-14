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
    fault_no_kick: bool,
    fault_no_unpark: bool,
}

const SOURCE: u64 = child_key(KIND_CHILD_END, 7);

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
        if p.up.contains(&object) {
            p.ready.push_back(key);
            self.readable.notify_all();
        } else {
            p.bound.insert(key, object);
        }
        Bound::Ok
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

    fn recheck(&self) -> bool {
        false
    }

    fn urgent(&self) -> bool {
        self.urgent.load(Ordering::SeqCst)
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

    fn expired(&self, _deadline: u64) -> bool {
        false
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
                    let seen = changes(&*sim);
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
                    let seen = changes(&*sim);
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
            let seen = changes(&*sim);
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
