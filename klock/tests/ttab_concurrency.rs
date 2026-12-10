//! The thread table under loom and shuttle (TTB1, OD315 (8)): a lookup by thread id that runs with no lock, inside an epoch read section, concurrently with
//! the removal of the thread it looks for (the record unlinked under its shard's lock, retired, the epoch moved on, reclaimed) never holds a record that was
//! given back; a lookup concurrent with an insert finds nothing or the whole record; two writers of one shard (inserts that share a bucket) lose none; and a
//! conditional remove that declines leaves the record where it was. Run with
//!   RUSTFLAGS="--cfg loom"    cargo test -p klock --release --test ttab_concurrency --target-dir target/loom
//!   RUSTFLAGS="--cfg shuttle" cargo test -p klock --release --test ttab_concurrency --target-dir target/shuttle
//! and, for the negative controls (each must FAIL; `make os-models-objects-ptab`):
//!   --features fault-ttab-free-early        a removed record is given back at once, not through the epoch
//!   --features fault-ttab-publish-relaxed   an insert publishes the record with a `Relaxed` store (loom only: shuttle's memory is sequentially consistent)
//!
//! The model's records are never really freed while the model runs: the reclaim (and, under the first control, the retire itself) marks the record's value
//! `freed` and keeps its memory in a graveyard until the threads are joined, so a reader that holds a reclaimed record sees the mark instead of freed
//! memory. Thread ids 1, 65 and 129 share a shard and a bucket (4 shards: `tid & 3`; then `(tid >> 2) & 15`), so the reader of one walks through the others.
#![cfg(any(loom, shuttle))]
use kcore::sync::{AtomicBool, AtomicU64, Ordering};
use klock::epoch::{Config, Domain};
use klock::ptab::{Erased, Retire};
use klock::ttab::{self, NodeBox, Table};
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
    trigger: 8, // (no advance inside a retire: the helper's advances are the model's own steps)
};
const WRITER: usize = 0;
const HELPER: usize = 1;
const WRITER2: usize = 2;
const READER: usize = 3;
const MAIN: usize = 4;

/// The model's record value: what a lock-free reader of the table gets.
struct Rec {
    /// Written when the record is made, before it is published: a reader that sees another value saw a record that was not whole.
    val: AtomicU64,
    /// Set when the record is given back (see the module comment).
    freed: AtomicBool,
}

fn rec(val: u64) -> NodeBox<Rec> {
    NodeBox::new(Rec {
        val: AtomicU64::new(val),
        freed: AtomicBool::new(false),
    })
}

struct World {
    domain: Domain<M, Erased>,
    /// The records given back, kept until the end of the model.
    grave: Mutex<Vec<Erased>>,
}

/// The retire the table is given: into the model's domain; a record given back at once (the first control) is marked and kept as a reclaimed one is.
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
    // SAFETY: every item of this model's table is a record whose value is a `Rec`, not freed (the grave keeps them).
    unsafe { ttab::retired_value::<Rec>(&e) }
        .freed
        .store(true, Ordering::Relaxed);
    w.grave.lock().unwrap().push(e);
}

type Tab = Table<Rec, M, R>;

fn world() -> (Arc<World>, Arc<Tab>) {
    ME.with(|m| m.set(MAIN)); // (the model's main thread owns no record of the domain)
    let w = Arc::new(World {
        domain: Domain::new(5, CFG),
        grave: Mutex::new(Vec::new()),
    });
    let tab = Arc::new(Tab::new(4, R(w.clone())));
    (w, tab)
}

/// The end of a model: the table goes (its records retired), every record is given back, and the graveyard is freed.
fn finish(w: Arc<World>, tab: Arc<Tab>) {
    ME.with(|m| m.set(WRITER));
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
        // SAFETY: each item is a record out of its table, given back once (the domain or the first control's retire), and no reader is left.
        unsafe { e.free() };
    }
}

/// The reader: pins, looks `tid` up, and if it found the record looks again at it (after a yield, so the writer can run) before it unpins.
fn reader(w: &World, tab: &Tab, tid: u64, want: u64) -> bool {
    let pin = w.domain.pin();
    let found = match tab.get(tid, &pin) {
        Some(r) => {
            assert_eq!(
                r.val.load(Ordering::Relaxed),
                want,
                "a record that was not whole"
            );
            assert!(
                !r.freed.load(Ordering::Relaxed),
                "a lookup returned a reclaimed record"
            );
            thread::yield_now();
            assert!(
                !r.freed.load(Ordering::Relaxed),
                "a record was reclaimed before the section that found it ended"
            );
            true
        }
        None => false,
    };
    drop(pin);
    found
}

/// Remove: the writer removes 65 (the first record of the bucket 1 is in) and retires it, the helper moves the epoch on twice, the writer reclaims; the
/// reader looks for 65 and then for 1, which it must always find (the walk passes through 65's record, removed or not).
fn remove_model() {
    let (w, tab) = world();
    tab.insert(1, rec(10));
    tab.insert(65, rec(650));
    let writer = {
        let (w, tab) = (w.clone(), tab.clone());
        thread::spawn(move || {
            ME.with(|m| m.set(WRITER));
            let (d, ()) = tab.remove_with(65, |_| Some(())).expect("65 is in");
            // (the remover reads the record once more, as the kernel's reap does for the stack's use)
            assert_eq!(d.value().val.load(Ordering::Relaxed), 650);
            tab.retire(d);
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
    let r = {
        let (w, tab) = (w.clone(), tab.clone());
        thread::spawn(move || {
            ME.with(|m| m.set(READER));
            reader(&w, &tab, 65, 650);
            assert!(
                reader(&w, &tab, 1, 10),
                "a record in the table was not found"
            );
        })
    };
    writer.join().unwrap();
    helper.join().unwrap();
    r.join().unwrap();
    assert_eq!(tab.count(), 1);
    finish(w, tab);
}

/// Insert: the writer puts 65 in the bucket 1 is in; the reader finds nothing or the whole record, and always finds 1.
fn insert_model() {
    let (w, tab) = world();
    tab.insert(1, rec(10));
    let writer = {
        let tab = tab.clone();
        thread::spawn(move || {
            ME.with(|m| m.set(WRITER));
            tab.insert(65, rec(650));
        })
    };
    let r = {
        let (w, tab) = (w.clone(), tab.clone());
        thread::spawn(move || {
            ME.with(|m| m.set(READER));
            reader(&w, &tab, 65, 650);
            assert!(
                reader(&w, &tab, 1, 10),
                "a record in the table was not found"
            );
        })
    };
    writer.join().unwrap();
    r.join().unwrap();
    finish(w, tab);
}

/// Two writers of one shard and one bucket: both inserts are in the table after, and a reader during them sees each whole or not at all.
fn two_writers_model() {
    let (w, tab) = world();
    let a = {
        let tab = tab.clone();
        thread::spawn(move || {
            ME.with(|m| m.set(WRITER));
            tab.insert(65, rec(650));
        })
    };
    let b = {
        let tab = tab.clone();
        thread::spawn(move || {
            ME.with(|m| m.set(WRITER2));
            tab.insert(129, rec(1290));
        })
    };
    let r = {
        let (w, tab) = (w.clone(), tab.clone());
        thread::spawn(move || {
            ME.with(|m| m.set(READER));
            reader(&w, &tab, 65, 650);
            reader(&w, &tab, 129, 1290);
        })
    };
    a.join().unwrap();
    b.join().unwrap();
    r.join().unwrap();
    ME.with(|m| m.set(MAIN));
    let pin = w.domain.pin();
    assert!(tab.get(65, &pin).is_some(), "an insert was lost");
    assert!(tab.get(129, &pin).is_some(), "an insert was lost");
    drop(pin);
    assert_eq!(tab.count(), 2);
    finish(w, tab);
}

/// A remove whose check declines leaves the record, and a remove racing an insert of a neighbour in the bucket loses neither.
fn decline_and_neighbour_model() {
    let (w, tab) = world();
    tab.insert(1, rec(10));
    tab.insert(65, rec(650));
    let remover = {
        let (w, tab) = (w.clone(), tab.clone());
        thread::spawn(move || {
            ME.with(|m| m.set(WRITER));
            assert!(
                tab.remove_with(1, |_| None::<()>).is_none(),
                "a declined remove"
            );
            let (d, ()) = tab.remove_with(65, |_| Some(())).expect("65 is in");
            tab.retire(d);
            w.domain.reclaim(|e| bury(&w, e));
        })
    };
    let inserter = {
        let tab = tab.clone();
        thread::spawn(move || {
            ME.with(|m| m.set(WRITER2));
            tab.insert(129, rec(1290));
        })
    };
    remover.join().unwrap();
    inserter.join().unwrap();
    ME.with(|m| m.set(MAIN));
    let pin = w.domain.pin();
    assert!(tab.get(1, &pin).is_some(), "a declined remove removed it");
    assert!(tab.get(65, &pin).is_none(), "the remove did not remove");
    assert!(
        tab.get(129, &pin).is_some(),
        "an insert next to a remove was lost"
    );
    drop(pin);
    assert_eq!(tab.count(), 2);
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
fn a_lookup_concurrent_with_a_remove_never_sees_a_freed_record() {
    // (T346, OD160: schedules known to show `fault-ttab-free-early`, run before the random search, which alone missed it once in a smoke. Each is a "failing seed" a
    // run that caught it printed; when a change moves the schedules and the control is not caught, take new ones from `--nocapture`.)
    #[cfg(shuttle)]
    for seed in [
        1190187181138865753u64,
        13485467545340120880,
        13604520381192270500,
        16658930652646679236,
        1741357468436207277,
        3429565422002472439,
        4821990323677462034,
        9031629048607954307,
    ] {
        shuttle::check_random_with_seed(remove_model, seed, 1);
    }
    check(remove_model);
}

#[test]
fn a_lookup_concurrent_with_an_insert_sees_nothing_or_the_whole_record() {
    check(insert_model);
}

#[test]
fn two_writers_of_one_shard_lose_no_insert() {
    check(two_writers_model);
}

#[test]
fn a_declined_remove_leaves_the_record_and_a_neighbour_insert_is_kept() {
    check(decline_and_neighbour_model);
}
