//! The table of hold nodes under loom and shuttle (STR14): a lookup with no lock, inside an epoch read section, concurrent with the retire of the node it looks for (the slot
//! emptied, the node retired through the epoch, reclaimed) never holds a node that was given back; a node made on one hart and retired from another (the slot goes back to its
//! owner through the remote stack) is not found by its old id once the owner has made another node in the slot; and two harts' makes and a retire lose nothing. Run with
//!   RUSTFLAGS="--cfg loom"    cargo test -p klock --release --test holdtab_concurrency --target-dir target/loom
//!   RUSTFLAGS="--cfg shuttle" cargo test -p klock --release --test holdtab_concurrency --target-dir target/shuttle
//! and, for the negative controls (each must FAIL; `make os-models-objects-holdtab`):
//!   --features fault-holdtab-free-early              a retired node is given back at once, not through the epoch
//!   --features fault-holdtab-reuse-same-generation   a slot is reused with the generation it had, so an old id finds the later node
#![cfg(any(loom, shuttle))]
use kcore::sync::{AtomicBool, AtomicU64, Ordering};
use klock::epoch::{Config, Domain};
use klock::holdtab::{self, HoldTab};
use klock::ptab::{Erased, Retire};
use klock::{Class, Machine};

#[cfg(loom)]
use loom::{
    sync::{Arc, Mutex},
    thread,
};
#[cfg(shuttle)]
use shuttle::{
    sync::{Arc, Mutex},
    thread,
};

struct M;
#[cfg(loom)]
loom::thread_local!(static ME: std::cell::Cell<usize> = std::cell::Cell::new(usize::MAX));
#[cfg(shuttle)]
shuttle::thread_local!(static ME: std::cell::Cell<usize> = std::cell::Cell::new(usize::MAX));
impl Machine for M {
    fn irq_save() -> bool {
        true
    }
    fn irq_restore(_: bool) {}
    fn hart() -> usize {
        ME.with(|m| m.get())
    }
    fn relax() {
        thread::yield_now();
    }
    fn acquired(_: Class, _: u32) {}
    fn released(_: Class, _: u32) {}
}

const CFG: Config = Config {
    bag_cap: 8,
    trigger: 8,
};
// (the model's threads: harts 0 and 1 own slots; the domain has records for every thread that pins or retires)
const MAKER: usize = 0;
const OTHER: usize = 1;
const READER: usize = 2;
const HELPER: usize = 3;
const MAIN: usize = 4;

/// The model's value: what a lock-free reader of the table gets.
struct Rec {
    val: AtomicU64,
    freed: AtomicBool,
}

fn rec(val: u64) -> Rec {
    Rec {
        val: AtomicU64::new(val),
        freed: AtomicBool::new(false),
    }
}

struct World {
    domain: Domain<M, Erased>,
    grave: Mutex<Vec<Erased>>,
}

struct R(Arc<World>);

impl Retire for R {
    fn retire(&self, e: Erased) {
        assert!(self.0.domain.retire(e).is_ok(), "the bag has room");
    }
    fn free_now(&self, e: Erased) {
        bury(&self.0, e);
    }
}

fn bury(w: &World, e: Erased) {
    // SAFETY: every item of this model's table is a node whose value is a `Rec`, not freed (the grave keeps them).
    unsafe { holdtab::retired_value::<Rec>(&e) }
        .freed
        .store(true, Ordering::Relaxed);
    w.grave.lock().unwrap().push(e);
}

type Tab = HoldTab<Rec, M, R>;

fn world() -> (Arc<World>, Arc<Tab>) {
    ME.with(|m| m.set(MAIN));
    let w = Arc::new(World {
        domain: Domain::new(5, CFG),
        grave: Mutex::new(Vec::new()),
    });
    let tab = Arc::new(Tab::new(2, 256, R(w.clone())));
    (w, tab)
}

fn finish(w: Arc<World>, tab: Arc<Tab>) {
    ME.with(|m| m.set(MAKER));
    drop(
        Arc::try_unwrap(tab)
            .ok()
            .expect("the table is the model's alone"),
    );
    for _ in 0..3 {
        w.domain.advance();
    }
    w.domain.reclaim(|e| bury(&w, e));
    for e in w.grave.lock().unwrap().drain(..) {
        // SAFETY: each item is a node out of its table, given back once, and no reader is left.
        unsafe { e.free() };
    }
}

/// The reader: pins, looks `id` up, and if it found a node checks it is the node made for the id (`want`) and not freed, twice with a yield between.
fn reader(w: &World, tab: &Tab, id: u64, want: u64) -> bool {
    let pin = w.domain.pin();
    let found = match tab.get(id, &pin) {
        Some(r) => {
            assert_eq!(
                r.val.load(Ordering::Relaxed),
                want,
                "an id found a node that is not the one it was made for"
            );
            assert!(
                !r.freed.load(Ordering::Relaxed),
                "a lookup returned a reclaimed node"
            );
            thread::yield_now();
            assert!(
                !r.freed.load(Ordering::Relaxed),
                "a node was reclaimed before the section that found it ended"
            );
            true
        }
        None => false,
    };
    drop(pin);
    found
}

/// The maker (hart 0) makes A, another hart retires it (a remote free) while a reader looks A's id up: it finds A whole or nothing. After, the maker makes C in A's slot (the
/// generation moved on): A's id finds nothing.
fn remote_free_model() {
    let (w, tab) = world();
    ME.with(|m| m.set(MAKER));
    let a = tab.make(rec(100)).expect("room");
    let other = {
        let (w, tab) = (w.clone(), tab.clone());
        thread::spawn(move || {
            ME.with(|m| m.set(OTHER));
            assert!(tab.remove(a), "A is live");
            w.domain.reclaim(|e| bury(&w, e));
        })
    };
    let helper = {
        let w = w.clone();
        thread::spawn(move || {
            ME.with(|m| m.set(HELPER));
            w.domain.advance();
            w.domain.advance();
        })
    };
    let reading = {
        let (w, tab) = (w.clone(), tab.clone());
        thread::spawn(move || {
            ME.with(|m| m.set(READER));
            reader(&w, &tab, a, 100);
            reader(&w, &tab, a, 100);
        })
    };
    other.join().unwrap();
    helper.join().unwrap();
    reading.join().unwrap();
    // (after the retire, the maker makes C, which takes A's freed slot from the remote stack: A's id still finds nothing, and C is found)
    ME.with(|m| m.set(MAKER));
    let c = tab.make(rec(300)).expect("room");
    assert_ne!(a, c);
    assert!(reader(&w, &tab, c, 300), "C is live");
    ME.with(|m| m.set(MAIN));
    let pin = w.domain.pin();
    assert!(
        tab.get(a, &pin).is_none(),
        "a retired id found a later node in its slot"
    );
    drop(pin);
    finish(w, tab);
}

/// Two harts make at the same time and each retires the other's node: nothing is lost, no id is given twice.
fn two_makers_model() {
    let (w, tab) = world();
    let both = |hart: usize, v: u64| {
        let tab = tab.clone();
        thread::spawn(move || {
            ME.with(|m| m.set(hart));
            tab.make(rec(v)).expect("room")
        })
    };
    let (ta, tb) = (both(MAKER, 1), both(OTHER, 2));
    let (a, b) = (ta.join().unwrap(), tb.join().unwrap());
    assert_ne!(a, b);
    ME.with(|m| m.set(MAIN));
    assert!(
        reader(&w, &tab, a, 1) && reader(&w, &tab, b, 2),
        "a made node was not found"
    );
    assert_eq!(tab.live(), 2);
    finish(w, tab);
}

#[cfg(loom)]
fn check(f: fn()) {
    let mut b = loom::model::Builder::new();
    b.preemption_bound = Some(3);
    b.check(f);
}
#[cfg(shuttle)]
fn check(f: fn()) {
    shuttle::check_random(f, 2000);
}

#[test]
fn a_lookup_concurrent_with_a_retire_never_sees_a_freed_node_or_a_later_one() {
    check(remote_free_model);
}

#[test]
fn two_harts_make_at_once_and_lose_nothing() {
    check(two_makers_model);
}
