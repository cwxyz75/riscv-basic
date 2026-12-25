//! `shared` under loom (DSC3): two threads sharing at once, a flag set racing a share, and a reader asleep from before the share that must hear the other
//! side's `SHUT_RD`, with a negative control for each rule. `RUSTFLAGS="--cfg loom" cargo test --release --test shared_loom`.
#![cfg(loom)]

use loom::sync::atomic::{AtomicU64, Ordering::SeqCst};
use loom::sync::{Arc, Condvar, Mutex};
use loom::thread;
use waitcore::shared::{self, decode, local, Cell, Word, NONBLOCK, SHUT_RD};

#[derive(Default)]
struct World {
    /// The events' flags, `None` once closed (the handle is the index plus one).
    events: Vec<Option<u32>>,
    /// How many times the watchers were rung.
    rings: u64,
}

struct Model {
    word: AtomicU64,
    w: Mutex<World>,
    /// Told on every change of an event and on every ring: what a sleeper binds to.
    bell: Condvar,
}

impl Model {
    fn new(flags: u32) -> Arc<Model> {
        Arc::new(Model {
            word: AtomicU64::new(local(flags)),
            w: Mutex::new(World::default()),
            bell: Condvar::new(),
        })
    }
    fn open(&self) -> usize {
        self.w
            .lock()
            .unwrap()
            .events
            .iter()
            .filter(|e| e.is_some())
            .count()
    }
}

impl Cell for Model {
    fn load(&self) -> u64 {
        self.word.load(SeqCst)
    }
    fn cas(&self, old: u64, new: u64) -> bool {
        self.word.compare_exchange(old, new, SeqCst, SeqCst).is_ok()
    }
    fn make(&self, flags: u32) -> Option<u64> {
        let mut w = self.w.lock().unwrap();
        w.events.push(Some(flags));
        Some(w.events.len() as u64)
    }
    fn put(&self, ev: u64, flags: u32) {
        self.w.lock().unwrap().events[ev as usize - 1] = Some(flags);
    }
    fn signal(&self, ev: u64, flag: u32, on: bool) {
        let mut w = self.w.lock().unwrap();
        let e = w.events[ev as usize - 1].as_mut().expect("an open event");
        if on {
            *e |= flag;
        } else {
            *e &= !flag;
        }
        self.bell.notify_all();
    }
    fn read(&self, ev: u64) -> u32 {
        self.w.lock().unwrap().events[ev as usize - 1].expect("an open event")
    }
    fn close(&self, ev: u64) {
        self.w.lock().unwrap().events[ev as usize - 1] = None;
    }
    fn ring(&self) {
        self.w.lock().unwrap().rings += 1;
        self.bell.notify_all();
    }
}

/// The same, with the ring left out (the negative control of the ring).
struct NoRing(Arc<Model>);

impl Cell for NoRing {
    fn load(&self) -> u64 {
        self.0.load()
    }
    fn cas(&self, o: u64, n: u64) -> bool {
        self.0.cas(o, n)
    }
    fn make(&self, f: u32) -> Option<u64> {
        self.0.make(f)
    }
    fn put(&self, e: u64, f: u32) {
        self.0.put(e, f)
    }
    fn signal(&self, e: u64, f: u32, o: bool) {
        self.0.signal(e, f, o)
    }
    fn read(&self, e: u64) -> u32 {
        self.0.read(e)
    }
    fn close(&self, e: u64) {
        self.0.close(e)
    }
    fn ring(&self) {}
}

/// A setter that writes the word as it read it, with no compare-and-swap (the negative control of the set).
fn set_plain(m: &Model, flag: u32) {
    let w = m.load();
    match decode(w) {
        Word::Local(f) => m.word.store(local(f | flag), SeqCst),
        Word::Shared(ev) => m.signal(ev, flag, true),
    }
}

fn model(f: impl Fn() + Sync + Send + 'static) {
    let mut b = loom::model::Builder::new();
    b.preemption_bound = Some(3);
    b.check(f);
}

/// Sleep until `SHUT_RD`: the registration (the count of rings) is read before the word, as the protocol asks.
fn sleep_for_shut_rd<C: Cell>(m: &Model, c: &C) {
    loop {
        let r0 = m.w.lock().unwrap().rings;
        match decode(c.load()) {
            Word::Local(f) if f & SHUT_RD != 0 => return,
            Word::Local(_) => {
                let mut w = m.w.lock().unwrap();
                while w.rings == r0 {
                    w = m.bell.wait(w).unwrap();
                }
            }
            Word::Shared(ev) => {
                let mut w = m.w.lock().unwrap();
                while w.events[ev as usize - 1].expect("open") & SHUT_RD == 0 {
                    w = m.bell.wait(w).unwrap();
                }
                return;
            }
        }
    }
}

#[test]
fn two_threads_sharing_at_once_make_one_event() {
    model(|| {
        let m = Model::new(NONBLOCK);
        let t = {
            let m = m.clone();
            thread::spawn(move || shared::share(&*m).unwrap())
        };
        let mine = shared::share(&*m).unwrap();
        let theirs = t.join().unwrap();
        assert!(mine != theirs, "exactly one of them published");
        assert_eq!(m.open(), 1, "the other closed its own");
        assert!(matches!(decode(m.load()), Word::Shared(_)));
        assert_eq!(shared::flags(&*m), NONBLOCK);
    });
}

#[test]
fn a_set_racing_a_share_loses_no_bit() {
    model(|| {
        let m = Model::new(0);
        let t = {
            let m = m.clone();
            thread::spawn(move || shared::set(&*m, NONBLOCK, true))
        };
        assert!(shared::share(&*m).unwrap());
        t.join().unwrap();
        assert!(matches!(decode(m.load()), Word::Shared(_)));
        assert_eq!(shared::flags(&*m), NONBLOCK, "the bit is in the event");
        assert_eq!(m.open(), 1);
    });
}

#[test]
fn two_sets_and_a_share_keep_both_bits() {
    model(|| {
        let m = Model::new(0);
        let a = {
            let m = m.clone();
            thread::spawn(move || shared::set(&*m, NONBLOCK, true))
        };
        let b = {
            let m = m.clone();
            thread::spawn(move || shared::set(&*m, SHUT_RD, true))
        };
        shared::share(&*m).unwrap();
        a.join().unwrap();
        b.join().unwrap();
        assert_eq!(shared::flags(&*m), NONBLOCK | SHUT_RD);
    });
}

/// Run alone by the Makefile (`neg_control.sh`), which wants it to fail.
#[test]
#[ignore]
fn neg_a_set_made_after_the_publish_without_a_swap_is_lost() {
    model(|| {
        let m = Model::new(0);
        let t = {
            let m = m.clone();
            thread::spawn(move || set_plain(&m, NONBLOCK))
        };
        assert!(shared::share(&*m).unwrap());
        t.join().unwrap();
        assert!(matches!(decode(m.load()), Word::Shared(_)), "published");
        assert_eq!(shared::flags(&*m), NONBLOCK);
    });
}

#[test]
fn a_reader_asleep_before_the_share_hears_the_other_sides_shut_rd() {
    model(|| {
        let m = Model::new(0);
        let r = {
            let m = m.clone();
            thread::spawn(move || sleep_for_shut_rd(&m, &*m))
        };
        // (the share, then the other process's shutdown, which reaches the event)
        shared::share(&*m).unwrap();
        shared::set(&*m, SHUT_RD, true);
        r.join().unwrap();
    });
}

/// Run alone by the Makefile (`neg_control.sh`), which wants it to fail (loom finds the deadlock).
#[test]
#[ignore]
fn neg_a_share_that_does_not_ring_leaves_the_reader_asleep() {
    model(|| {
        let m = Model::new(0);
        let r = {
            let m = m.clone();
            thread::spawn(move || sleep_for_shut_rd(&m, &*m))
        };
        let c = NoRing(m.clone());
        shared::share(&c).unwrap();
        shared::set(&c, SHUT_RD, true);
        r.join().unwrap();
    });
}
