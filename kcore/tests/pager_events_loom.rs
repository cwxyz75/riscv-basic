//! AVR1 (OD417): the two events that replace a pager wait's tick, under loom and shuttle (every wait for a page of a pager has no deadline: a lost wake here is a
//! waiter asleep for ever).
//!
//! * **The full request channel's event** (`flush_mark_set` / `flush_mark_take`, SeqCst): a request the pager's full channel refused is written by whoever sees the
//!   room: the flusher stores the mark **then** tries the write once more; the reader takes its message **then** loads the mark. Whatever the interleaving, the
//!   request is written by the flusher's second try or by the reader's flush. Negative control (must FAIL): `--features fault-pager-mark-load-first`, the reader
//!   loads the mark before it takes the message.
//! * **A death and a wait** (`Registered while alive`, the pager's `OBJ` standing for the mutex): a waiter registers only while the pager is alive; the death
//!   clears `alive`, **then** ends every waiter; a waiter that comes after is refused at its begin. Every waiter is ended or refused, none is left registered.
//!   Negative control (must FAIL): `--features fault-pager-end-before-alive`, the death ends the waiters before it clears `alive`.
//!
//!   RUSTFLAGS="--cfg loom"    cargo test -p kcore --release --test pager_events_loom --target-dir target/loom
//!   RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test pager_events_loom --target-dir target/shuttle
#![cfg(any(loom, shuttle))]

use kcore::aspace::VmoRef;
use kcore::handle::HandleTable;
use kcore::ipc;
use kcore::pager::{self, ArenaWaiters};
use std::sync::Arc;

#[cfg(loom)]
use loom::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex,
    },
    thread,
};
#[cfg(shuttle)]
use shuttle::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex,
    },
    thread,
};

/// The negative controls (features of kcore).
const LOAD_FIRST: bool = cfg!(feature = "fault-pager-mark-load-first");
const END_FIRST: bool = cfg!(feature = "fault-pager-end-before-alive");

fn explore(f: impl Fn() + Send + Sync + 'static) {
    #[cfg(loom)]
    {
        let mut b = loom::model::Builder::new();
        b.preemption_bound = Some(3);
        b.check(f);
    }
    #[cfg(shuttle)]
    {
        let f = Arc::new(f);
        let (g, h) = (f.clone(), f.clone());
        shuttle::Runner::new(
            shuttle::scheduler::PctScheduler::new_from_seed(0, 3, 300),
            Default::default(),
        )
        .run(move || h());
        shuttle::check_random(move || f(), 3000);
        shuttle::check_pct(move || g(), 3000, 3);
    }
}

/// The channel as the flusher and the reader see it: whether the queue is full (the room, under the end's lock) and whether the request has been written.
struct Chan {
    full: Mutex<bool>,
    written: AtomicBool,
}

impl Chan {
    /// One write of the request: it is queued if there is room.
    fn try_write(&self) -> bool {
        let full = self.full.lock().unwrap();
        if *full {
            return false;
        }
        self.written.store(true, Ordering::SeqCst);
        true
    }
}

fn model_mark() {
    let mut own = ipc::KOwned::new();
    let mut table = HandleTable::new(16);
    let mut reg = own.cx();
    let (_k, u) = ipc::channel_create(&mut reg, &mut table).unwrap();
    let user = ipc::channel_end_obj(reg.registry(), &table, u).unwrap();
    let shared = reg.shared().clone();
    let chan = Arc::new(Chan {
        full: Mutex::new(true),
        written: AtomicBool::new(false),
    });
    // the flusher (a waiter, or a flush by a read): the write is refused (full), the mark is stored, the write is tried once more
    let flusher = {
        let (shared, chan) = (shared.clone(), chan.clone());
        thread::spawn(move || {
            if !chan.try_write() {
                shared.flush_mark_set(user, 3);
                chan.try_write();
            }
        })
    };
    // the pager's read: it takes a message (the room is made), then looks at the mark, and flushes if it was marked
    let reader = {
        let (shared, chan) = (shared.clone(), chan.clone());
        thread::spawn(move || {
            let mark = if LOAD_FIRST {
                let m = shared.flush_mark_take(user);
                *chan.full.lock().unwrap() = false;
                m
            } else {
                *chan.full.lock().unwrap() = false;
                shared.flush_mark_take(user)
            };
            if mark != 0 {
                assert_eq!(mark, 4, "the pager's slot plus one");
                chan.try_write();
            }
        })
    };
    flusher.join().unwrap();
    reader.join().unwrap();
    assert!(
        chan.written.load(Ordering::SeqCst),
        "the request was left unsent with room in the queue: a lost wake"
    );
    drop(reg);
}

#[test]
fn a_request_refused_for_room_is_written_by_the_flusher_or_the_readers_flush() {
    explore(model_mark);
}

/// The pager's state under its `OBJ`.
struct Pager {
    alive: bool,
    w: ArenaWaiters,
}

fn vmo() -> VmoRef {
    VmoRef { id: 7, uid: 7 }
}

/// A waiter's begin: registered only while the pager is alive, else refused (PEER_CLOSED). Whether it registered.
fn begin(p: &Mutex<Pager>, i: usize) -> bool {
    let mut g = p.lock().unwrap();
    if !g.alive {
        return false;
    }
    pager::link(&mut g.w, i + 1);
    true
}

/// The death: `alive` cleared in one hold of the pager's lock, then every waiter ended (in batches, a hold each).
fn death(p: &Mutex<Pager>) {
    if END_FIRST {
        end_all(p);
        p.lock().unwrap().alive = false;
        return;
    }
    p.lock().unwrap().alive = false;
    end_all(p);
}

fn end_all(p: &Mutex<Pager>) {
    loop {
        let mut out = [0u64; pager::BATCH];
        let n = pager::end_all(
            &mut p.lock().unwrap().w,
            pager::encode(Err(abi::status::Status::PeerClosed)),
            &mut out,
        );
        if n < pager::BATCH {
            return;
        }
    }
}

fn model_death() {
    let mut w = ArenaWaiters::default();
    for t in 1..=2 {
        w.make(t, vmo(), t - 1);
    }
    let p = Arc::new(Mutex::new(Pager { alive: true, w }));
    let waiters: Vec<_> = (0..2)
        .map(|i| {
            let p = p.clone();
            thread::spawn(move || begin(&p, i))
        })
        .collect();
    let d = {
        let p = p.clone();
        thread::spawn(move || death(&p))
    };
    let registered: Vec<bool> = waiters.into_iter().map(|h| h.join().unwrap()).collect();
    d.join().unwrap();
    let g = p.lock().unwrap();
    for (i, reg) in registered.iter().enumerate() {
        if *reg {
            assert_ne!(
                g.w.result(i + 1),
                0,
                "waiter {i} registered and was never ended: it would sleep for ever"
            );
        }
        assert!(!g.w.linked(i + 1), "waiter {i} is left linked");
    }
}

#[test]
fn a_waiter_registers_while_alive_or_is_refused_and_a_death_ends_every_waiter() {
    explore(model_death);
}
