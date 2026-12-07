//! The hot calls under per-object locks (OSP4 part 3; SCHED-SMP-SPEC amendment of 2026-12-04 (b); INVARIANTS PK1): the channel calls run over a
//! `View` (the slot cells, the registry's shared part and the caller's own answer), with no registry-wide lock and no `&mut Registry`.
//!
//! **Two pairs on two harts never contend.** Two threads each write and read on a channel pair of their own through `ipc::hot`. The slot cells are
//! an instrumented store (`RecCells`) over the checker's mutexes that records which thread took each slot's lock (and the queue lock beside it); the
//! threads' sets of slots must be disjoint, and no lock common to the two (a registry-wide one) may be taken. Negative controls: the two threads
//! collect into one shared answer behind a lock (the registry's own answer, as the `&mut Kobjs` paths do), and the store takes one lock around every
//! slot (a registry lock); each must be caught.
//!
//! **A write races a peer close with no lost wake (PK1).** A waiter registers on the reader end of a channel (READABLE or PEER_CLOSED) through
//! `hot::wait_register`, a writer writes to it through `hot::channel_write` (holding its table's lock, `HT`, and no registry lock), and a closer closes
//! the last handle to the writer's end on the full path (`OBJ0`, then `HT`), which destroys it. Every interleaving ends with the waiter woken. Negative
//! controls: the waiter prepares its park word after it registered (a wake between the two is lost), and the writer decides whom to wake after its
//! section from what the lists still hold (the section has already taken the waiter off).
//!
//!   RUSTFLAGS="--cfg loom"    cargo test -p kcore --release --test hot_concurrency
//!   RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test hot_concurrency
#![cfg(any(loom, shuttle))]

use abi::signals;
use abi::Handle;
use kcore::handle::HandleTable;
use kcore::ipc::{
    channel_create, hot, port_audit, port_bind, port_create, signals_of, KObj, Kobjs, PortQ,
};
use kcore::job::Jobs;
use kcore::object::{Aux, ObjId, QCell, Shared, Slot, SlotCells};
use kcore::observe::{Answer, ObsKind, View};
use kcore::park::Park;
use kcore::sync::{AtomicU32, AtomicU64, AtomicUsize, Ordering};
use kcore::timer::TimerSet;
use std::sync::Arc;

#[cfg(loom)]
use loom::{
    sync::{Condvar, Mutex},
    thread,
};
#[cfg(shuttle)]
use shuttle::{
    sync::{Condvar, Mutex},
    thread,
};

/// Slots the instrumented store holds (made with it, so no thread grows it).
const N: usize = 8;

#[cfg(loom)]
loom::thread_local! {
    static ME: std::cell::Cell<u32> = std::cell::Cell::new(0);
}
#[cfg(shuttle)]
shuttle::thread_local! {
    static ME: std::cell::Cell<u32> = std::cell::Cell::new(0);
}

/// The bit of the thread that runs (set by each worker as it starts; the main thread is 0).
fn me() -> u32 {
    ME.with(|m| 1u32 << m.get())
}

struct Cell {
    word: AtomicU64,
    mark: AtomicU64,
    aux: Aux,
    slot: Mutex<Slot<KObj>>,
    q: Mutex<QCell<PortQ>>,
}

/// A store of `N` slots over the checker's mutexes that records, per slot, the threads that took its locks (`takers`, a bit per thread: a plain
/// atomic of the host, outside the checker's model, read after the threads are joined). With `big`, every slot lock is taken under one more lock of
/// the store's (the negative control of a registry-wide lock), whose takers are recorded too.
struct RecCells {
    cells: Vec<Cell>,
    len: AtomicUsize,
    takers: Vec<std::sync::atomic::AtomicU32>,
    big: Option<Mutex<()>>,
    big_takers: std::sync::atomic::AtomicU32,
}

impl RecCells {
    fn new(big: bool) -> RecCells {
        RecCells {
            cells: (0..N)
                .map(|_| Cell {
                    word: AtomicU64::new(kcore::object::pub_word(0, false)),
                    mark: AtomicU64::new(0),
                    aux: Aux::new(),
                    slot: Mutex::new(Slot::vacant()),
                    q: Mutex::new(QCell::default()),
                })
                .collect(),
            len: AtomicUsize::new(0),
            takers: (0..N)
                .map(|_| std::sync::atomic::AtomicU32::new(0))
                .collect(),
            big: big.then(|| Mutex::new(())),
            big_takers: std::sync::atomic::AtomicU32::new(0),
        }
    }

    fn note(&self, i: u32) {
        if let Some(t) = self.takers.get(i as usize) {
            t.fetch_or(me(), std::sync::atomic::Ordering::Relaxed);
        }
    }

    fn forget_setup(&self) {
        for t in &self.takers {
            t.store(0, std::sync::atomic::Ordering::Relaxed);
        }
        self.big_takers
            .store(0, std::sync::atomic::Ordering::Relaxed);
    }

    fn takers(&self, i: u32) -> u32 {
        self.takers[i as usize].load(std::sync::atomic::Ordering::Relaxed)
    }

    /// `f` under the registry-wide lock of the negative control (if this store has one).
    fn around<R>(&self, f: impl FnOnce() -> R) -> R {
        match &self.big {
            Some(b) => {
                self.big_takers
                    .fetch_or(me(), std::sync::atomic::Ordering::Relaxed);
                let _g = b.lock().unwrap();
                f()
            }
            None => f(),
        }
    }
}

impl SlotCells<KObj> for RecCells {
    fn len(&self) -> usize {
        self.len.load(Ordering::SeqCst)
    }
    fn take_free(&self) -> Option<u32> {
        let i = self.len.fetch_add(1, Ordering::SeqCst);
        assert!(i < N, "the model's store holds {N} slots");
        Some(i as u32)
    }
    // (the model never needs a slot again: a freed one is left unused)
    fn give_free(&self, _i: u32) {}
    fn retire_free(&self, _i: u32) {}
    fn chunks(&self) -> usize {
        self.len()
    }
    fn published(&self, i: u32) -> Option<u64> {
        kcore::object::pub_gen(self.cells.get(i as usize)?.word.load(Ordering::Acquire))
    }
    fn publish(&self, i: u32, gen: u64, live: bool) {
        if let Some(c) = self.cells.get(i as usize) {
            c.word
                .store(kcore::object::pub_word(gen, live), Ordering::Release);
        }
    }
    fn mark(&self, i: u32) -> u64 {
        self.cells
            .get(i as usize)
            .map_or(0, |c| c.mark.load(Ordering::Acquire))
    }
    fn swap_mark(&self, i: u32, m: u64) -> u64 {
        self.cells
            .get(i as usize)
            .map_or(0, |c| c.mark.swap(m, Ordering::AcqRel))
    }
    fn cas_mark(&self, i: u32, cur: u64, new: u64) -> bool {
        self.cells.get(i as usize).is_some_and(|c| {
            c.mark
                .compare_exchange(cur, new, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
        })
    }
    fn aux(&self, i: u32, f: &mut dyn FnMut(&Aux)) {
        if let Some(c) = self.cells.get(i as usize) {
            f(&c.aux);
        }
    }
    fn with(&self, i: u32, f: &mut dyn FnMut(&mut Slot<KObj>)) {
        let Some(c) = self.cells.get(i as usize) else {
            return;
        };
        self.note(i);
        self.around(|| f(&mut c.slot.lock().unwrap()));
    }
    fn with2(&self, lo: u32, hi: u32, f: &mut dyn FnMut(&mut Slot<KObj>, &mut Slot<KObj>)) {
        assert!(lo < hi, "two slots are taken in ascending order");
        let (Some(a), Some(b)) = (self.cells.get(lo as usize), self.cells.get(hi as usize)) else {
            return;
        };
        self.note(lo);
        self.note(hi);
        self.around(|| {
            let mut ga = a.slot.lock().unwrap();
            let mut gb = b.slot.lock().unwrap();
            f(&mut ga, &mut gb)
        });
    }
    fn with_qcell(&self, i: u32, f: &mut dyn FnMut(&mut QCell<PortQ>)) {
        let Some(c) = self.cells.get(i as usize) else {
            return;
        };
        self.note(i);
        // (the second lock is taken under a slot's: not wrapped again)
        f(&mut c.q.lock().unwrap());
    }
}

// --- two pairs on two harts ---

#[derive(Clone, Copy, PartialEq, Debug)]
enum Pairs {
    Right,
    /// Negative control: the two threads collect into one answer, behind a lock (the registry's own answer, as its `&mut` paths do).
    SharedAnswer,
    /// Negative control: the store takes one lock around every slot's (a registry lock).
    OneLock,
}

/// The slot index of an object (its id's first word).
fn slot_of(id: ObjId) -> u32 {
    id.to_words()[0] as u32
}

/// One thread's write and read on its own pair: written on `w`, read on `r`, its two ends.
fn pair_worker(
    i: u32,
    cells: Arc<RecCells>,
    shared: Arc<Shared<KObj>>,
    common: Arc<Mutex<Answer>>,
    v: Pairs,
    (mut table, w, r): (HandleTable, Handle, Handle),
) {
    ME.with(|m| m.set(i));
    let timers = TimerSet::new();
    let mut jobs = Jobs::new();
    let mut own = Answer::new();
    own.fit(&shared).unwrap();
    let run = |ans: &mut Answer, table: &mut HandleTable, jobs: &mut Jobs| {
        let mut view = View::new(&shared, &timers, ans);
        hot::channel_write(&mut view, table, w, b"hi".to_vec(), &[], jobs, None).unwrap();
        let got = hot::channel_read(
            &mut view,
            table,
            r,
            None,
            (64, 4),
            jobs,
            (|_: &[u8]| Ok(()), |_: &[Handle]| Ok(())),
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(got.data, b"hi");
    };
    if v == Pairs::SharedAnswer {
        // (the shared answer's lock is a registry-wide one: recorded as the store's would be)
        cells
            .big_takers
            .fetch_or(me(), std::sync::atomic::Ordering::Relaxed);
        let mut g = common.lock().unwrap();
        run(&mut g, &mut table, &mut jobs);
    } else {
        run(&mut own, &mut table, &mut jobs);
    }
}

fn pairs_model(v: Pairs) {
    let cells = Arc::new(RecCells::new(v == Pairs::OneLock));
    let mut reg = Kobjs::with_cells(cells.clone());
    reg.obs_enable().unwrap();
    let mut ends = Vec::new();
    for _ in 0..2 {
        let mut t = HandleTable::new(8);
        let (a, b) = channel_create(&mut reg, &mut t).unwrap();
        let ids = [t.get(a).unwrap().obj, t.get(b).unwrap().obj];
        ends.push((t, a, b, ids));
    }
    cells.forget_setup();
    let shared = reg.shared().clone();
    let common = Arc::new(Mutex::new(Answer::new()));
    common.lock().unwrap().fit(&shared).unwrap();
    let mut ts = Vec::new();
    let mut slots = Vec::new();
    for (i, (t, a, b, ids)) in ends.into_iter().enumerate() {
        slots.push(ids);
        let (cells, shared, common) = (cells.clone(), shared.clone(), common.clone());
        ts.push(thread::spawn(move || {
            pair_worker(i as u32 + 1, cells, shared, common, v, (t, a, b))
        }));
    }
    for t in ts {
        t.join().unwrap();
    }
    for (i, ids) in slots.iter().enumerate() {
        let mine = 1u32 << (i + 1);
        for &id in ids {
            let s = slot_of(id);
            let t = cells.takers(s);
            assert!(
                t & !mine == 0,
                "the two pairs contend: slot {s} of pair {i} was locked by threads {t:#b}"
            );
        }
    }
    let big = cells.big_takers.load(std::sync::atomic::Ordering::Relaxed);
    assert!(
        big == 0,
        "the two pairs contend on a registry-wide lock (taken by threads {big:#b})"
    );
    drop(reg);
}

// --- a write races a peer close ---

#[derive(Clone, Copy, PartialEq, Debug)]
enum Race {
    Right,
    /// Negative control: the waiter prepares its park word after it registered (and the registration is a section of its own after the look).
    PrepareAfterTheRegistration,
    /// Negative control: the writer decides whom to wake after its section, from what the lists hold then.
    WakeFromTheListsAfterTheSection,
}

const RUNNING: u32 = 0;
const BLOCKED: u32 = 1;
const RUNNABLE: u32 = 2;
/// The threads that change things (the writer and the closer).
const CHANGERS: u32 = 2;
/// The waiter's thread id and the mask it waits for.
const WAITER: u64 = 1;
const MASK: u32 = signals::READABLE | signals::PEER_CLOSED;

struct World {
    shared: Arc<Shared<KObj>>,
    /// `OBJ0`: the registry, for the full path (the closer's destroy).
    reg: Mutex<Kobjs>,
    /// The writer's table (`HT`), which holds the last handle to the writer's end.
    wtable: Mutex<HandleTable>,
    w: Handle,
    /// The waiter's table (its own) and its handle to the reader end.
    rtable: HandleTable,
    r: Handle,
    rec: u32,
    park: Park,
    state: AtomicU32,
    rq: Mutex<()>,
    switched: Condvar,
    done: AtomicU32,
    v: Race,
}

/// Steps c and d for the threads an answer named, after the section's locks were let go.
fn wake(w: &World, ids: &[u64]) {
    for &tid in ids {
        if tid == WAITER && w.park.notify() {
            let _g = w.rq.lock().unwrap();
            if w.state.load(Ordering::SeqCst) == BLOCKED {
                w.state.store(RUNNABLE, Ordering::SeqCst);
                w.switched.notify_all();
            }
        }
    }
}

/// The wakes of a hot call's answer: the threads it names, and those it owed (`Shared::take_owed`).
fn act(w: &World, ans: &Answer) {
    let mut ids: Vec<u64> = ans.threads().iter().copied().collect();
    if ans.owed() {
        w.shared.take_owed(&mut |t| ids.push(t));
    }
    wake(w, &ids);
}

fn finished(w: &World) {
    let _g = w.rq.lock().unwrap();
    w.done.fetch_add(1, Ordering::SeqCst);
    w.switched.notify_all();
}

fn waiter(w: Arc<World>) {
    let timers = TimerSet::new();
    loop {
        let mut ans = Answer::new();
        ans.fit(&w.shared).unwrap();
        // prepare, then look and register in one take of the reader end's lock (PK1 per object)
        if w.v != Race::PrepareAfterTheRegistration {
            w.park.prepare();
        }
        let registered = {
            let mut view = View::new(&w.shared, &timers, &mut ans);
            hot::wait_register(&mut view, &w.rtable, w.r, w.rec, ObsKind::Mask(MASK)).unwrap()
        };
        if w.v == Race::PrepareAfterTheRegistration {
            thread::yield_now();
            w.park.prepare();
        }
        if !registered {
            // the predicate holds (or the end went): the wait ends
            w.park.cancel();
            return;
        }
        // (the locks are let go: the thread goes to sleep) steps 6 to 8
        let blocked = {
            let _g = w.rq.lock().unwrap();
            if w.park.take_notified() {
                false
            } else {
                w.state.store(BLOCKED, Ordering::SeqCst);
                true
            }
        };
        if blocked {
            let mut g = w.rq.lock().unwrap();
            while w.state.load(Ordering::SeqCst) == BLOCKED {
                assert!(
                    w.done.load(Ordering::SeqCst) < CHANGERS,
                    "PK1: a wake after the registration was lost"
                );
                g = w.switched.wait(g).unwrap();
            }
            w.state.store(RUNNING, Ordering::SeqCst);
        }
        // woken (or for nothing): leave the list if still on it, and look again
        w.park.cancel();
        let mut view = View::new(&w.shared, &timers, &mut ans);
        view.forget(w.rec);
    }
}

fn writer(w: Arc<World>) {
    let timers = TimerSet::new();
    let mut jobs = Jobs::new();
    let mut ans = Answer::new();
    ans.fit(&w.shared).unwrap();
    {
        // (the writer's table, `HT`, and no registry lock)
        let mut t = w.wtable.lock().unwrap();
        let mut view = View::new(&w.shared, &timers, &mut ans);
        // (refused once the closer has gone first: the handle or the peer is gone)
        let _ = hot::channel_write(&mut view, &mut t, w.w, b"x".to_vec(), &[], &mut jobs, None);
    }
    if w.v == Race::WakeFromTheListsAfterTheSection {
        // the answer is dropped; whom to wake is decided from the lists after the section, which took the waiter off
        let still = w.shared.recs().get(w.rec).and_then(|r| r.on).is_some();
        if still {
            wake(&w, &[WAITER]);
        }
    } else {
        act(&w, &ans);
    }
    finished(&w);
}

fn closer(w: Arc<World>) {
    let n = {
        // the full path: `OBJ0`, then the writer's table (`HT`)
        let mut reg = w.reg.lock().unwrap();
        let mut t = w.wtable.lock().unwrap();
        t.close(&mut *reg, w.w).unwrap();
        reg.take_notify()
    };
    let ids: Vec<u64> = n.threads.iter().copied().collect();
    wake(&w, &ids);
    w.reg.lock().unwrap().recycle_notify(n);
    finished(&w);
}

fn race_model(v: Race) {
    let mut reg = Kobjs::new();
    reg.obs_enable().unwrap();
    let mut wtable = HandleTable::new(8);
    let (hw, hr) = channel_create(&mut reg, &mut wtable).unwrap();
    // (the reader end's handle moves to the waiter's table)
    let mut rtable = HandleTable::new(8);
    let e = wtable.remove_for_transfer(&mut reg, hr).unwrap();
    let r = rtable.insert(&mut reg, e.obj, e.rights).unwrap();
    reg.obs_admit(WAITER).unwrap();
    let rec = reg.obs_rec_of(WAITER).unwrap();
    let shared = reg.shared().clone();
    let w = Arc::new(World {
        shared,
        reg: Mutex::new(reg),
        wtable: Mutex::new(wtable),
        w: hw,
        rtable,
        r,
        rec,
        park: Park::new(),
        state: AtomicU32::new(RUNNING),
        rq: Mutex::new(()),
        switched: Condvar::new(),
        done: AtomicU32::new(0),
        v,
    });
    let ts = [
        {
            let w = w.clone();
            thread::spawn(move || waiter(w))
        },
        {
            let w = w.clone();
            thread::spawn(move || writer(w))
        },
        {
            let w = w.clone();
            thread::spawn(move || closer(w))
        },
    ];
    for t in ts {
        t.join().unwrap();
    }
    assert_eq!(
        w.state.load(Ordering::SeqCst),
        RUNNING,
        "PK1: the waiter was left blocked"
    );
    let reg = w.reg.lock().unwrap();
    reg.obs_audit().unwrap();
    assert_eq!(reg.obs_len(), 0, "the wait ended and left its list");
}

// --- a write races a bind ---

/// The binder's key for its binding of the reader end.
const BIND_KEY: u64 = 7;

/// A binder binds the reader end of a channel to a port on the full path (`OBJ0`: `port_bind`), while a writer writes to the other end through
/// `hot::channel_write` (its table's lock and no registry lock). Whatever the order, the binding ends ready and the port readable: a write before the
/// bind's take shows in the word the binding is told, one after it finds the binding in the end's list. (Red epic gate 47913109180: the bind looked
/// at the word and joined the list in two takes, a write between them was lost, and `netd` never saw a request.) Negative control: the feature
/// `fault-bind-told-apart`, the two takes of before.
fn bind_model() {
    let mut reg = Kobjs::new();
    reg.obs_enable().unwrap();
    let mut wtable = HandleTable::new(8);
    let (hw, hr) = channel_create(&mut reg, &mut wtable).unwrap();
    let mut btable = HandleTable::new(8);
    let e = wtable.remove_for_transfer(&mut reg, hr).unwrap();
    let r = btable.insert(&mut reg, e.obj, e.rights).unwrap();
    let port = port_create(&mut reg, &mut btable).unwrap();
    let shared = reg.shared().clone();
    let reg = Arc::new(Mutex::new(reg));
    let binder = {
        let reg = reg.clone();
        thread::spawn(move || {
            let mut g = reg.lock().unwrap();
            port_bind(
                &mut g,
                &btable,
                port,
                r,
                u64::from(signals::READABLE),
                BIND_KEY,
            )
            .unwrap();
            let n = g.take_notify();
            g.recycle_notify(n);
            btable
        })
    };
    let writer = thread::spawn(move || {
        let timers = TimerSet::new();
        let mut jobs = Jobs::new();
        let mut ans = Answer::new();
        ans.fit(&shared).unwrap();
        let mut view = View::new(&shared, &timers, &mut ans);
        hot::channel_write(
            &mut view,
            &mut wtable,
            hw,
            b"x".to_vec(),
            &[],
            &mut jobs,
            None,
        )
        .unwrap();
        wtable
    });
    let btable = binder.join().unwrap();
    let _wtable = writer.join().unwrap();
    let g = reg.lock().unwrap();
    let po = btable.get(port).unwrap().obj;
    port_audit(&g, po).unwrap_or_else(|e| panic!("a lost bind: {e}"));
    assert!(
        signals_of(&g, &btable, port).unwrap() & signals::READABLE != 0,
        "a lost bind: a message is queued at the bound end and its port is not readable"
    );
}

// --- the checkers ---

fn explore(f: impl Fn() + Send + Sync + 'static) {
    #[cfg(loom)]
    {
        let mut b = loom::model::Builder::new();
        b.preemption_bound = Some(2);
        b.check(f);
    }
    #[cfg(shuttle)]
    shuttle::check_random(f, 3000);
}

/// The variant is caught for the reason claimed: the panic's message has `why` in it.
fn is_caught(f: impl Fn() + Send + Sync + 'static, why: &str) -> bool {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || explore(f))) {
        Ok(()) => false,
        Err(payload) => {
            let msg = payload
                .downcast_ref::<String>()
                .cloned()
                .or_else(|| payload.downcast_ref::<&str>().map(|s| s.to_string()))
                .unwrap_or_default();
            msg.contains(why)
        }
    }
}

#[test]
fn two_pairs_on_two_harts_never_contend() {
    explore(|| pairs_model(Pairs::Right));
}

#[test]
fn a_shared_answer_is_caught() {
    assert!(is_caught(|| pairs_model(Pairs::SharedAnswer), "contend"));
}

#[test]
fn a_registry_wide_lock_is_caught() {
    assert!(is_caught(|| pairs_model(Pairs::OneLock), "contend"));
}

#[test]
fn a_write_races_a_peer_close_with_no_lost_wake() {
    explore(|| race_model(Race::Right));
}

#[test]
fn preparing_after_the_registration_is_caught() {
    assert!(is_caught(
        || race_model(Race::PrepareAfterTheRegistration),
        "PK1"
    ));
}

#[test]
fn waking_from_the_lists_after_the_section_is_caught() {
    assert!(is_caught(
        || race_model(Race::WakeFromTheListsAfterTheSection),
        "PK1"
    ));
}

#[test]
fn a_write_races_a_bind_with_no_lost_readiness() {
    explore(bind_model);
}
