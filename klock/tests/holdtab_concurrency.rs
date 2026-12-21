//! The table of hold nodes under loom and shuttle (STR14): a lookup with no lock, inside an epoch read section, concurrent with the retire of the node it looks for (the slot
//! emptied, the node retired through the epoch, reclaimed) never holds a node that was given back; a node made on one hart and retired from another (the slot goes back to its
//! owner through the remote stack) is not found by its old id once the owner has made another node in the slot; and two harts' makes and a retire lose nothing. Run with
//!   RUSTFLAGS="--cfg loom"    cargo test -p klock --release --test holdtab_concurrency --target-dir target/loom
//!   RUSTFLAGS="--cfg shuttle" cargo test -p klock --release --test holdtab_concurrency --target-dir target/shuttle
//! and, for the negative controls (each must FAIL; `make os-models-objects-holdtab`):
//!   --features fault-holdtab-free-early              a retired node is given back at once, not through the epoch
//!   --features fault-holdtab-reuse-same-generation   a slot is reused with the generation it had, so an old id finds the later node
//!   --features fault-holdtab-push-relaxed            the remote stack's push and the owner's take are both Relaxed, so the owner may read a slot's generation from before its free
//!                                                    (weak memory: loom only; shuttle is sequentially consistent and passes)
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

/// Retire `id` in a read section, as the kernel does (`remove` takes one: a stale id may name a slot whose later node is being reclaimed).
fn remove(w: &World, tab: &Tab, id: u64) -> bool {
    let pin = w.domain.pin();
    tab.remove(id, &pin)
}

/// The index of the slot an id names (the table's own layout: the low 32 bits).
fn index_of(id: u64) -> u32 {
    id as u32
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
            assert!(remove(&w, &tab, a), "A is live");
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

/// The race the remote stack is for: another hart's retire of A (the generation moved on, the slot pushed on the owner's remote stack) **against the owner's make of B**, which takes the
/// stack with one swap when its own list is empty (the owner has one slot made, A's: B takes A's slot if the push is in, a fresh one if not). A reader looks A's id up throughout. Whatever
/// the order: B's id is not A's, the reader finds A whole or nothing and **never B** (an owner that read the slot's generation from before the free would give B A's id), and B is found.
fn remote_free_against_make_model() {
    let (w, tab) = world();
    ME.with(|m| m.set(MAKER));
    let a = tab.make(rec(100)).expect("room");
    let other = {
        let (w, tab) = (w.clone(), tab.clone());
        thread::spawn(move || {
            ME.with(|m| m.set(OTHER));
            assert!(remove(&w, &tab, a), "A is live");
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
    // (the owner, in this thread: its make races the remote retire)
    let b = tab.make(rec(200)).expect("room");
    assert_ne!(a, b, "an id was given twice");
    assert!(reader(&w, &tab, b, 200), "B is live");
    other.join().unwrap();
    reading.join().unwrap();
    ME.with(|m| m.set(MAIN));
    let pin = w.domain.pin();
    assert!(tab.get(a, &pin).is_none(), "a retired id found a node");
    assert!(tab.get(b, &pin).is_some());
    drop(pin);
    assert_eq!(tab.live(), 1);
    finish(w, tab);
}

/// Two harts free into one owner's remote stack at once (two compare-and-swaps on one head), and the owner then takes both with its one swap: no slot is lost (the next two makes
/// take the two freed slots, in a table with room for the fresh ones too), no id is given twice, and the retired ids find nothing.
fn two_remote_frees_model() {
    let world_and_tab = {
        ME.with(|m| m.set(MAIN));
        let w = Arc::new(World {
            domain: Domain::new(5, CFG),
            grave: Mutex::new(Vec::new()),
        });
        let tab = Arc::new(Tab::new(3, 8, R(w.clone())));
        (w, tab)
    };
    let (w, tab) = world_and_tab;
    ME.with(|m| m.set(MAKER));
    let a = tab.make(rec(100)).expect("room");
    let b = tab.make(rec(200)).expect("room");
    let one = {
        let (w, tab) = (w.clone(), tab.clone());
        thread::spawn(move || {
            ME.with(|m| m.set(OTHER));
            assert!(remove(&w, &tab, a));
        })
    };
    let two = {
        let (w, tab) = (w.clone(), tab.clone());
        thread::spawn(move || {
            ME.with(|m| m.set(READER));
            assert!(remove(&w, &tab, b));
        })
    };
    one.join().unwrap();
    two.join().unwrap();
    ME.with(|m| m.set(MAKER));
    let c = tab.make(rec(300)).expect("room");
    let d = tab.make(rec(400)).expect("room");
    let mut freed = [index_of(a), index_of(b)];
    let mut taken = [index_of(c), index_of(d)];
    freed.sort_unstable();
    taken.sort_unstable();
    assert_eq!(
        freed, taken,
        "a freed slot was lost, or a fresh one was taken before it"
    );
    for old in [a, b] {
        for new in [c, d] {
            assert_ne!(old, new, "an id was given twice");
        }
    }
    ME.with(|m| m.set(MAIN));
    let pin = w.domain.pin();
    assert!(tab.get(a, &pin).is_none() && tab.get(b, &pin).is_none());
    assert!(tab.get(c, &pin).is_some() && tab.get(d, &pin).is_some());
    drop(pin);
    finish(w, tab);
}

/// Two harts make at the same time (each in its own slots); then each retires the other's node at the same time (two remote frees into two owners): nothing is lost and every
/// retired id finds nothing.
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
    let cross = |hart: usize, id: u64| {
        let (w, tab) = (w.clone(), tab.clone());
        thread::spawn(move || {
            ME.with(|m| m.set(hart));
            assert!(remove(&w, &tab, id), "a made node is live");
        })
    };
    // (the maker of `a` retires `b` and the maker of `b` retires `a`)
    let (x, y) = (cross(MAKER, b), cross(OTHER, a));
    x.join().unwrap();
    y.join().unwrap();
    ME.with(|m| m.set(MAIN));
    let pin = w.domain.pin();
    assert!(tab.get(a, &pin).is_none() && tab.get(b, &pin).is_none());
    drop(pin);
    assert_eq!(tab.live(), 0);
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

#[test]
fn a_remote_retire_against_the_owners_make_never_hands_out_an_old_id() {
    check(remote_free_against_make_model);
}

#[test]
fn two_harts_free_into_one_owner_and_no_slot_is_lost() {
    check(two_remote_frees_model);
}
