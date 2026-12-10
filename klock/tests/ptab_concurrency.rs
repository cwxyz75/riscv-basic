//! The process table under loom and shuttle (OSP5 item 3): a lookup by process id that runs with no lock, inside an epoch read section, concurrently
//! with the exit of the process it looks for (the record taken out of its shard by the owner, retired, the epoch moved on, reclaimed) never
//! holds a record that was given back; a lookup concurrent with an insert finds nothing or the whole record; and a **walk** concurrent with the exit
//! (a walker finds the owner's header with no lock and takes a share of its cell in the section, uses it and drops it, while the teardown removes the
//! process, waits for the walkers as `ptab::wait_walkers` does and vacates and re-arms the cell: PT2) never sees a vacated or re-armed cell, and the
//! teardown never vacates while a share is out. Run with
//!   RUSTFLAGS="--cfg loom"    cargo test -p klock --release --test ptab_concurrency --target-dir target/loom
//!   RUSTFLAGS="--cfg shuttle" cargo test -p klock --release --test ptab_concurrency --target-dir target/shuttle
//! and, for the negative controls (each must FAIL; `make os-models-loom`):
//!   --features fault-ptab-free-early        a removed record is given back at once, not through the epoch
//!   --features fault-ptab-publish-relaxed   an insert publishes the record with a `Relaxed` store (loom only: shuttle's memory is sequentially consistent)
//!   --features fault-ptab-vacate-no-wait    the teardown takes the cell back without waiting for the walkers
//!
//! The model's records are never really freed while the model runs: the reclaim (and, under the first control, the remove itself) marks the record's
//! header `freed` and keeps its memory in a graveyard until the threads are joined, so a reader that holds a reclaimed record sees the mark instead of
//! freed memory. Pids 1 and 65 share a shard and a bucket (4 shards: `pid & 3`; then `(pid >> 2) & 15`), so the reader of one walks through the other.
#![cfg(any(loom, shuttle))]
use kcore::sync::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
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

/// Order (ORG3): `next_at_or_after` concurrent with an insert in the middle of a bucket and a removal. Always in the table: 1, 2 and 129 (1 and 129 share
/// pid 65's bucket, 2 is in another shard). The writer puts 65 between 1 and 129 and takes 33 out (which is there at the start); the reader walks the
/// table in order from 0: the keys it meets strictly increase, it meets 1, 2 and 129, and each key it is given is the least at or above its query among
/// those always present or the one the writer is changing, never past an always-present one (the walk of an unsorted bucket answers 65 for the query 1).
#[cfg(shuttle)]
fn order_model() {
    let (w, mut tab) = world();
    assert!(tab.reserve(5).is_ok());
    for k in [1u64, 2, 33, 129] {
        tab.insert_reserved(k, head(k * 10), k);
    }
    let shared = tab.shared().clone();
    let writer = {
        let w = w.clone();
        thread::spawn(move || {
            ME.with(|m| m.set(WRITER));
            tab.insert_reserved(65, head(650), 65);
            assert_eq!(tab.remove(33), Some(33));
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
            ME.with(|m| m.set(READER));
            let pin = w.domain.pin();
            let mut p = 0u64;
            let mut seen = Vec::new();
            while let Some(h) = shared.next_at_or_after(p, &pin) {
                let key = h.val.load(Ordering::Relaxed) / 10;
                assert!(key >= p, "a key below the query");
                assert!(
                    !h.freed.load(Ordering::Relaxed),
                    "the walk returned a reclaimed record"
                );
                // (nothing always present is passed over)
                for always in [1u64, 2, 129] {
                    assert!(
                        !(always >= p && always < key),
                        "key {key} answered the query {p} but {always} is in the table throughout"
                    );
                }
                seen.push(key);
                thread::yield_now();
                p = key + 1;
            }
            drop(pin);
            for always in [1u64, 2, 129] {
                assert!(seen.contains(&always), "{always} was not met: {seen:?}");
            }
        })
    };
    let tab = writer.join().unwrap();
    helper.join().unwrap();
    r.join().unwrap();
    // (at rest: every bucket is in order, so the whole walk is the reference's keys)
    let pin = w.domain.pin();
    let mut all = Vec::new();
    let mut p = 0u64;
    while let Some(h) = tab.shared().next_at_or_after(p, &pin) {
        let key = h.val.load(Ordering::Relaxed) / 10;
        all.push(key);
        p = key + 1;
    }
    drop(pin);
    assert_eq!(all, vec![1, 2, 65, 129]);
    finish(w, tab);
}

/// The ticket's model (ORG3): random inserts and removes against a `BTreeSet` reference, a reader asking `next_at_or_after` for random queries **while they run**.
/// The writer's operations are made in advance from a seed (a fixed small generator; 10 operations on 8 pids, four of which share one bucket and two a
/// shard), and with them the reference's state after each one (`snaps`). A query that began after `a` operations had ended and ended before `b` had begun
/// can have met any state from `snaps[a]` to `snaps[b]`: its answer is a key at or above the query that is in one of them, and passes over no key that is in
/// **all** of them (the ones present throughout); and a query that overlapped no operation answers exactly the reference's next key. At rest the whole walk is
/// the reference's keys in order, so every bucket is sorted.
#[cfg(shuttle)]
fn random_model(seed: u64) {
    use std::collections::BTreeSet;
    const POOL: [u64; 8] = [1, 65, 129, 193, 2, 6, 5, 33];
    let mut x = seed
        .wrapping_mul(6364136223846793005)
        .wrapping_add(1442695040888963407);
    let mut next = move || {
        x = x
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (x >> 33) as usize
    };
    // the initial table, the operations and the states after them
    let mut cur: BTreeSet<u64> = POOL.iter().copied().filter(|_| next() % 2 == 0).collect();
    let initial = cur.clone();
    let mut ops: Vec<(bool, u64)> = Vec::new();
    let mut snaps = vec![cur.clone()];
    for _ in 0..10 {
        let k = POOL[next() % POOL.len()];
        if cur.contains(&k) {
            cur.remove(&k);
            ops.push((false, k));
        } else {
            cur.insert(k);
            ops.push((true, k));
        }
        snaps.push(cur.clone());
    }
    let queries: Vec<u64> = (0..6).map(|_| (next() % 200) as u64).collect();
    let snaps = Arc::new(snaps);
    let (w, mut tab) = world();
    assert!(tab.reserve(ops.len() + initial.len()).is_ok());
    for &k in &initial {
        tab.insert_reserved(k, head(k * 10), k);
    }
    let shared = tab.shared().clone();
    let started = Arc::new(AtomicUsize::new(0));
    let done = Arc::new(AtomicUsize::new(0));
    let writer = {
        let (w, started, done) = (w.clone(), started.clone(), done.clone());
        thread::spawn(move || {
            ME.with(|m| m.set(WRITER));
            for &(insert, k) in &ops {
                started.fetch_add(1, Ordering::SeqCst);
                if insert {
                    tab.insert_reserved(k, head(k * 10), k);
                } else {
                    assert_eq!(tab.remove(k), Some(k));
                }
                done.fetch_add(1, Ordering::SeqCst);
                thread::yield_now();
            }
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
        let (w, snaps, started, done) = (w.clone(), snaps.clone(), started.clone(), done.clone());
        thread::spawn(move || {
            ME.with(|m| m.set(READER));
            for &q in &queries {
                let a = done.load(Ordering::SeqCst);
                let pin = w.domain.pin();
                let got = shared.next_at_or_after(q, &pin).map(|h| {
                    assert!(
                        !h.freed.load(Ordering::Relaxed),
                        "the walk returned a reclaimed record"
                    );
                    h.val.load(Ordering::Relaxed) / 10
                });
                drop(pin);
                let b = started.load(Ordering::SeqCst);
                let states = &snaps[a..=b];
                let always = |k: u64| states.iter().all(|s| s.contains(&k));
                let ever = |k: u64| states.iter().any(|s| s.contains(&k));
                match got {
                    Some(k) => {
                        assert!(k >= q, "key {k} is below the query {q}");
                        assert!(ever(k), "key {k} was never in the table during the query");
                        for p in q..k {
                            assert!(
                                !always(p),
                                "key {k} answered the query {q} but {p} is in the table throughout"
                            );
                        }
                    }
                    None => {
                        for p in q..256 {
                            assert!(!always(p), "no key answered the query {q} but {p} is in");
                        }
                    }
                }
                if a == b {
                    let want = snaps[a].range(q..).next().copied();
                    assert_eq!(
                        got, want,
                        "a query beside no operation answers the reference"
                    );
                }
                thread::yield_now();
            }
        })
    };
    let tab = writer.join().unwrap();
    helper.join().unwrap();
    r.join().unwrap();
    // (at rest: every bucket is in order, so the whole walk is the reference's keys)
    let pin = w.domain.pin();
    let mut all = Vec::new();
    let mut p = 0u64;
    while let Some(h) = tab.shared().next_at_or_after(p, &pin) {
        let key = h.val.load(Ordering::Relaxed) / 10;
        all.push(key);
        p = key + 1;
    }
    drop(pin);
    assert_eq!(
        all,
        snaps.last().unwrap().iter().copied().collect::<Vec<_>>()
    );
    finish(w, tab);
}

/// The model's address-space cell: the shares walkers took (an `Arc`'s count less the owner's), and the process it is armed for (0: vacated).
struct Cell {
    shares: AtomicUsize,
    armed: AtomicU64,
}

/// The walk model's header: the owner's cell, by address (as `ProcHead`'s).
struct WHead {
    cell: usize,
}

/// The walk model's world: the domain, the graveyard, and the cell (it lives to the end of the model, so a walker that used it too late reads its
/// state, not freed memory).
struct WWorld {
    domain: Domain<M, Erased>,
    grave: Mutex<Vec<Erased>>,
    cell: Cell,
}

/// The walk model's retire: into its domain; at once, into the graveyard (the records' memory is not the point here).
struct WR(Arc<WWorld>);

impl Retire for WR {
    fn retire(&self, e: Erased) {
        assert!(self.0.domain.retire(e).is_ok(), "the bag has room");
    }
    fn free_now(&self, e: Erased) {
        self.0.grave.lock().unwrap().push(e);
    }
}

/// The teardown's wait in the model: the domain's grace period, a yield between two looks (as the kernel's `teardown_memory`).
struct Q<'a>(&'a Domain<M, Erased>);

impl ptab::Quiesce for Q<'_> {
    fn grace_begin(&mut self) -> Option<u64> {
        Some(self.0.grace_begin())
    }
    fn grace_over(&mut self, tag: Option<u64>) -> bool {
        tag.is_none_or(|t| self.0.grace_over(t))
    }
    fn pause(&mut self, _round: u64) {
        thread::yield_now();
    }
}

const OWNER: u64 = 7;
const NEXT: u64 = 99;

/// Walk concurrent with exit (PT2): the walker looks the owner up under a pin, takes a share of its cell inside the section, lets the section go, and
/// uses the cell (it must still be the owner's) across a yield before it drops the share; the teardown removes the owner (its header retired), waits
/// for the walkers (`ptab::wait_walkers`), and takes the cell back (vacated, then armed for another process), which it may do only with no share out.
fn walk_model() {
    ME.with(|m| m.set(MAIN));
    let w = Arc::new(WWorld {
        domain: Domain::new(5, CFG),
        grave: Mutex::new(Vec::new()),
        cell: Cell {
            shares: AtomicUsize::new(0),
            armed: AtomicU64::new(OWNER),
        },
    });
    let mut tab: ProcTab<WHead, u64, M, WR> = ProcTab::new(4, WR(w.clone()));
    assert!(tab.reserve(1).is_ok());
    tab.insert_reserved(
        OWNER,
        WHead {
            cell: &w.cell as *const Cell as usize,
        },
        OWNER,
    );
    let shared = tab.shared().clone();
    let teardown = {
        let w = w.clone();
        thread::spawn(move || {
            ME.with(|m| m.set(WRITER));
            assert_eq!(tab.remove(OWNER), Some(OWNER));
            let waited = ptab::wait_walkers(
                &mut Q(&w.domain),
                // (as `Arc::strong_count`: a relaxed look)
                || w.cell.shares.load(Ordering::Relaxed),
                1_000,
            );
            assert!(
                waited.is_ok(),
                "the wait for walkers did not end: {waited:?}"
            );
            // (as `Arc::get_mut` in `AsCell::vacate`: an acquiring look at the count, which must be the owner's alone)
            assert_eq!(
                w.cell.shares.load(Ordering::Acquire),
                0,
                "the teardown vacated a cell while a walker held a share of it"
            );
            w.cell.armed.store(0, Ordering::Relaxed);
            // (the pool arms it for another process)
            w.cell.armed.store(NEXT, Ordering::Relaxed);
            tab
        })
    };
    let walker = {
        let w = w.clone();
        thread::spawn(move || {
            ME.with(|m| m.set(READER));
            let pin = w.domain.pin();
            let cell = shared.head(OWNER, &pin).map(|h| {
                // SAFETY: the address is of `w.cell`, which lives as long as `w` does (to the end of the model).
                let c = unsafe { &*(h.cell as *const Cell) };
                // (as `ProcHead::aspace_arc`: the share is taken inside the section that found the header)
                c.shares.fetch_add(1, Ordering::Relaxed);
                c
            });
            drop(pin);
            if let Some(c) = cell {
                assert_eq!(
                    c.armed.load(Ordering::Relaxed),
                    OWNER,
                    "a walker used a cell that was vacated or armed for another process"
                );
                thread::yield_now();
                assert_eq!(
                    c.armed.load(Ordering::Relaxed),
                    OWNER,
                    "a cell was vacated while a walker held a share of it"
                );
                // (as an `Arc`'s drop)
                c.shares.fetch_sub(1, Ordering::Release);
            }
        })
    };
    let tab = teardown.join().unwrap();
    walker.join().unwrap();
    ME.with(|m| m.set(WRITER));
    drop(tab);
    for _ in 0..3 {
        w.domain.advance();
    }
    w.domain.reclaim(|e| w.grave.lock().unwrap().push(e));
    for e in w.grave.lock().unwrap().drain(..) {
        // SAFETY: each item is a record out of its table, given back once, and no reader is left.
        unsafe { e.free() };
    }
}

/// T346 (OD160): schedules known to show a planted fault, run before the random search so that the fault's negative control is caught on every run,
/// not on most (a random search alone missed `fault-cpu-alarm-no-retry` and `fault-takeout-no-shade` about one run in thirty). Each seed is one
/// schedule of shuttle's random scheduler: the one it prints as "failing seed" when a run catches the fault, replayed with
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
        b.preemption_bound = Some(3);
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

#[test]
fn a_lookup_concurrent_with_exit_never_returns_a_reclaimed_record() {
    explore(exit_model, &[12406734842208512206, 1355231799904232100]); // (`fault-ptab-free-early`)
}

#[test]
fn a_lookup_concurrent_with_an_insert_finds_nothing_or_the_whole_record() {
    explore(insert_model, &[]);
}

#[test]
fn a_walk_concurrent_with_exit_never_sees_a_vacated_cell() {
    explore(walk_model, &[1450805935100117384, 15372805545610067244]); // (`fault-ptab-vacate-no-wait`)
}

// (shuttle only: the walk loads every bucket head of every shard at each step, more branches than loom's bound; the control is in the shuttle target)
#[cfg(shuttle)]
#[test]
fn random_inserts_and_removes_against_a_btreeset_keep_the_walk_in_order_and_each_answer_between_its_states(
) {
    // (known schedules first, as every model: the "failing seed" a run of `fault-ptab-insert-head` printed; the control is caught at the first schedule: the model's
    // final walk, at rest, meets an unsorted bucket)
    for seed in 0..12u64 {
        shuttle::check_pct(move || random_model(seed), 300, 3);
        shuttle::check_random(move || random_model(seed), 300);
    }
}

#[cfg(shuttle)]
#[test]
fn an_ordered_walk_concurrent_with_inserts_and_exits_meets_every_record_in_order() {
    explore(order_model, &[304429398314410791, 5955917136766256963]); // (`fault-ptab-insert-head`)
}
