//! The observer protocol under the concurrency checkers (W-SPEC amendment of 2026-12-04, items 2 and 5; INVARIANTS PK1 per object): a **register**
//! against a **mutate** against a **close**, with no lost wake.
//!
//! The real `kcore` registry (observers, stored words, `object_signal`, `HandleTable::close`) sits under one mutex, the object lock, and the real
//! `Park` word with a run-queue lock and a condition variable stands for the scheduler, as in `park_concurrency`. Two waiters: waiter 0 waits for
//! a bit of an event through one handle, and ends when the bit is set; waiter 1 waits for another bit that nobody sets, through a second handle to
//! the same event, and ends only when that handle is removed (a close wakes the observers registered through it and no others). A mutator sets the
//! bit (its section stores the word and collects the thread ids to wake; the wakes are made after the lock is let go), a closer closes the second
//! handle. PK1: no waiter is left blocked once the mutator and the closer have finished, whatever the interleaving; every wait ends.
//!
//! The negative controls, each of which the checkers must catch: the waiter registers in a section of its own after the check (and without
//! preparing), so a mutation between them is missed; the mutator decides whom to wake **outside its section**, from the lists, which the section
//! has already emptied.
//!   RUSTFLAGS="--cfg loom"    cargo test -p kcore --release --test observer_concurrency
//!   RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test observer_concurrency
#![cfg(any(loom, shuttle))]

use abi::rights::Rights;
use abi::Handle;
use kcore::handle::HandleTable;
use kcore::ipc::{event_create, hot, object_signal, Kobjs};
use kcore::object::ObjId;
use kcore::observe::{Answer, Notify, ObsKind, Via, View};
use kcore::park::Park;
use kcore::sync::{AtomicU32, Ordering};

#[cfg(loom)]
use loom::{
    sync::{Arc, Condvar, Mutex},
    thread,
};
#[cfg(shuttle)]
use shuttle::{
    sync::{Arc, Condvar, Mutex},
    thread,
};

#[derive(Clone, Copy, PartialEq, Debug)]
enum Variant {
    Right,
    /// Negative control 1: the waiter checks in one section, and registers in another, without preparing.
    RegisterAfterTheCheck,
    /// Negative control 2: the mutator decides whom to wake after its section, from what the lists hold then.
    WakeFromTheListsAfterTheSection,
}

const RUNNING: u32 = 0;
const BLOCKED: u32 = 1;
const RUNNABLE: u32 = 2;

const BIT_SET: u32 = 1 << 24;
const BIT_NEVER: u32 = 1 << 25;

struct Waiter {
    park: Park,
    state: AtomicU32,
}

/// What the object lock covers.
struct Objects {
    reg: kcore::ipc::KOwned,
    table: HandleTable,
    event: ObjId,
    h: [Handle; 2],
}

struct World {
    w: [Waiter; 2],
    objs: Mutex<Objects>,
    rq: Mutex<()>,
    switched: Condvar,
    /// The threads that change things (the mutator and the closer) that have finished their last wake.
    done: AtomicU32,
    v: Variant,
}

const CHANGERS: u32 = 2;

fn via(o: &Objects, i: usize) -> Via {
    Via {
        table: o.table.id(),
        handle: o.h[i].0,
    }
}

/// Does waiter `i`'s wait have to end (its predicate, under the object lock)? Waiter 0: the bit is set. Waiter 1: its handle is gone.
fn ended(o: &Objects, i: usize) -> bool {
    if i == 0 {
        o.reg
            .stored_signals(o.event)
            .is_some_and(|s| s & BIT_SET != 0)
    } else {
        o.table.get(o.h[1]).is_err()
    }
}

fn waiter(w: Arc<World>, i: usize) {
    let tid = i as u64 + 1;
    let mask = if i == 0 { BIT_SET } else { BIT_NEVER };
    let t = &w.w[i];
    loop {
        // the check and the registration, in one section (PK1 per object): prepare first, so a wake that follows the registration counts
        if w.v == Variant::RegisterAfterTheCheck {
            {
                let g = w.objs.lock().unwrap();
                if ended(&g, i) {
                    return;
                }
            }
            thread::yield_now();
            let g = w.objs.lock().unwrap();
            t.park.prepare();
            let mut g = g;
            let v = via(&g, i);
            let ev = g.event;
            let _ = g
                .reg
                .cx()
                .obs_register(tid, ev, ObsKind::Mask(mask), v)
                .unwrap();
        } else {
            let mut g = w.objs.lock().unwrap();
            if ended(&g, i) {
                return;
            }
            t.park.prepare();
            let v = via(&g, i);
            let ev = g.event;
            assert!(g
                .reg
                .cx()
                .obs_register(tid, ev, ObsKind::Mask(mask), v)
                .unwrap());
        }
        // (the lock is let go: the thread goes to sleep) steps 6 to 8
        let blocked = {
            let _g = w.rq.lock().unwrap();
            if t.park.take_notified() {
                false
            } else {
                thread::yield_now();
                t.state.store(BLOCKED, Ordering::SeqCst);
                true
            }
        };
        if blocked {
            let mut g = w.rq.lock().unwrap();
            while t.state.load(Ordering::SeqCst) == BLOCKED {
                assert!(
                    w.done.load(Ordering::SeqCst) < CHANGERS,
                    "PK1: a wake after the registration was lost (waiter {i})"
                );
                g = w.switched.wait(g).unwrap();
            }
            t.state.store(RUNNING, Ordering::SeqCst);
        }
        // the wait ended (or was woken for nothing): leave the list if still in it, and look again
        t.park.cancel();
        w.objs.lock().unwrap().reg.cx().obs_forget(tid);
    }
}

/// Steps c and d for the threads a section named, after its locks were let go.
fn wake(w: &World, ids: &[u64]) {
    for &tid in ids {
        let i = tid as usize - 1;
        if w.w[i].park.notify() {
            let _g = w.rq.lock().unwrap();
            if w.w[i].state.load(Ordering::SeqCst) == BLOCKED {
                w.w[i].state.store(RUNNABLE, Ordering::SeqCst);
                w.switched.notify_all();
            }
        }
    }
}

fn finished(w: &World) {
    let _g = w.rq.lock().unwrap();
    w.done.fetch_add(1, Ordering::SeqCst);
    w.switched.notify_all();
}

/// Take what the section collected, in the section (the value leaves with it; the wakes are made, and the answer given back, later).
fn answer(o: &mut Objects) -> Notify {
    o.reg.cx().take_notify()
}

/// After the section: wake the threads the answer names, then give the answer back in a section of its own (another changer may have run between).
fn act(w: &World, n: Notify) {
    let ids: Vec<u64> = n.threads.iter().copied().collect();
    wake(w, &ids);
    let mut g = w.objs.lock().unwrap();
    g.reg.cx().recycle_notify(n);
    assert_eq!(g.reg.obs_lost(), 0, "a wake found no room in the answer");
}

fn mutator(w: Arc<World>) {
    if w.v == Variant::WakeFromTheListsAfterTheSection {
        {
            let mut g = w.objs.lock().unwrap();
            let Objects { reg, table, h, .. } = &mut *g;
            object_signal(&mut reg.cx(), table, h[0], 0, BIT_SET).unwrap();
            // (the answer is dropped with the section)
            let n = answer(&mut g);
            g.reg.cx().recycle_notify(n);
        }
        thread::yield_now();
        // the wake is decided from what is still listed, after the section: the section took the waiter off its list
        let ids: Vec<u64> = {
            let g = w.objs.lock().unwrap();
            (1..=2u64)
                .filter(|&t| {
                    g.reg
                        .obs_registration(t)
                        .is_some_and(|(_, k, _)| k == ObsKind::Mask(BIT_SET))
                })
                .collect()
        };
        wake(&w, &ids);
    } else {
        let n = {
            let mut g = w.objs.lock().unwrap();
            let Objects { reg, table, h, .. } = &mut *g;
            object_signal(&mut reg.cx(), table, h[0], 0, BIT_SET).unwrap();
            answer(&mut g)
        };
        act(&w, n);
    }
    finished(&w);
}

fn closer(w: Arc<World>) {
    let n = {
        let mut g = w.objs.lock().unwrap();
        let Objects { reg, table, h, .. } = &mut *g;
        table.close(&mut reg.cx(), h[1]).unwrap();
        answer(&mut g)
    };
    act(&w, n);
    finished(&w);
}

fn model(v: Variant) {
    let mut reg = kcore::ipc::KOwned::new();
    reg.cx().obs_enable().unwrap();
    let mut table = HandleTable::new(8);
    let h0 = event_create(&mut reg.cx(), &mut table).unwrap();
    let h1 = table.duplicate(&mut reg.cx(), h0, Rights::SAME).unwrap();
    let event = table.get(h0).unwrap().obj;
    reg.cx().obs_admit(1).unwrap();
    reg.cx().obs_admit(2).unwrap();
    let w = Arc::new(World {
        w: [
            Waiter {
                park: Park::new(),
                state: AtomicU32::new(RUNNING),
            },
            Waiter {
                park: Park::new(),
                state: AtomicU32::new(RUNNING),
            },
        ],
        objs: Mutex::new(Objects {
            reg,
            table,
            event,
            h: [h0, h1],
        }),
        rq: Mutex::new(()),
        switched: Condvar::new(),
        done: AtomicU32::new(0),
        v,
    });
    let mut ts = Vec::new();
    for i in 0..2 {
        let w = w.clone();
        ts.push(thread::spawn(move || waiter(w, i)));
    }
    {
        let w = w.clone();
        ts.push(thread::spawn(move || mutator(w)));
    }
    {
        let w = w.clone();
        ts.push(thread::spawn(move || closer(w)));
    }
    for t in ts {
        t.join().unwrap();
    }
    for (i, t) in w.w.iter().enumerate() {
        assert_eq!(
            t.state.load(Ordering::SeqCst),
            RUNNING,
            "PK1: waiter {i} was left blocked"
        );
    }
    let g = w.objs.lock().unwrap();
    g.reg.obs_audit().unwrap();
    assert_eq!(g.reg.obs_len(), 0, "every wait ended and left its list");
}

fn explore(v: Variant) {
    #[cfg(loom)]
    {
        // (four threads and the main one, loom's limit of five: exhaustive up to two preemptions)
        let mut b = loom::model::Builder::new();
        b.preemption_bound = Some(2);
        b.check(move || model(v));
    }
    #[cfg(shuttle)]
    shuttle::check_random(move || model(v), 3000);
}

/// The variant is caught for the reason claimed: the panic is the PK1 assertion.
fn is_caught(v: Variant) -> bool {
    match std::panic::catch_unwind(move || explore(v)) {
        Ok(()) => false,
        Err(payload) => {
            let msg = payload
                .downcast_ref::<String>()
                .cloned()
                .or_else(|| payload.downcast_ref::<&str>().map(|s| s.to_string()))
                .unwrap_or_default();
            msg.contains("PK1")
        }
    }
}

#[test]
fn register_mutate_and_close_lose_no_wake() {
    explore(Variant::Right);
}

#[test]
fn registering_in_a_section_after_the_check_is_caught() {
    assert!(is_caught(Variant::RegisterAfterTheCheck));
}

#[test]
fn deciding_the_wake_outside_the_section_is_caught() {
    assert!(is_caught(Variant::WakeFromTheListsAfterTheSection));
}

// ---- ORG2 (K22, pair P14): admission is one compare-and-swap on a stack of free records, with no lock and no map ----

/// Four threads admit and retire in a loop over a table of three records (so the stack is empty now and then and the same record is popped and pushed
/// back while another pop is under way: the ABA the stack's tag stops). No record is held by two threads at once, the count of admitted threads ends at 0, and
/// every record is back on the stack.
#[cfg(shuttle)]
fn admit_model() {
    let mut reg = kcore::ipc::KOwned::new();
    let shared = reg.shared().clone();
    // (the table the checker sees: the first three records only, the others held out of play by the test)
    let spare: Vec<u32> = (3..shared.recs().capacity() as u32)
        .map(|_| shared.recs().pop_free().unwrap())
        .collect();
    assert!(!spare.is_empty());
    let held = Arc::new(Mutex::new(std::collections::BTreeSet::new()));
    let mut ts = Vec::new();
    for tid in 0..4u64 {
        let shared = shared.clone();
        let held = held.clone();
        ts.push(thread::spawn(move || {
            for _ in 0..2 {
                let rec = loop {
                    match shared.obs_admit(tid) {
                        Ok(r) => break r,
                        Err(_) => thread::yield_now(),
                    }
                };
                assert!(
                    held.lock().unwrap().insert(rec),
                    "record {rec} handed out to two threads at once"
                );
                assert_eq!(shared.recs().thread(rec), Some(tid));
                thread::yield_now();
                assert!(held.lock().unwrap().remove(&rec));
                shared.obs_retire(rec);
            }
        }));
    }
    for t in ts {
        t.join().unwrap();
    }
    for r in spare {
        shared.recs().push_free(r);
    }
    assert_eq!(
        shared.obs_counters().room().0,
        0,
        "every thread was retired"
    );
    assert_eq!(
        shared.recs().free_len(),
        shared.recs().capacity(),
        "every record is back on the stack, once"
    );
}

#[cfg(shuttle)]
#[test]
fn admission_hands_out_no_record_twice() {
    shuttle::check_random(admit_model, 5000);
}

// ---- WN1: two answers and one record; the chain of a wake past an answer's room ----

/// Threads 1 and 2 wait for a bit of an event, and a first section matches both into an answer with no room: both records on its chain. Then, side by
/// side, that answer's owner drains it, while a second section registers thread 1 again and matches it into an answer of its own. Whatever the order:
/// thread 2 is woken exactly once (the chain is not cut), and a wake of thread 1 is made that sees what the second section wrote before its match (the
/// wake of the record's chain owner comes after its clear of the flag, so after a match that found the flag set). The negative control
/// `fault-wake-chain-no-flag` (the second append takes the record off the first chain's link) loses thread 2.
fn chain_model() {
    let mut reg = kcore::ipc::KOwned::new();
    reg.cx().obs_enable().unwrap();
    let mut table = HandleTable::new(8);
    let h = event_create(&mut reg.cx(), &mut table).unwrap();
    let event = table.get(h).unwrap().obj;
    let via = Via {
        table: table.id(),
        handle: h.0,
    };
    for t in [1, 2] {
        reg.cx().obs_admit(t).unwrap();
        assert!(reg
            .cx()
            .obs_register(t, event, ObsKind::Mask(BIT_SET), via)
            .unwrap());
    }
    let shared = reg.shared().clone();
    let mut first = Answer::with_room(0, 0).unwrap();
    {
        let mut v = View::new(&shared, &reg.reg.timers, &mut first);
        hot::object_signal(&mut v, &table, h, 0, BIT_SET).unwrap();
    }
    let objs = Arc::new(Mutex::new((reg, table)));
    // (written in the second section before its match: a wake that follows the match must see it)
    let second_matched = Arc::new(AtomicU32::new(0));
    // (per thread: the wakes made, and the wakes that saw the second section's word)
    let woken: Arc<[[AtomicU32; 2]; 2]> = Arc::default();

    let deliver = |ans: &mut Answer,
                   shared: &kcore::object::Shared<kcore::ipc::KObj>,
                   seen: &AtomicU32,
                   woken: &[[AtomicU32; 2]; 2]| {
        ans.drain_wakes(shared.recs(), &mut |t| {
            let w = &woken[t as usize - 1];
            w[0].fetch_add(1, Ordering::Relaxed);
            w[1].fetch_add(seen.load(Ordering::Relaxed), Ordering::Relaxed);
        });
    };

    let drainer = {
        let (shared, seen, woken) = (shared.clone(), second_matched.clone(), woken.clone());
        thread::spawn(move || deliver(&mut first, &shared, &seen, &woken))
    };
    let signaller = {
        let (shared, seen, woken) = (shared.clone(), second_matched.clone(), woken.clone());
        thread::spawn(move || {
            let mut second = Answer::with_room(0, 0).unwrap();
            {
                let mut g = objs.lock().unwrap();
                let (reg, table) = &mut *g;
                {
                    let mut v = View::new(&shared, &reg.reg.timers, &mut second);
                    hot::object_signal(&mut v, table, h, BIT_SET, 0).unwrap();
                }
                assert!(reg
                    .cx()
                    .obs_register(1, event, ObsKind::Mask(BIT_SET), via)
                    .unwrap());
                seen.store(1, Ordering::Relaxed);
                let mut v = View::new(&shared, &reg.reg.timers, &mut second);
                hot::object_signal(&mut v, table, h, 0, BIT_SET).unwrap();
            }
            deliver(&mut second, &shared, &seen, &woken);
        })
    };
    drainer.join().unwrap();
    signaller.join().unwrap();
    assert_eq!(
        woken[1][0].load(Ordering::Relaxed),
        1,
        "the chain lost or repeated thread 2's wake"
    );
    assert!(
        woken[0][1].load(Ordering::Relaxed) >= 1,
        "no wake of thread 1 follows its second match"
    );
    let rec = |t| shared.recs().wake_queued(t);
    assert!(
        (0..shared.recs().capacity() as u32).all(|i| !rec(i)),
        "a record was left on a chain"
    );
}

#[test]
fn a_record_matched_again_while_its_chain_drains_loses_no_wake() {
    #[cfg(loom)]
    loom::model(chain_model);
    #[cfg(shuttle)]
    // (PCT: the fault needs the drain held back for the whole of the second section, which a uniform choice of the next step almost never does)
    shuttle::check_pct(chain_model, 3000, 3);
}
