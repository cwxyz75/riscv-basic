//! The process table under loom and shuttle (OSP5 item 3): a lookup by process id that runs with no lock, inside an epoch read section, concurrently
//! with the exit of the process it looks for (the record taken out of its shard under the shard's lock, retired, the epoch moved on, reclaimed) never
//! holds a record that was given back; and a lookup concurrent with an insert finds nothing or the whole record. Run with
//!   RUSTFLAGS="--cfg loom"    cargo test -p klock --release --test ptab_concurrency --target-dir target/loom
//!   RUSTFLAGS="--cfg shuttle" cargo test -p klock --release --test ptab_concurrency --target-dir target/shuttle
//! and, for the negative controls (each must FAIL; `make os-models-loom`):
//!   --features fault-ptab-free-early        a removed record is given back at once, not through the epoch
//!   --features fault-ptab-publish-relaxed   an insert publishes the record with a `Relaxed` store (loom only: shuttle's memory is sequentially consistent)
//!
//! The model's records are never really freed while the model runs: the reclaim (and, under the first control, the remove itself) marks the record's
//! header `freed` and keeps its memory in a graveyard until the threads are joined, so a reader that holds a reclaimed record sees the mark instead of
//! freed memory. Pids 1 and 65 share a shard and a bucket (4 shards: `pid & 3`; then `(pid >> 2) & 15`), so the reader of one walks through the other.
#![cfg(any(loom, shuttle))]
use kcore::sync::{AtomicBool, AtomicU64, Ordering};
use klock::epoch::{Config, Domain};
use klock::ptab::{self, Erased, ProcTab, Retire};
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
const READER: usize = 3;
const MAIN: usize = 4;

/// The model's header: what a lock-free reader of the table gets.
struct Head {
    /// Written when the record is made, before it is published: a reader that sees another value saw a record that was not whole.
    val: AtomicU64,
    /// Set when the record is given back (see the module comment).
    freed: AtomicBool,
}

fn head(val: u64) -> Head {
    Head {
        val: AtomicU64::new(val),
        freed: AtomicBool::new(false),
    }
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
    // SAFETY: every item of this model's table is a record whose header is a `Head`, not freed (the grave keeps them).
    unsafe { ptab::retired_head::<Head>(&e) }
        .freed
        .store(true, Ordering::Relaxed);
    w.grave.lock().unwrap().push(e);
}

type Tab = ProcTab<Head, u64, M, R>;

fn world() -> (Arc<World>, Tab) {
    ME.with(|m| m.set(MAIN)); // (the model's main thread owns no record of the domain)
    let w = Arc::new(World {
        domain: Domain::new(5, CFG),
        grave: Mutex::new(Vec::new()),
    });
    let tab = Tab::new(4, R(w.clone()));
    (w, tab)
}

/// The end of a model: the table goes (its records retired), every record is given back, and the graveyard is freed.
fn finish(w: Arc<World>, tab: Tab) {
    ME.with(|m| m.set(WRITER));
    drop(tab);
    for _ in 0..3 {
        w.domain.advance();
    }
    w.domain.reclaim(|e| bury(&w, e));
    for e in w.grave.lock().unwrap().drain(..) {
        // SAFETY: each item is a record out of its table, given back once (the domain or the first control's remove), and no reader is left.
        unsafe { e.free() };
    }
}

/// The reader: pins, looks `pid` up, and if it found the record looks again at it (after a yield, so the writer can run) before it unpins.
fn reader(w: &World, tab: &ptab::Shared<Head, M>, pid: u64, want: u64) -> bool {
    ME.with(|m| m.set(READER));
    let pin = w.domain.pin();
    let found = match tab.head(pid, &pin) {
        Some(h) => {
            assert_eq!(
                h.val.load(Ordering::Relaxed),
                want,
                "a record that was not whole"
            );
            assert!(
                !h.freed.load(Ordering::Relaxed),
                "a lookup returned a reclaimed record"
            );
            thread::yield_now();
            assert!(
                !h.freed.load(Ordering::Relaxed),
                "a record was reclaimed before the section that found it ended"
            );
            true
        }
        None => false,
    };
    drop(pin);
    found
}

/// Exit: the writer removes 65 (the first record of the bucket 1 is in) and retires it, the helper moves the epoch on twice, the writer reclaims; the
/// reader looks for 65 and then for 1, which it must always find (the walk passes through 65's record, removed or not).
fn exit_model() {
    let (w, mut tab) = world();
    assert!(tab.reserve(2).is_ok());
    tab.insert_reserved(1, head(10), 1);
    tab.insert_reserved(65, head(650), 65);
    let shared = tab.shared().clone();
    let writer = {
        let w = w.clone();
        thread::spawn(move || {
            ME.with(|m| m.set(WRITER));
            assert_eq!(tab.remove(65), Some(65));
            w.domain.reclaim(|e| bury(&w, e));
            tab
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
        let w = w.clone();
        thread::spawn(move || {
            reader(&w, &shared, 65, 650);
            assert!(
                reader(&w, &shared, 1, 10),
                "a record in the table was not found"
            );
        })
    };
    let tab = writer.join().unwrap();
    helper.join().unwrap();
    r.join().unwrap();
    finish(w, tab);
}

/// Insert: the writer puts 65 in the bucket 1 is in; the reader finds nothing or the whole record, and always finds 1.
fn insert_model() {
    let (w, mut tab) = world();
    assert!(tab.reserve(2).is_ok());
    tab.insert_reserved(1, head(10), 1);
    let shared = tab.shared().clone();
    let writer = thread::spawn(move || {
        ME.with(|m| m.set(WRITER));
        assert_eq!(tab.insert_reserved(65, head(650), 65), None);
        tab
    });
    let r = {
        let w = w.clone();
        thread::spawn(move || {
            reader(&w, &shared, 65, 650);
            assert!(
                reader(&w, &shared, 1, 10),
                "a record in the table was not found"
            );
        })
    };
    let tab = writer.join().unwrap();
    r.join().unwrap();
    finish(w, tab);
}

fn explore(f: fn()) {
    #[cfg(loom)]
    {
        let mut b = loom::model::Builder::new();
        b.preemption_bound = Some(3);
        b.check(f);
    }
    #[cfg(shuttle)]
    {
        shuttle::check_pct(f, 5000, 3);
        shuttle::check_random(f, 5000);
    }
}

#[test]
fn a_lookup_concurrent_with_exit_never_returns_a_reclaimed_record() {
    explore(exit_model);
}

#[test]
fn a_lookup_concurrent_with_an_insert_finds_nothing_or_the_whole_record() {
    explore(insert_model);
}
