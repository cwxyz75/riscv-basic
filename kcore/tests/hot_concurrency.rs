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
//! **A waiter that reads itself unlisted has its word (OLF5).** A waiter registered on an event looks at its record with no lock
//! (`View::still_registered`, or `View::forget`) while a signaller sets the bit and clears it through `hot::object_signal`. A waiter that finds itself
//! off the list, with or without the object's lock, then takes the matched word with none, and must get it. Under loom this checks the ordering (the
//! unlink's release store, the look's acquire fence): negative controls `fault-latch-on-relaxed` and `fault-latch-no-fence`. Loom only: the question
//! is one of orderings, and shuttle is sequentially consistent.
//!
//!   RUSTFLAGS="--cfg loom"    cargo test -p kcore --release --test hot_concurrency
//!   RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test hot_concurrency
#![cfg(any(loom, shuttle))]

use abi::rights::Rights;
use abi::signals;
use abi::status::Status;
use abi::Handle;
use abi::{port_flags, port_packet};
use kcore::handle::HandleTable;
use kcore::ipc::{
    audit_bound_index, channel_create, channel_read, channel_write, hot, port_audit,
    port_bind_flags_in, port_bind_in, port_create, port_poll_many, port_poll_many_in, port_queue,
    port_rearm_in, port_unbind, signals_of, HotError, KObj, Kobjs, PortItem, PortQ,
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
        hot::channel_write(&mut view, table, w, b"hi".to_vec(), &[], jobs).unwrap();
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

/// A channel whose ends have had a message each by the full path, and read back: an end's maps hold no block until its first message (KLIM15), and the first hot
/// write answers `Full(QueueRoom)`, which these models are not about.
fn floored_pair(reg: &mut kcore::ipc::KOwned, t: &mut HandleTable) -> (abi::Handle, abi::Handle) {
    let (a, b) = channel_create(&mut reg.cx(), t).unwrap();
    for (from, to) in [(a, b), (b, a)] {
        channel_write(&mut reg.cx(), t, from, &[0], &[]).unwrap();
        channel_read(&mut reg.cx(), t, to, 8, 0).unwrap();
    }
    (a, b)
}

fn pairs_model(v: Pairs) {
    let cells = Arc::new(RecCells::new(v == Pairs::OneLock));
    let mut reg = kcore::ipc::KOwned::with(kcore::object::Registry::with_cells(cells.clone()));
    let mut ends = Vec::new();
    for _ in 0..2 {
        let mut t = HandleTable::new(8);
        let (a, b) = floored_pair(&mut reg, &mut t);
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
    reg: Mutex<kcore::ipc::KOwned>,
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

/// (`jobs` is made by the caller, before the thread starts: since KLIM1 a directory of job slots costs the checker dozens of scheduling points to make, and made here
/// they came before the write, so the closer almost always won the race and the write was refused, the controls' fault never reached.)
fn writer(w: Arc<World>, mut jobs: Jobs) {
    let timers = TimerSet::new();
    let mut ans = Answer::new();
    ans.fit(&w.shared).unwrap();
    {
        // (the writer's table, `HT`, and no registry lock)
        let mut t = w.wtable.lock().unwrap();
        let mut view = View::new(&w.shared, &timers, &mut ans);
        // (refused once the closer has gone first: the handle or the peer is gone)
        let _ = hot::channel_write(&mut view, &mut t, w.w, b"x".to_vec(), &[], &mut jobs);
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
        t.close(&mut reg.cx(), w.w).unwrap();
        reg.cx().take_notify()
    };
    let ids: Vec<u64> = n.threads.iter().copied().collect();
    wake(&w, &ids);
    w.reg.lock().unwrap().cx().recycle_notify(n);
    finished(&w);
}

fn race_model(v: Race) {
    let mut reg = kcore::ipc::KOwned::new();
    reg.cx().obs_enable().unwrap();
    let mut wtable = HandleTable::new(8);
    let (hw, hr) = floored_pair(&mut reg, &mut wtable);
    // (the reader end's handle moves to the waiter's table)
    let mut rtable = HandleTable::new(8);
    let e = wtable.remove_for_transfer(&mut reg, hr).unwrap();
    let r = rtable.insert(&mut reg, e.obj, e.rights).unwrap();
    reg.cx().obs_admit(WAITER).unwrap();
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
    let jobs = Jobs::new();
    let ts = [
        {
            let w = w.clone();
            thread::spawn(move || waiter(w))
        },
        {
            let w = w.clone();
            thread::spawn(move || writer(w, jobs))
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

// --- bindings told under the object's lock (red epic gate 47913109180 and its review) ---

/// The binder's key for its binding of the reader end.
const BIND_KEY: u64 = 7;
/// The key of the user packet `unbind_model` queues.
const PACKET_KEY: u64 = 99;

/// The world of the binding models: the registry (`OBJ0`, the full path), and three tables of their own, so that no table lock orders the threads (in
/// the kernel each is a thread's `HT` of a process of its own): the binder's (the reader end `r` and the port), the writer's (the other end `w`) and
/// the queuer's (a second handle to the port).
struct Bw {
    reg: Arc<Mutex<kcore::ipc::KOwned>>,
    shared: Arc<Shared<KObj>>,
    btable: HandleTable,
    r: Handle,
    port: Handle,
    wtable: HandleTable,
    w: Handle,
    qtable: HandleTable,
    qport: Handle,
}

fn bind_world() -> Bw {
    let mut reg = kcore::ipc::KOwned::new();
    reg.cx().obs_enable().unwrap();
    let mut wtable = HandleTable::new(8);
    let (w, hr) = floored_pair(&mut reg, &mut wtable);
    let mut btable = HandleTable::new(8);
    let e = wtable.remove_for_transfer(&mut reg, hr).unwrap();
    let r = btable.insert(&mut reg, e.obj, e.rights).unwrap();
    let port = port_create(&mut reg.cx(), &mut btable).unwrap();
    let d = btable.duplicate(&mut reg.cx(), port, Rights::SAME).unwrap();
    let mut qtable = HandleTable::new(8);
    let e = btable.remove_for_transfer(&mut reg, d).unwrap();
    let qport = qtable.insert(&mut reg, e.obj, e.rights).unwrap();
    let shared = reg.shared().clone();
    Bw {
        reg: Arc::new(Mutex::new(reg)),
        shared,
        btable,
        r,
        port,
        wtable,
        w,
        qtable,
        qport,
    }
}

/// `f` over a view of the caller's own (a hot call: no registry lock).
fn hot_run<R>(shared: &Shared<KObj>, f: impl FnOnce(&mut View<'_, KObj>, &mut Jobs) -> R) -> R {
    let timers = TimerSet::new();
    let mut jobs = Jobs::new();
    let mut ans = Answer::new();
    ans.fit(shared).unwrap();
    let mut view = View::new(shared, &timers, &mut ans);
    f(&mut view, &mut jobs)
}

/// `hot_run` with the caller's own ledger (a model whose ends are in a job, that the test then reads).
fn hot_run_with<R>(
    shared: &Shared<KObj>,
    mut jobs: Jobs,
    f: impl FnOnce(&mut View<'_, KObj>, &mut Jobs) -> R,
) -> R {
    let timers = TimerSet::new();
    let mut ans = Answer::new();
    ans.fit(shared).unwrap();
    let mut view = View::new(shared, &timers, &mut ans);
    f(&mut view, &mut jobs)
}

/// `f` on the full path (`OBJ0`), its answer taken as the kernel takes it at the end of the section.
fn full_run<R>(reg: &Mutex<kcore::ipc::KOwned>, f: impl FnOnce(&mut Kobjs) -> R) -> R {
    let mut g = reg.lock().unwrap();
    let out = f(&mut g.cx());
    let n = g.cx().take_notify();
    g.cx().recycle_notify(n);
    out
}

/// A hot write of one byte on `w`.
fn hot_write(shared: &Shared<KObj>, wtable: &mut HandleTable, w: Handle) {
    hot_run(shared, |v, jobs| {
        hot::channel_write(v, wtable, w, b"x".to_vec(), &[], jobs).unwrap()
    });
}

/// The end of every binding model: the port's audit (P1: a binding is listed exactly when it is ready, a packet is listed) and the port readable.
fn port_holds(reg: &Mutex<kcore::ipc::KOwned>, table: &HandleTable, port: Handle, what: &str) {
    let g = reg.lock().unwrap();
    let po = table.get(port).unwrap().obj;
    port_audit(&g, po).unwrap_or_else(|e| panic!("{what}: {e}"));
    audit_bound_index(&g).unwrap_or_else(|e| panic!("{what}: {e}"));
    assert!(
        signals_of(&g, table, port).unwrap() & signals::READABLE != 0,
        "{what}: the port is not readable"
    );
}

/// The two threads of a model, joined.
fn both<A: Send + 'static, B: Send + 'static>(
    a: impl FnOnce() -> A + Send + 'static,
    b: impl FnOnce() -> B + Send + 'static,
) -> (A, B) {
    let ta = thread::spawn(a);
    let tb = thread::spawn(b);
    (ta.join().unwrap(), tb.join().unwrap())
}

/// A binder binds the reader end to the port on the full path (`port_bind`, with `flags`: level, ONESHOT or EDGE) while a writer writes to the other
/// end through `hot::channel_write` (no registry lock). Whatever the order, the binding ends ready and the port readable: a write before the bind's take
/// shows in the word the binding is told (asserted: an EDGE binding reports it), one after it finds the binding in the end's list. (Red epic gate
/// 47913109180: the bind looked at the word and joined the list in two takes, a write between them was lost, and `netd` never saw a request.) Negative
/// control: `fault-bind-told-apart`, the two takes of before.
fn bind_model(flags: u64) {
    let Bw {
        reg,
        shared,
        btable,
        r,
        port,
        mut wtable,
        w,
        ..
    } = bind_world();
    let reg2 = reg.clone();
    let (btable, _) = both(
        move || {
            full_run(&reg2, |g| {
                port_bind_flags_in(
                    g,
                    &btable,
                    port,
                    r,
                    u64::from(signals::READABLE),
                    BIND_KEY,
                    flags,
                    &mut Jobs::new(),
                )
                .unwrap()
            });
            btable
        },
        move || hot_write(&shared, &mut wtable, w),
    );
    port_holds(&reg, &btable, port, "a lost bind");
}

/// A binder binds the reader end for PEER_CLOSED while the writer's end is closed on the hot path (`hot::close`: the end destroyed with no `OBJ0`, its
/// peer settled). The binding ends ready: the close is in the word told, or finds the binding in the list.
fn peer_close_model() {
    let Bw {
        reg,
        shared,
        btable,
        r,
        port,
        mut wtable,
        w,
        ..
    } = bind_world();
    let reg2 = reg.clone();
    let (btable, destroyed) = both(
        move || {
            full_run(&reg2, |g| {
                port_bind_in(
                    g,
                    &btable,
                    port,
                    r,
                    u64::from(signals::PEER_CLOSED),
                    BIND_KEY,
                    &mut Jobs::new(),
                )
                .unwrap()
            });
            btable
        },
        move || {
            hot_run(&shared, |v, _| {
                let mut c = hot::Closed::default();
                hot::close(v, &mut wtable, w, &mut c).unwrap();
                c.destroyed()
            })
        },
    );
    assert!(destroyed, "the model's close is the hot one");
    port_holds(&reg, &btable, port, "a lost bind");
}

/// Which binding a rearm model starts from.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Rearm {
    /// A one-shot binding that was delivered (disarmed), its end empty again: the server's loop.
    Disarmed,
    /// A level binding that is armed and not ready: a rearm is harmless on it, and must stay so.
    Armed,
}

/// `port_rearm` on the full path races a hot write to the bound end. Whatever the order, the binding ends armed, ready and listed: the write is in the
/// word the rearm tells, or comes after the arming and lists the binding. (The review of the fix: a rearm armed in one take, looked at the word with no
/// lock and told the binding in a third, so a write between them listed the binding and the rearm unlisted it again.) Negative control:
/// `fault-rearm-told-apart`, the three takes of before.
fn rearm_model(from: Rearm) {
    let Bw {
        reg,
        shared,
        btable,
        r,
        port,
        mut wtable,
        w,
        ..
    } = bind_world();
    let mut btable = btable;
    {
        let mut g = reg.lock().unwrap();
        let flags = if from == Rearm::Disarmed {
            port_flags::ONESHOT
        } else {
            0
        };
        port_bind_flags_in(
            &mut g.cx(),
            &btable,
            port,
            r,
            u64::from(signals::READABLE),
            BIND_KEY,
            flags,
            &mut Jobs::new(),
        )
        .unwrap();
        if from == Rearm::Disarmed {
            // (delivered: written, reported (which disarms it) and read, so its end is empty and it is not armed)
            channel_write(&mut g.cx(), &mut wtable, w, b"y", &[]).unwrap();
            assert_eq!(
                port_poll_many(&mut g.cx(), &btable, port, 4).unwrap().len(),
                1
            );
            channel_read(&mut g.cx(), &mut btable, r, 64, 0).unwrap();
        }
        let n = g.cx().take_notify();
        g.cx().recycle_notify(n);
    }
    let reg2 = reg.clone();
    let (btable, _) = both(
        move || {
            full_run(&reg2, |g| {
                port_rearm_in(g, &btable, port, BIND_KEY, &mut Jobs::new()).unwrap()
            });
            btable
        },
        move || hot_write(&shared, &mut wtable, w),
    );
    port_holds(&reg, &btable, port, "a lost rearm");
}

/// `port_unbind` on the full path races a hot `port_queue` on the same port followed by a hot write to the end that was bound (whose cascade tells the
/// slots its list names). The queued packet is never lost: the unbind leaves the end's list before it frees the slot, so no cascade tells a slot that
/// the packet took, and `note` leaves alone a slot that holds no binding. (The review of the fix: the slot freed first, the packet queued in it, and the
/// write's cascade unlisted the packet: dropped, and still charged.) Negative control: `fault-unbind-frees-first` (and `note`'s guard off).
fn unbind_model() {
    let Bw {
        reg,
        shared,
        btable,
        r,
        port,
        mut wtable,
        w,
        qtable,
        qport,
    } = bind_world();
    {
        let mut g = reg.lock().unwrap();
        // (room in the port's slab for a hot packet whichever the order: two slots made and freed again, behind the binding's)
        for k in 0..2 {
            port_queue(
                &mut g.cx(),
                &qtable,
                qport,
                k,
                [0; port_packet::PAYLOAD_BYTES],
            )
            .unwrap();
        }
        port_bind_in(
            &mut g.cx(),
            &btable,
            port,
            r,
            u64::from(signals::READABLE),
            BIND_KEY,
            &mut Jobs::new(),
        )
        .unwrap();
        let got =
            port_poll_many_in(&mut g.cx(), &qtable, qport, &mut Jobs::new(), 4, true).unwrap();
        assert_eq!(got.len(), 2, "the two packets taken");
        let n = g.cx().take_notify();
        g.cx().recycle_notify(n);
    }
    let reg2 = reg.clone();
    let (btable, _) = both(
        move || {
            full_run(&reg2, |g| port_unbind(g, &btable, port, BIND_KEY).unwrap());
            btable
        },
        move || {
            hot_run(&shared, |v, jobs| {
                hot::port_queue(
                    v,
                    &qtable,
                    qport,
                    PACKET_KEY,
                    [1; port_packet::PAYLOAD_BYTES],
                    jobs,
                )
                .unwrap()
            });
            hot_write(&shared, &mut wtable, w);
        },
    );
    port_holds(&reg, &btable, port, "a lost packet");
}

// --- a call's reply, its timeout and its kill (CALL2) ---

/// The thread of the call in the reply models.
const CALLER_TID: u64 = 7;

/// Outcomes seen across the runs of `reply_race_model` (host atomics: outside the checker's model): replies delivered and replies answered CALLER_GONE.
static REPLY_DELIVERED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static REPLY_GONE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// CALL2: a server's reply to a call (`hot::channel_reply`, carrying a handle), the caller's timeout and its kill (each `call_end` on the caller's end, with no
/// registry lock) race. Whatever the order, the call has exactly one outcome: the reply was **delivered** (staged in the call's record in the take that woke
/// the caller, which the call's end then freed with its handle) or answered **CALLER_GONE** (the call had ended: nothing staged, the handle closed);
/// never both, never neither. After the three: the record is gone, the job's IPC bytes are as before the call, no wait is registered, and the handle left the server's
/// table.
fn reply_race_model(interrupt: bool) {
    // (the ends are made in a job of their own, and every take is given its ledger: since IPK4 what a reply charged lives only there, the job's IPC bytes, and
    // the registry's meter that used to show a leak is gone)
    let jobs = Jobs::new();
    let job = jobs
        .clone()
        .create(
            kcore::job::JobId::ROOT,
            kcore::job::Limits {
                ..kcore::job::Limits::UNLIMITED
            },
        )
        .unwrap();
    let used = {
        let jobs = jobs.clone();
        move || jobs.usage(job).unwrap().get(kcore::job::Resource::IpcBytes)
    };
    let mut owned = kcore::ipc::KOwned::new();
    owned.cx().obs_enable().unwrap();
    let mut ctable = HandleTable::new(8);
    let (a, hb) = {
        let mut j = jobs.clone();
        let mut q = kcore::ipc::Quota::new(&mut j, kcore::job::Payer::unpoliced(job));
        kcore::ipc::channel_create_in(&mut owned.cx(), &mut ctable, &mut q).unwrap()
    };
    let mut wtable = HandleTable::new(8);
    let e = ctable.remove_for_transfer(&mut owned, hb).unwrap();
    let b = wtable.insert(&mut owned, e.obj, e.rights).unwrap();
    // (the floors made, as `floored_pair` does)
    kcore::ipc::channel_write_in(
        &mut owned.cx(),
        &mut ctable,
        a,
        &[0],
        &[],
        &mut jobs.clone(),
    )
    .unwrap();
    kcore::ipc::channel_read_in(&mut owned.cx(), &mut wtable, b, 8, 0, &mut jobs.clone()).unwrap();
    kcore::ipc::channel_write_in(
        &mut owned.cx(),
        &mut wtable,
        b,
        &[0],
        &[],
        &mut jobs.clone(),
    )
    .unwrap();
    kcore::ipc::channel_read_in(&mut owned.cx(), &mut ctable, a, 8, 0, &mut jobs.clone()).unwrap();
    let shared = owned.shared().clone();
    let reg = Arc::new(Mutex::new(owned));
    // (`a` is the caller's end in the caller's table `ctable`; `b` the server's in `wtable`)
    let end = ctable.get(a).unwrap().obj;
    let (id, base, ev, rec) = {
        let mut g = reg.lock().unwrap();
        g.cx().obs_admit(CALLER_TID).unwrap();
        let rec = g.cx().obs_rec_of(CALLER_TID).unwrap();
        let start = kcore::observe::CallStart {
            tid: CALLER_TID,
            call_no: 1,
            rec: Some(rec),
            via: kcore::observe::Via {
                table: ctable.id(),
                handle: a.0,
            },
        };
        let id = kcore::ipc::channel_write_from(
            &mut g.cx(),
            &mut ctable,
            a,
            b"ask",
            &[],
            &mut jobs.clone(),
            Some(start),
        )
        .unwrap();
        // (the server reads the request: only a call that was read is answered)
        let got =
            kcore::ipc::channel_read_in(&mut g.cx(), &mut wtable, b, 64, 0, &mut jobs.clone())
                .unwrap();
        assert_eq!(got.lent.map(|t| t.id), Some(id));
        let ev = kcore::ipc::event_create(&mut g.cx(), &mut wtable).unwrap();
        (id, used(), ev, rec)
    };
    let _ = rec;
    let (s1, s2, s3) = (shared.clone(), shared.clone(), shared.clone());
    let (jobs_r, jobs_t, jobs_k) = (jobs.clone(), jobs.clone(), jobs.clone());
    let replier = thread::spawn(move || {
        let timers = TimerSet::new();
        let mut jobs = jobs_r;
        let mut ans = Answer::new();
        ans.fit(&s1).unwrap();
        let r = {
            let mut v = View::new(&s1, &timers, &mut ans);
            hot::channel_reply(
                &mut v,
                &mut wtable,
                b,
                id,
                (b"reply".to_vec(), hot::WriteRoom::new(1).unwrap()),
                &[ev],
                &mut jobs,
                &mut |_, _| {},
            )
        };
        let woke = ans.threads().contains(&CALLER_TID);
        (r, woke, wtable)
    });
    // (the timeout's own take is an interrupt of the call: it was read, so it is parked, or it finds the reply staged and leaves it to the take, or the call
    // ended; it never withdraws. The kill ends the call, whatever the interrupt did)
    let mut itable = HandleTable::new(8);
    let timeout = thread::spawn(move || {
        hot_run_with(&s2, jobs_t, |v, jobs| {
            if interrupt {
                kcore::ipc::call_interrupt(
                    v,
                    Some(&mut itable),
                    (end, id),
                    &[],
                    kcore::ipc::Unread::Park,
                    jobs,
                )
            } else {
                // (a timeout ends the call, IPK5: it takes the request back if the server has not read it (it has: it never does here), and the call's end follows)
                let fate = kcore::ipc::call_interrupt(
                    v,
                    Some(&mut itable),
                    (end, id),
                    &[],
                    kcore::ipc::Unread::End,
                    jobs,
                );
                kcore::ipc::call_end(v, end, id, jobs);
                fate
            }
        })
    });
    let kill = thread::spawn(move || {
        hot_run_with(&s3, jobs_k, |v, jobs| {
            kcore::ipc::call_end(v, end, id, jobs)
        });
    });
    let (r, woke, wtable) = replier.join().unwrap();
    let fate = timeout.join().unwrap();
    kill.join().unwrap();
    assert!(
        !matches!(
            fate,
            kcore::ipc::Interrupt::Withdrawn | kcore::ipc::Interrupt::Parked
        ) || interrupt,
        "a call the server read is never withdrawn, and a timeout never parks: {fate:?}"
    );
    match r {
        Ok(()) => {
            // (the call's `call_unwait` comes first, so the reply may find no waiter whatever the fate: `woke` is not asserted)
            let _ = woke;
            REPLY_DELIVERED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        Err(HotError::Status(Status::CallerGone)) => {
            assert!(!woke, "a refused reply woke nobody");
            REPLY_GONE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        Err(e) => panic!("a reply to a live or ended call: {e:?}"),
    }
    assert!(
        wtable.get(ev).is_err(),
        "the reply's handle left the server's table, delivered or refused"
    );
    let g = reg.lock().unwrap();
    g.obs_audit().unwrap();
    assert!(!g.obs_call_replied(end, id), "the call's record is gone");
    assert!(
        !g.obs_call_waits(end, id),
        "no wait is registered for the ended call"
    );
    assert_eq!(g.obs_len(), 0, "the caller's wait ended and left its list");
    assert_eq!(used(), base, "what the reply charged was given back");
}

// --- an interrupted call: withdrawn or parked, never both (CALL3) ---

/// Outcomes seen across the runs of `withdraw_model`: withdrawn requests and parked calls.
static WITHDRAWN: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static PARKED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static DELIVERED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// CALL3: the caller's interrupt of a call (`ipc::call_interrupt`: the pair's locks, the record and the queue) races a server's read of the request. Either the
/// read is **one-section and fails** (`restore`: the copy failed, the message goes back to its place, the record `Queued` again after being `Read`), or (`held`) it is a
/// **held read that commits** (the request carries a handle and the reader has a table for it: the message stays in the queue, held, its bytes out, its entry moved
/// into the server's table, then the commit). Whatever the order the call has **exactly one** fate: **withdrawn** (the request left the queue, its handle is back in
/// its slot, and the server got nothing: no handle, no message) or **parked** (the server read it, the interrupt kept the call; in the one-section case the request
/// is queued again after the put back and the call is still parked, so the server reads it again and replies to it; in the held case the read committed and
/// the server holds the handle); never both, never neither. Negative control `fault-withdraw-ignores-out`: the withdraw takes a request a read holds.
fn withdraw_model(held: bool, unread: kcore::ipc::Unread) {
    let Bw {
        reg,
        shared,
        btable: mut ctable,
        r: a,
        mut wtable,
        w: b,
        ..
    } = bind_world();
    let end = ctable.get(a).unwrap().obj;
    let (id, ev, base) = {
        let mut g = reg.lock().unwrap();
        g.cx().obs_admit(CALLER_TID).unwrap();
        let rec = g.cx().obs_rec_of(CALLER_TID).unwrap();
        let ev = held.then(|| kcore::ipc::event_create(&mut g.cx(), &mut ctable).unwrap());
        let base = g.cx().queued_bytes_scan();
        let start = kcore::observe::CallStart {
            tid: CALLER_TID,
            call_no: 1,
            rec: Some(rec),
            via: kcore::observe::Via {
                table: ctable.id(),
                handle: a.0,
            },
        };
        let id = kcore::ipc::channel_write_from(
            &mut g.cx(),
            &mut ctable,
            a,
            b"ask",
            ev.as_slice(),
            &mut Jobs::new(),
            Some(start),
        )
        .unwrap();
        (id, ev, base)
    };
    let held_handles: Vec<Handle> = ev.into_iter().collect();
    let (s1, s2, reg2) = (shared.clone(), shared.clone(), reg.clone());
    let hh = held_handles.clone();
    let interrupter = thread::spawn(move || {
        let fate = hot_run(&s1, |v, jobs| {
            kcore::ipc::call_interrupt(v, Some(&mut ctable), (end, id), &hh, unread, jobs)
        });
        (fate, ctable)
    });
    let server = thread::spawn(move || {
        let took = if held {
            // (the full path's read: the take holds the message, the handles move, the commit follows; each its own take)
            full_run(&reg2, |g| {
                let h = kcore::ipc::channel_take(g, &wtable, b, None, 64, 4).ok()?;
                kcore::ipc::channel_finish_with(
                    g,
                    &mut wtable,
                    h,
                    &mut Jobs::new(),
                    |_, _| Ok(()),
                    |j| j,
                )
                .ok()
                .map(|_| ())
            })
            .is_some()
        } else {
            hot_run(&s2, |v, jobs| {
                let (me, peer) = hot::once_end(v, &wtable, b).unwrap();
                let ask = hot::OnceAsk {
                    reply: None,
                    max: (64, 0),
                    calls_only: true,
                };
                let mut once = hot::OnceRead::new();
                let r = hot::read_once(v, None, (me, peer), &ask, jobs, &mut once);
                let took = r.is_ok() && once.data() == b"ask";
                if took {
                    // (the copy failed: the message goes back, its place kept)
                    once.restore(v, None, jobs);
                }
                took
            })
        };
        (took, wtable)
    });
    let (fate, ctable) = interrupter.join().unwrap();
    let (took, mut wtable) = server.join().unwrap();
    let mut g = reg.lock().unwrap();
    g.obs_audit().unwrap();
    // (the channels' own books: a request withdrawn from under a read that holds it leaves the end's count of held messages one too many, so a closed peer's
    // end is never told PEER_CLOSED. The meter this model used to compare, gone with IPK4, was what caught it)
    audit_bound_index(&g)
        .unwrap_or_else(|e| panic!("withdrawn, and the server read it: both: {e}"));
    match fate {
        kcore::ipc::Interrupt::Withdrawn => {
            // (a one-section read that began and ended with the message put back before the withdraw is no read: the request was in the queue again)
            if held {
                assert!(!took, "withdrawn, and the server read it: both");
                assert_eq!(
                    wtable.len(),
                    1,
                    "the server got no handle: withdrawn, and the server read it: both"
                );
            }
            assert_eq!(
                g.cx().queued_bytes_scan(),
                base,
                "withdrawn: the meter is as before the call"
            );
            assert_eq!(ctable.held_slots(), 0);
            for &h in &held_handles {
                assert!(ctable.get(h).is_ok(), "its handle is back in its slot");
            }
            assert!(!g.obs_call_waits(end, id), "no wait is left");
            let got = kcore::ipc::channel_read(&mut g.cx(), &mut wtable, b, 64, 4);
            assert!(got.is_err(), "the request left the server's queue");
            WITHDRAWN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        // (a deadline or a kill, IPK5: a request the server read is delivered, the call not parked, its slots the caller's to free with its end)
        kcore::ipc::Interrupt::Delivered => {
            assert!(
                unread == kcore::ipc::Unread::End,
                "only a timeout answers Delivered"
            );
            assert!(took, "delivered, and the server never read it: neither");
            assert!(
                !g.cx().view().call_is_parked(end, id),
                "a timed out call is not parked"
            );
            assert_eq!(ctable.held_slots(), held_handles.len());
            if !held {
                let got = kcore::ipc::channel_read(&mut g.cx(), &mut wtable, b, 64, 4)
                    .expect("the request is queued again after the put back");
                assert_eq!(got.lent.map(|t| t.id), Some(id));
            }
            DELIVERED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        kcore::ipc::Interrupt::Parked => {
            assert!(unread == kcore::ipc::Unread::Park, "a timeout never parks");
            assert!(took, "parked, and the server never read it: neither");
            assert!(g.cx().view().call_is_parked(end, id), "the call is parked");
            assert_eq!(ctable.held_slots(), held_handles.len());
            if !held {
                // (the request is back in the queue, and a read gets it)
                let got = kcore::ipc::channel_read(&mut g.cx(), &mut wtable, b, 64, 4)
                    .expect("the request is queued again after the put back");
                assert_eq!(got.lent.map(|t| t.id), Some(id));
            }
            PARKED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        other => panic!("an interrupt of a live call: {other:?}"),
    }
}

// --- the checkers ---

fn explore(f: impl Fn() + Send + Sync + 'static) {
    #[cfg(loom)]
    {
        let mut b = loom::model::Builder::new();
        b.preemption_bound = Some(2);
        // (the reply models' ends are in a job: its ledger's atomics are branch points too)
        b.max_branches = 10_000;
        b.check(f);
    }
    #[cfg(shuttle)]
    shuttle::check_random(f, 3000);
}

/// The schedules of shuttle's random scheduler (the "failing seed" a run that caught the fault printed, replayed with
/// `check_random_with_seed(.., seed, 1)`) on which `race_model`'s planted faults are caught, so their controls are caught on every run, not on most
/// (LGS3's ledger moved the race model's schedules: a random search of 3,000 then missed `PrepareAfterTheRegistration` about one run in four).
/// (KLIM1 made the writer's `Jobs` cost scheduling points and moved them again: the controls were not caught at all, then in about 24 runs of 25; KLIM15's first writes by the full path before the threads moved them once more, and four seeds were added; the writer's
/// `Jobs` is made before the threads start, and the seeds are taken anew. The streams epic's kcore changes moved them again: none of the old ones caught either control on `main` or the epic any more, and the controls were caught by the random search
/// behind them alone, in about 4 runs of 5 (`epic/streams` at 9c61c1d0, 40 runs: 32; `main`, 40 runs: 38); the seeds are taken anew, and each catches one of the two controls, at least four of them each.) Without a fault they are a few more schedules of the search. A seed names a schedule of this model over today's code: when a change to the code
/// the model runs moves them, run the control with `--nocapture` and take the new "failing seed" lines from its output.
const RACE_SEEDS: &[u64] = &[
    30616509701426554,
    990912456243239003,
    2015291656512916799,
    3116587835075172852,
    3869061850868593253,
    5547869795691629131,
    5674148627952932857,
    5958200792903552503,
    6463736750564253639,
    14844176894180485814,
    15738802476156547618,
    16864422615662225592,
];

/// [`explore`] with the schedules in `seeds` first (shuttle; under loom the seeds mean nothing).
fn explore_known(f: impl Fn() + Send + Sync + 'static, seeds: &[u64]) {
    #[cfg(shuttle)]
    {
        let f = Arc::new(f);
        for &seed in seeds {
            let f = f.clone();
            shuttle::check_random_with_seed(move || f(), seed, 1);
        }
        explore(move || f());
    }
    #[cfg(loom)]
    {
        let _ = seeds;
        explore(f);
    }
}

/// The variant is caught for the reason claimed: the panic's message has `why` in it. `seeds`: known schedules to try first ([`explore_known`]).
fn is_caught(f: impl Fn() + Send + Sync + 'static, why: &str, seeds: &'static [u64]) -> bool {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        explore_known(f, seeds)
    })) {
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
    assert!(is_caught(
        || pairs_model(Pairs::SharedAnswer),
        "contend",
        &[]
    ));
}

#[test]
fn a_registry_wide_lock_is_caught() {
    assert!(is_caught(|| pairs_model(Pairs::OneLock), "contend", &[]));
}

#[test]
fn a_write_races_a_peer_close_with_no_lost_wake() {
    explore_known(|| race_model(Race::Right), RACE_SEEDS);
}

#[test]
fn preparing_after_the_registration_is_caught() {
    assert!(is_caught(
        || race_model(Race::PrepareAfterTheRegistration),
        "PK1",
        RACE_SEEDS
    ));
}

#[test]
fn waking_from_the_lists_after_the_section_is_caught() {
    assert!(is_caught(
        || race_model(Race::WakeFromTheListsAfterTheSection),
        "PK1",
        RACE_SEEDS
    ));
}

/// A poll that took a delivered one-shot binding (the report disarmed it) fails its copy-out after it drained the end, and puts the binding back, while
/// a writer writes to the other end on the hot path. Whatever the order, a message is queued at the end and the binding is armed again, so it must end
/// listed: the put-back restores and tells it in one take of the object's lock with `PORTQ` under it, so the write is in the word it tells, or comes
/// after the restore and finds it armed. (The re-review of #899: the put-back looked at the word first; the end drained, the look said not ready,
/// the write's cascade found the binding disarmed and did not list it, and the restore noted the old word.) Negative control:
/// `fault-putback-told-apart`, the put-back of before.
fn put_back_model() {
    let Bw {
        reg,
        shared,
        mut btable,
        r,
        port,
        mut wtable,
        w,
        ..
    } = bind_world();
    // (the reader end in a table of the poller's own beside the one that holds the port, which the poll reads while the copy writes this one)
    let mut rtable = HandleTable::new(8);
    let r = {
        let mut g = reg.lock().unwrap();
        port_bind_flags_in(
            &mut g.cx(),
            &btable,
            port,
            r,
            u64::from(signals::READABLE),
            BIND_KEY,
            port_flags::ONESHOT,
            &mut Jobs::new(),
        )
        .unwrap();
        channel_write(&mut g.cx(), &mut wtable, w, b"y", &[]).unwrap();
        // (a binding is made through a handle and ends with it: a handle of its own for the move, the binding's stays)
        let d = btable.duplicate(&mut g.cx(), r, Rights::SAME).unwrap();
        let e = btable.remove_for_transfer(&mut *g, d).unwrap();
        let r2 = rtable.insert(&mut *g, e.obj, e.rights).unwrap();
        let n = g.cx().take_notify();
        g.cx().recycle_notify(n);
        r2
    };
    let shared2 = shared.clone();
    let (btable, _) = both(
        move || {
            struct Cx<'a> {
                shared: &'a Shared<KObj>,
                table: &'a mut HandleTable,
                r: Handle,
                jobs: Jobs,
            }
            let timers = TimerSet::new();
            let mut ans = Answer::new();
            ans.fit(&shared2).unwrap();
            let mut round = hot::PollRound::EMPTY;
            let mut cx = Cx {
                shared: &shared2,
                table: &mut rtable,
                r,
                jobs: Jobs::new(),
            };
            let mut v = View::new(&shared2, &timers, &mut ans);
            let got = hot::port_poll(
                &mut v,
                &btable,
                port,
                (4, true),
                &mut round,
                &mut cx,
                |items, cx: &mut Cx<'_>| {
                    assert_eq!(items.len(), 1, "the one-shot binding is reported");
                    // (the end drained: its oldest message read on the hot path, then the copy fails)
                    let timers = TimerSet::new();
                    let mut ans = Answer::new();
                    ans.fit(cx.shared).unwrap();
                    let mut rv = View::new(cx.shared, &timers, &mut ans);
                    hot::channel_read(
                        &mut rv,
                        cx.table,
                        cx.r,
                        None,
                        (64, 4),
                        &mut cx.jobs,
                        (|_: &[u8]| Ok(()), |_: &[Handle]| Ok(())),
                        &mut |_| {},
                    )
                    .unwrap();
                    Err(abi::status::Status::InvalidArgs)
                },
                |cx| &mut cx.jobs,
            );
            assert!(
                matches!(
                    got,
                    Err(kcore::ipc::HotError::Status(
                        abi::status::Status::InvalidArgs
                    ))
                ),
                "the copy failed: {got:?}"
            );
            btable
        },
        move || hot_write(&shared, &mut wtable, w),
    );
    port_holds(&reg, &btable, port, "a lost put-back");
}

/// The order of a put-back: two packets queued (keys 1 and 2); a poller takes up to two and its copy fails, so it puts them back, while another
/// poller on a handle of its own polls one item at a time and keeps what it gets. When the first took both, what the second got, then what is left,
/// is the queue's order, 1 then 2, whatever the interleaving: the put-back relinks every item in one take of `PORTQ` (the negative control `fault-putback-per-entry` puts back each
/// item in a take of its own, in reverse, and the other poller takes 2 before 1; the re-review of #899).
fn put_back_order_model() {
    let Bw {
        reg,
        shared,
        btable,
        port,
        qtable,
        qport,
        ..
    } = bind_world();
    {
        let mut g = reg.lock().unwrap();
        for key in [1u64, 2] {
            port_queue(
                &mut g.cx(),
                &qtable,
                qport,
                key,
                [0; port_packet::PAYLOAD_BYTES],
            )
            .unwrap();
        }
    }
    fn poll(
        shared: &Shared<KObj>,
        table: &HandleTable,
        port: Handle,
        max: usize,
        ok: bool,
    ) -> Vec<u64> {
        hot_run(shared, |v, jobs| {
            let mut round = hot::PollRound::EMPTY;
            let mut keys = Vec::new();
            let _ = hot::port_poll(
                v,
                table,
                port,
                (max, true),
                &mut round,
                jobs,
                |items, _: &mut Jobs| {
                    for it in items {
                        if let PortItem::User { key, .. } = it {
                            keys.push(*key);
                        }
                    }
                    if ok {
                        Ok(())
                    } else {
                        Err(abi::status::Status::InvalidArgs)
                    }
                },
                |j| j,
            );
            keys
        })
    }
    let shared2 = shared.clone();
    let (taken, (mut keys, qtable, shared)) = both(
        move || poll(&shared2, &btable, port, 2, false),
        move || {
            let mut got = Vec::new();
            for _ in 0..2 {
                got.extend(poll(&shared, &qtable, qport, 1, true));
            }
            (got, qtable, shared)
        },
    );
    keys.extend(poll(&shared, &qtable, qport, 2, true));
    let mut all = keys.clone();
    all.sort_unstable();
    assert_eq!(all, [1, 2], "a lost or doubled packet: {keys:?}");
    // (a poll takes an item a take, so the other poller may take 2 while the first holds 1 alone; what the first took together it puts back
    // together, in its order)
    if taken == [1, 2] {
        assert_eq!(
            keys,
            [1, 2],
            "a put-back out of order: both taken and put back, then polled in the order {keys:?}"
        );
    }
    drop(reg);
}

// --- the binding models' tests and their negative controls ---

/// A model under the checker, the schedules in `seeds` first (shuttle; T346, OD160: a planted fault's control is caught on every run, not on most),
/// then the PCT scheduler's search from a fixed seed (`PCT_ITERATIONS` schedules: a window between two takes of one thread that another thread's
/// whole call must fall in, which the random walk reaches too rarely to have a seed of its own: the put-back's), then the random and PCT searches.
fn explore_seeded(f: impl Fn() + Send + Sync + 'static, seeds: &[u64]) {
    #[cfg(shuttle)]
    {
        let f = Arc::new(f);
        for &seed in seeds {
            let f = f.clone();
            shuttle::check_random_with_seed(move || f(), seed, 1);
        }
        {
            let f = f.clone();
            shuttle::Runner::new(
                shuttle::scheduler::PctScheduler::new_from_seed(0, 3, PCT_ITERATIONS),
                Default::default(),
            )
            .run(move || f());
        }
        {
            let f = f.clone();
            shuttle::check_pct(move || f(), 2000, 3);
        }
        let f = f.clone();
        shuttle::check_random(move || f(), 3000);
    }
    #[cfg(loom)]
    {
        let _ = seeds;
        explore(f);
    }
}

/// A negative control: with its fault the model must be caught, by its seeds or the search, for the reason claimed (`why` in the panic's message). The
/// test **fails** when it is (the panic below), so that `scripts/neg_control.sh`, which wants the control's command to fail, passes only when the fault is
/// caught for that reason; a model that passes, or fails for another reason, makes this pass and the control is reported as not caught.
#[allow(dead_code)]
fn control(f: impl Fn() + Send + Sync + 'static, seeds: &'static [u64], why: &str) {
    let caught = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        explore_seeded(f, seeds)
    })) {
        Ok(()) => false,
        Err(payload) => payload
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| payload.downcast_ref::<&str>().map(|s| s.to_string()))
            .unwrap_or_default()
            .contains(why),
    };
    if caught {
        panic!("the negative control is caught: {why}");
    }
}

// (T346: one-schedule seeds of shuttle's random scheduler that show each fault, found with the fault on; the same three show the bind's in its three
// flags. When a change moves the schedules and a control is no longer caught, run the control's command with the fault and take the new "failing seed")
const BIND_SEEDS: &[u64] = &[
    5443404323598398538,
    18375362599727250081,
    914707017982205535,
];
const PEER_SEEDS: &[u64] = &[
    7731065616014094681,
    16166398537722618485,
    1541247758159677372,
];
const REARM_ARMED_SEEDS: &[u64] = &[
    9686009033554733331,
    16347086486748143650,
    7968857192692118993,
];
const REARM_DISARMED_SEEDS: &[u64] = &[
    7302947494115098354,
    9145950444421502412,
    15828774149917046587,
];
const PUTBACK_SEEDS: &[u64] = &[];
const ORDER_SEEDS: &[u64] = &[];
/// The fixed PCT search's schedules (a few times what seed 0 needed to show `fault-putback-told-apart` when it was chosen).
const PCT_ITERATIONS: usize = 200;
const UNBIND_SEEDS: &[u64] = &[
    13650129468185897891,
    17554564333056786512,
    5427382933495152962,
];

/// One-schedule seeds of shuttle's random scheduler on which `reply_race_model` ends with the reply **delivered**. The delivered outcome needs the whole reply to
/// run before the timeout's or the kill's first take of the call's end, and a random walk gets there about once in 1,500 schedules (twelve runs of 3,000 gave 0 to 3
/// each, and four of the twelve gave none: the coverage assertion below failed one CI run in three), so the seeds are run first, and the assertion holds on every run.
/// A seed names a schedule of this model over today's code: when a change to the code it runs moves them and the assertion fails, take new seeds (run the model
/// under `check_random_with_seed(.., seed, 1)` for a range of seeds and keep those that raise `REPLY_DELIVERED`).
const REPLY_DELIVERED_SEEDS: &[u64] = &[858, 1480, 1998, 2473, 2753, 8795, 8851, 9241];

#[test]
fn a_reply_races_a_timeout_and_a_kill_with_exactly_one_outcome() {
    explore_seeded(|| reply_race_model(false), REPLY_DELIVERED_SEEDS);
    // (loom's exhaustive search sees both outcomes; shuttle's random walk finds a delivered reply rarely, so its seeds above are run first)
    assert!(REPLY_DELIVERED.load(std::sync::atomic::Ordering::Relaxed) > 0);
    assert!(REPLY_GONE.load(std::sync::atomic::Ordering::Relaxed) > 0);
}

#[test]
fn a_reply_races_an_interrupt_and_a_kill_with_exactly_one_outcome() {
    explore(|| reply_race_model(true));
}

#[test]
fn an_interrupt_races_a_one_section_read_that_fails_and_the_call_is_withdrawn_or_parked() {
    explore(|| withdraw_model(false, kcore::ipc::Unread::Park));
    assert!(WITHDRAWN.load(std::sync::atomic::Ordering::Relaxed) > 0);
    assert!(PARKED.load(std::sync::atomic::Ordering::Relaxed) > 0);
}

#[test]
fn an_interrupt_races_a_held_read_that_commits_and_the_call_is_withdrawn_or_parked() {
    explore(|| withdraw_model(true, kcore::ipc::Unread::Park));
}

/// IPK5: the deadline (or a kill) against the server's read: the request is withdrawn or read (delivered), exactly one, and a call is never parked by it.
#[test]
fn a_timeout_races_a_one_section_read_that_fails_and_the_call_is_withdrawn_or_delivered() {
    explore(|| withdraw_model(false, kcore::ipc::Unread::End));
    assert!(DELIVERED.load(std::sync::atomic::Ordering::Relaxed) > 0);
}

#[test]
fn a_timeout_races_a_held_read_that_commits_and_the_call_is_withdrawn_or_delivered() {
    explore(|| withdraw_model(true, kcore::ipc::Unread::End));
}

#[cfg(feature = "fault-withdraw-ignores-out")]
#[test]
fn control_withdraw_ignores_out_at_a_timeout() {
    control(
        || withdraw_model(true, kcore::ipc::Unread::End),
        &[],
        "withdrawn, and the server read it: both",
    );
}

#[cfg(feature = "fault-withdraw-ignores-out")]
#[test]
fn control_withdraw_ignores_out() {
    control(
        || withdraw_model(true, kcore::ipc::Unread::Park),
        &[],
        "withdrawn, and the server read it: both",
    );
}

#[cfg(feature = "fault-call-end-leaks-reply")]
#[test]
fn control_call_end_leaks_reply() {
    control(
        || reply_race_model(false),
        &[],
        "what the reply charged was given back",
    );
}

#[test]
fn a_write_races_a_level_bind_with_no_lost_readiness() {
    explore_seeded(|| bind_model(0), BIND_SEEDS);
}

#[test]
fn a_write_races_a_oneshot_bind_with_no_lost_readiness() {
    explore_seeded(|| bind_model(port_flags::ONESHOT), BIND_SEEDS);
}

#[test]
fn a_write_races_an_edge_bind_and_the_edge_is_reported() {
    explore_seeded(|| bind_model(port_flags::EDGE), BIND_SEEDS);
}

#[test]
fn a_peer_close_races_a_bind_with_no_lost_readiness() {
    explore_seeded(peer_close_model, PEER_SEEDS);
}

#[test]
fn a_write_races_the_rearm_of_a_delivered_oneshot() {
    explore_seeded(|| rearm_model(Rearm::Disarmed), REARM_DISARMED_SEEDS);
}

#[test]
fn a_write_races_the_rearm_of_an_armed_binding() {
    explore_seeded(|| rearm_model(Rearm::Armed), REARM_ARMED_SEEDS);
}

#[test]
fn an_unbind_races_a_hot_packet_and_a_cascade_with_no_lost_packet() {
    explore_seeded(unbind_model, UNBIND_SEEDS);
}

#[cfg(feature = "fault-bind-told-apart")]
#[test]
fn control_bind_told_apart_level() {
    control(|| bind_model(0), BIND_SEEDS, "ready true but listed false");
}

#[cfg(feature = "fault-bind-told-apart")]
#[test]
fn control_bind_told_apart_oneshot() {
    control(
        || bind_model(port_flags::ONESHOT),
        BIND_SEEDS,
        "ready true but listed false",
    );
}

#[cfg(feature = "fault-bind-told-apart")]
#[test]
fn control_bind_told_apart_edge() {
    // (an EDGE binding that missed the write has nothing pending: consistent, and not ready, so the port is not readable)
    control(
        || bind_model(port_flags::EDGE),
        BIND_SEEDS,
        "a lost bind: the port is not readable",
    );
}

#[cfg(feature = "fault-bind-told-apart")]
#[test]
fn control_bind_told_apart_peer_close() {
    control(peer_close_model, PEER_SEEDS, "ready true but listed false");
}

#[cfg(feature = "fault-rearm-told-apart")]
#[test]
fn control_rearm_told_apart_armed() {
    control(
        || rearm_model(Rearm::Armed),
        REARM_ARMED_SEEDS,
        "ready true but listed false",
    );
}

#[cfg(feature = "fault-rearm-told-apart")]
#[test]
fn control_rearm_told_apart_disarmed() {
    control(
        || rearm_model(Rearm::Disarmed),
        REARM_DISARMED_SEEDS,
        "ready true but listed false",
    );
}

#[cfg(feature = "fault-unbind-frees-first")]
#[test]
fn control_unbind_frees_first() {
    control(
        unbind_model,
        UNBIND_SEEDS,
        "a lost packet: ObjId { index: 2, gen: 0 }: packet slot",
    );
}

#[test]
fn a_write_races_the_put_back_of_a_failed_poll() {
    explore_seeded(put_back_model, PUTBACK_SEEDS);
}

#[cfg(feature = "fault-putback-told-apart")]
#[test]
fn control_putback_told_apart() {
    control(put_back_model, PUTBACK_SEEDS, "ready true but listed false");
}

#[test]
fn a_poll_sees_a_put_back_oldest_first() {
    explore_seeded(put_back_order_model, ORDER_SEEDS);
}

#[cfg(feature = "fault-putback-per-entry")]
#[test]
fn control_putback_per_entry() {
    control(put_back_order_model, ORDER_SEEDS, "a put-back out of order");
}

// --- a bit set to the peer before a close is seen no later than the close (IPK1, INVARIANTS K1-ORDER) ---

/// The user bit the signaller sets.
const USER_BIT: u32 = 1 << 24;

/// A binder watches the reader end `r` for the user bit and PEER_CLOSED (a binding with `flags`: level or EDGE). A signaller sets the bit on `r` through the
/// writer's end with `hot::object_signal_peer`, checks that the call's own effect is there when it returns (the bit is in the word and the binding is ready), and
/// then closes the writer's end (`hot::close`). A poller takes what the port reports, twice. Whatever the schedule, no report carries PEER_CLOSED unless the bit
/// was reported with it or before it: the close never comes alone. Negative control: `fault-signal-peer-unsettled`, the bits written in a take that settles nothing.
fn signal_close_model(flags: u64) {
    let Bw {
        reg,
        shared,
        mut btable,
        r,
        port,
        mut wtable,
        w,
        mut qtable,
        ..
    } = bind_world();
    // (a second handle to the reader end, in the signaller's own table: it looks at the end's word without the poller's table)
    let qr = full_run(&reg, |g| {
        let d = btable.duplicate(g, r, Rights::SAME).unwrap();
        let e = btable.remove_for_transfer(g, d).unwrap();
        qtable.insert(g, e.obj, e.rights).unwrap()
    });
    // (the signaller's own watch, a level binding of the bit on a port of its own that nobody polls: ready exactly when the bit is in the word it was told)
    let own_port = full_run(&reg, |g| {
        let p = port_create(g, &mut qtable).unwrap();
        port_bind_in(
            g,
            &qtable,
            p,
            qr,
            u64::from(USER_BIT),
            BIND_KEY,
            &mut Jobs::new(),
        )
        .unwrap();
        p
    });
    full_run(&reg, |g| {
        port_bind_flags_in(
            g,
            &btable,
            port,
            r,
            u64::from(USER_BIT | signals::PEER_CLOSED),
            BIND_KEY,
            flags,
            &mut Jobs::new(),
        )
        .unwrap()
    });
    let (reg2, reg3) = (reg.clone(), reg.clone());
    let sh = shared.clone();
    let (seen, ()) = both(
        move || {
            let mut seen = 0u32;
            for _ in 0..2 {
                let items = full_run(&reg2, |g| {
                    port_poll_many_in(g, &btable, port, &mut Jobs::new(), 4, false).unwrap()
                });
                for i in items {
                    if let PortItem::Signal { observed, .. } = i {
                        seen |= observed;
                        assert!(
                            seen & signals::PEER_CLOSED == 0 || seen & USER_BIT != 0,
                            "the close was seen before the bit it followed: {observed:#x}"
                        );
                    }
                }
            }
            seen
        },
        move || {
            hot_run(&sh, |v, _| {
                hot::object_signal_peer(v, &wtable, w, 0, USER_BIT).unwrap()
            });
            // (the call's own effect, with the close not yet made: its binding was told the bit)
            let g = reg3.lock().unwrap();
            assert!(
                signals_of(&g, &qtable, own_port).unwrap() & signals::READABLE != 0,
                "the bit is not in the word when the call returns"
            );
            drop(g);
            hot_run(&sh, |v, _| {
                let mut c = hot::Closed::default();
                hot::close(v, &mut wtable, w, &mut c).unwrap();
            });
        },
    );
    let _ = (seen, shared);
}

#[test]
fn a_bit_set_before_a_close_is_seen_no_later_than_the_close_level() {
    explore(|| signal_close_model(0));
}

#[test]
fn a_bit_set_before_a_close_is_seen_no_later_than_the_close_edge() {
    explore(|| signal_close_model(port_flags::EDGE));
}

#[cfg(feature = "fault-signal-peer-unsettled")]
#[test]
fn control_signal_peer_unsettled_level() {
    control(
        || signal_close_model(0),
        &[],
        "the bit is not in the word when the call returns",
    );
}

#[cfg(feature = "fault-signal-peer-unsettled")]
#[test]
fn control_signal_peer_unsettled_edge() {
    control(
        || signal_close_model(port_flags::EDGE),
        &[],
        "the bit is not in the word when the call returns",
    );
}

// --- the read half of a socket's shutdown is the peer's, in one take (SC3, OD467, INVARIANTS K1-ORDER) ---

/// A socket pair whose ends have each carried a byte by the full path (an end's queue map holds no block until its first write: the first hot write answers
/// `Full(SocketRoom)`, which these models are not about). `a` is the end that writes, `b` the end whose `READ` shutdown shuts `a`'s write side.
fn floored_socket_pair(reg: &mut kcore::ipc::KOwned, t: &mut HandleTable) -> (Handle, Handle) {
    let (a, b) = kcore::ipc::socket_create(&mut reg.cx(), t).unwrap();
    for (from, to) in [(a, b), (b, a)] {
        kcore::ipc::socket_write(&mut reg.cx(), t, from, &[0]).unwrap();
        kcore::ipc::socket_read(&mut reg.cx(), t, to, 8).unwrap();
    }
    (a, b)
}

/// `b`'s holder shuts its read side (`hot::socket_shutdown` READ) while `a`'s holder writes through `hot::socket_write` and a binder watches `a` for WRITE_SHUT (a binding
/// with `flags`: level or EDGE). Whatever the schedule: **no write is accepted after the call returned** (the shutdown and the pair's state are one take); **the call's own
/// effect is there when it returns** (`a`'s word has WRITE_SHUT, `b`'s has WRITE_CLOSED, and a watch of the shutter's own on `a` for WRITE_SHUT is ready: the pair is settled in
/// that take, so a waiter is told); and **the binder is told of WRITE_SHUT** (a poll after the threads end has seen it, or an earlier one did). Negative controls:
/// `fault-socket-shutdown-read-lazy` (READ shuts nothing) and `fault-socket-shutdown-read-second-take` (the peer's flag is set in a take that settles nothing).
fn shutdown_read_model(flags: u64) {
    let mut reg = kcore::ipc::KOwned::new();
    reg.cx().obs_enable().unwrap();
    let mut wtable = HandleTable::new(8);
    let (a, hb) = floored_socket_pair(&mut reg, &mut wtable);
    let mut stable = HandleTable::new(8);
    let e = wtable.remove_for_transfer(&mut reg, hb).unwrap();
    let b = stable.insert(&mut reg, e.obj, e.rights).unwrap();
    let mut btable = HandleTable::new(8);
    let mut qtable = HandleTable::new(8);
    let (ba, qa) = {
        let mut g = reg.cx();
        let d1 = wtable.duplicate(&mut g, a, Rights::SAME).unwrap();
        let d2 = wtable.duplicate(&mut g, a, Rights::SAME).unwrap();
        let e1 = wtable.remove_for_transfer(&mut g, d1).unwrap();
        let e2 = wtable.remove_for_transfer(&mut g, d2).unwrap();
        (
            btable.insert(&mut g, e1.obj, e1.rights).unwrap(),
            qtable.insert(&mut g, e2.obj, e2.rights).unwrap(),
        )
    };
    let port = port_create(&mut reg.cx(), &mut btable).unwrap();
    let own_port = port_create(&mut reg.cx(), &mut qtable).unwrap();
    let shared = reg.shared().clone();
    let reg = Arc::new(Mutex::new(reg));
    full_run(&reg, |g| {
        port_bind_in(
            g,
            &qtable,
            own_port,
            qa,
            u64::from(signals::WRITE_SHUT),
            BIND_KEY,
            &mut Jobs::new(),
        )
        .unwrap();
        port_bind_flags_in(
            g,
            &btable,
            port,
            ba,
            u64::from(signals::WRITE_SHUT),
            BIND_KEY,
            flags,
            &mut Jobs::new(),
        )
        .unwrap()
    });
    // (before the shutdown a write is taken: the floor is real, so a refusal below is the shutdown's)
    hot_run(&shared, |v, jobs| {
        assert_eq!(
            hot::socket_write(
                v,
                &wtable,
                a,
                (1, 0),
                &mut kcore::ipc::SliceFill(b"x"),
                jobs
            )
            .unwrap(),
            1
        );
    });
    let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (reg2, reg3, sh2, sh3, done2, done3) = (
        reg.clone(),
        reg.clone(),
        shared.clone(),
        shared.clone(),
        done.clone(),
        done.clone(),
    );
    let seen = Arc::new(std::sync::atomic::AtomicU32::new(0));
    let seen2 = seen.clone();
    let writer = thread::spawn(move || {
        // (loom's exhaustive search of a second write cost a minute, so under loom there is one; shuttle samples schedules and keeps the second)
        for _ in 0..if cfg!(loom) { 1 } else { 2 } {
            let after = done2.load(std::sync::atomic::Ordering::SeqCst);
            let r = hot_run(&sh2, |v, jobs| {
                hot::socket_write(
                    v,
                    &wtable,
                    a,
                    (1, 0),
                    &mut kcore::ipc::SliceFill(b"y"),
                    jobs,
                )
            });
            assert!(
                !after || r.is_err(),
                "a write was accepted after the shutdown returned"
            );
            thread::yield_now();
        }
    });
    let poller = thread::spawn(move || {
        // (one poll under loom for the same reason)
        for _ in 0..if cfg!(loom) { 1 } else { 2 } {
            let items = full_run(&reg2, |g| {
                port_poll_many_in(g, &btable, port, &mut Jobs::new(), 4, false).unwrap()
            });
            for i in items {
                if let PortItem::Signal { observed, .. } = i {
                    seen2.fetch_or(observed, std::sync::atomic::Ordering::SeqCst);
                }
            }
            thread::yield_now();
        }
        btable
    });
    let shutter = thread::spawn(move || {
        hot_run(&sh3, |v, _| {
            hot::socket_shutdown(v, &stable, b, abi::socket_shutdown_how::READ).unwrap()
        });
        done3.store(true, std::sync::atomic::Ordering::SeqCst);
        // (the call's own effect, in the word of each end and in a binding of the shutter's own: it is the take's, not a later one's)
        let g = reg3.lock().unwrap();
        assert!(
            signals_of(&g, &qtable, qa).unwrap() & signals::WRITE_SHUT != 0,
            "the call's own effect is not there when it returns: the peer's word has no WRITE_SHUT"
        );
        assert!(
            signals_of(&g, &stable, b).unwrap() & signals::WRITE_CLOSED != 0,
            "the call's own effect is not there when it returns: the end's word has no WRITE_CLOSED"
        );
        assert!(
            signals_of(&g, &qtable, own_port).unwrap() & signals::READABLE != 0,
            "the call's own effect is not there when it returns: a binding on the peer was not told"
        );
        drop(g);
        // (after the checks, which a read would settle: the end of the stream its reader is told: what was queued is read, then PEER_CLOSED. A write that passed its own check before the shutdown and queues its byte after it
        // is a byte after the end, which the reader below would not have read: the join's last read finds it)
        {
            let mut g = reg3.lock().unwrap();
            while kcore::ipc::socket_read(&mut g.cx(), &stable, b, 8).is_ok() {}
        }
        stable
    });
    writer.join().unwrap();
    let btable = poller.join().unwrap();
    let stable = shutter.join().unwrap();
    assert!(
        kcore::ipc::socket_read(&mut reg.lock().unwrap().cx(), &stable, b, 8).is_err(),
        "a write was accepted after the shutdown returned: its byte came after the end of the stream"
    );
    // (the binder's port holds what it was told: an EDGE binding's rise was taken by the poller or is still there)
    let items = full_run(&reg, |g| {
        port_poll_many_in(g, &btable, port, &mut Jobs::new(), 4, false).unwrap()
    });
    let mut all = seen.load(std::sync::atomic::Ordering::SeqCst);
    for i in items {
        if let PortItem::Signal { observed, .. } = i {
            all |= observed;
        }
    }
    assert!(
        all & signals::WRITE_SHUT != 0,
        "the binder was never told of WRITE_SHUT: a lost wake"
    );
}

#[test]
fn a_read_shutdown_is_the_peers_write_shut_in_one_take_level() {
    explore(|| shutdown_read_model(0));
}

// (shuttle only: the EDGE binding is the same take, and loom's search of it cost as much again as the level one's)
#[cfg(shuttle)]
#[test]
fn a_read_shutdown_is_the_peers_write_shut_in_one_take_edge() {
    explore(|| shutdown_read_model(port_flags::EDGE));
}

#[cfg(feature = "fault-socket-write-shut-unchecked")]
#[test]
fn control_socket_write_shut_unchecked() {
    control(
        || shutdown_read_model(0),
        &[],
        "a write was accepted after the shutdown returned",
    );
}

#[cfg(feature = "fault-socket-shutdown-read-lazy")]
#[test]
fn control_socket_shutdown_read_lazy() {
    control(
        || shutdown_read_model(0),
        &[],
        "the call's own effect is not there when it returns",
    );
}

#[cfg(feature = "fault-socket-shutdown-read-second-take")]
#[test]
fn control_socket_shutdown_read_second_take_level() {
    control(
        || shutdown_read_model(0),
        &[],
        "the call's own effect is not there when it returns",
    );
}

#[cfg(all(shuttle, feature = "fault-socket-shutdown-read-second-take"))]
#[test]
fn control_socket_shutdown_read_second_take_edge() {
    control(
        || shutdown_read_model(port_flags::EDGE),
        &[],
        "the call's own effect is not there when it returns",
    );
}

// --- a waiter that reads itself unlisted has its word (OLF5) ---

/// How the waiter looks at its record.
#[cfg(loom)]
#[derive(Clone, Copy, PartialEq, Debug)]
enum Look {
    /// `View::still_registered` (what `sleep_registered` asks).
    StillRegistered,
    /// `View::forget` (what ends a wait).
    Forget,
}

/// What the explored schedules reached, over them all (the host's atomics, outside the model).
#[cfg(loom)]
#[derive(Default)]
struct Reached {
    /// The waiter read itself unlisted and never took the object's lock: nothing but the record's own words ordered it after the match.
    unlocked: std::sync::atomic::AtomicU32,
    /// The waiter found itself on the list (the match came after its look).
    listed: std::sync::atomic::AtomicU32,
}

#[cfg(loom)]
const BIT: u32 = 1 << 24; // the first of the user bits (`signals::USER_MASK`)

/// A waiter for `BIT` on an event, registered before either thread starts. A signaller sets the bit and clears it again, two takes of the event's lock.
/// The waiter looks once, with no lock of its own and nothing else between it and the signaller (no park word, no run-queue lock: the kernel's waiter
/// has those on some of its ways here and not on all), and takes the word.
#[cfg(loom)]
fn latch_model(look: Look, reached: Arc<Reached>) {
    const WAITER_THREAD: u32 = 2;
    let cells = Arc::new(RecCells::new(false));
    let mut reg = kcore::ipc::KOwned::with(kcore::object::Registry::with_cells(cells.clone()));
    reg.cx().obs_enable().unwrap();
    let mut table = HandleTable::new(8);
    let ev = kcore::ipc::event_create(&mut reg.cx(), &mut table).unwrap();
    let slot = slot_of(table.get(ev).unwrap().obj);
    reg.cx().obs_admit(WAITER).unwrap();
    let rec = reg.obs_rec_of(WAITER).unwrap();
    let shared = reg.shared().clone();
    let registered = hot_run(&shared, |v, _| {
        hot::wait_register(v, &table, ev, rec, ObsKind::Mask(BIT)).unwrap()
    });
    assert!(registered);
    cells.forget_setup();

    let signaller = {
        let shared = shared.clone();
        thread::spawn(move || {
            ME.with(|m| m.set(1));
            for (clear, set) in [(0, BIT), (BIT, 0)] {
                hot_run(&shared, |v, _| {
                    hot::object_signal(v, &table, ev, clear, set).unwrap()
                });
            }
        })
    };
    let waiter = {
        let (shared, cells) = (shared.clone(), cells.clone());
        thread::spawn(move || {
            ME.with(|m| m.set(WAITER_THREAD));
            // (whether it is off the list by the match; `forget` that took it off itself answers that it had one)
            let matched = hot_run(&shared, |v, _| match look {
                Look::StillRegistered => !v.still_registered(rec),
                Look::Forget => !v.forget(rec),
            });
            if !matched {
                reached
                    .listed
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                return None;
            }
            if cells.takers(slot) & (1 << WAITER_THREAD) == 0 {
                reached
                    .unlocked
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            let word = shared.obs_take_matched(rec);
            assert_eq!(
                word,
                Some(BIT),
                "OLF5: the waiter read itself unlisted and not the word it was matched with"
            );
            word
        })
    };
    signaller.join().unwrap();
    let taken = waiter.join().unwrap();
    // (after both: a waiter that found itself listed was either matched afterwards, or had taken itself off first and was matched with nothing)
    if taken.is_none() {
        let left = shared.obs_take_matched(rec);
        match look {
            Look::StillRegistered => assert_eq!(left, Some(BIT), "OLF5: the match left no word"),
            Look::Forget => assert_eq!(left, None, "a word for a wait that had left its list"),
        }
    }
    assert_eq!(shared.obs_take_matched(rec), None, "a word is taken once");
    drop(reg);
}

#[cfg(loom)]
fn latch(look: Look) {
    let reached = Arc::new(Reached::default());
    let seen = reached.clone();
    explore(move || latch_model(look, seen.clone()));
    let n = |a: &std::sync::atomic::AtomicU32| a.load(std::sync::atomic::Ordering::Relaxed);
    assert!(
        n(&reached.unlocked) > 0,
        "no schedule had the waiter read itself unlisted with no lock: the model shows nothing"
    );
    assert!(
        n(&reached.listed) > 0,
        "no schedule had the waiter look first"
    );
}

#[cfg(loom)]
#[test]
fn a_waiter_that_reads_itself_unlisted_has_its_word() {
    latch(Look::StillRegistered);
}

#[cfg(loom)]
#[test]
fn a_waiter_that_reads_itself_unlisted_at_the_end_of_its_wait_has_its_word() {
    latch(Look::Forget);
}
