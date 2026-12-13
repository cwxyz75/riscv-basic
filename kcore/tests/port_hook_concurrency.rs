//! IPF2: a port's concurrency limit and its scheduler hook under the concurrency checkers (`kcore::portwait`), and a waiter's refile racing its own
//! leave against the real registry.
//!
//! **The hook racing an arrival.** A port has a limit of 1, its one running thread is about to block, and one waiter is filed. A packet arrives on
//! another hart. The arrival queues under `PORTQ` and then reads the running count; the hook lowers the running count and then reads the port's hints:
//! a store-then-load on each side, so each has a `SeqCst` fence between its two accesses. Whatever the schedule, once both are done (and the drain the
//! hook asked for has run), the waiter has been woken: ready work with room, a waiter and nobody woken never happens.
//!
//! Negative controls (each must fail it): `fault-port-hook-no-fence` (the hook reads the hints with no fence after its decrement; loom only, shuttle is
//! sequentially consistent), `fault-port-hook-late-count` (the hook lowers the count after it has looked for room), and the harness's own
//! `IPF2_WAKE_UNDER_RQ=1` (the hook makes the wake itself, under the run-queue lock, which the wake by id takes again: the checkers find the deadlock).
//!
//!   RUSTFLAGS="--cfg loom"    cargo test -p kcore --release --test port_hook_concurrency
//!   RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test port_hook_concurrency
#![cfg(any(loom, shuttle))]

use kcore::object::ObjId;
use kcore::portwait::{self, Assoc, PortGate, PortGates, PortHooks, WaiterSet};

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

const GEN: u64 = 3;

/// One port's gate, at index 0 (`PortHooks` owns an `std` `Arc`: the gate itself holds the checker's atomics).
struct One(PortGate);

impl PortGates for One {
    fn with_gate(&self, _index: u32, f: &mut dyn FnMut(&PortGate)) {
        f(&self.0)
    }
}

/// What `PORTQ` covers.
struct PortState {
    ready: usize,
    inflight: u32,
    waiting: usize,
    woken: usize,
}

impl WaiterSet for Waiters<'_> {
    fn is_empty(&self) -> bool {
        *self.waiting == 0
    }
    fn wake_best(&mut self) -> bool {
        if *self.waiting == 0 {
            return false;
        }
        *self.waiting -= 1;
        *self.woken += 1;
        true
    }
}

struct Waiters<'a> {
    waiting: &'a mut usize,
    woken: &'a mut usize,
}

struct World {
    one: std::sync::Arc<One>,
    hooks: PortHooks,
    portq: Mutex<PortState>,
    rq: Mutex<()>,
    assoc: Assoc,
}

fn wake_rule(w: &World, s: &mut PortState) {
    let PortState {
        ready,
        inflight,
        waiting,
        woken,
    } = s;
    portwait::wake_waiters(
        Some((&w.one.0, GEN)),
        *ready,
        inflight,
        &mut Waiters { waiting, woken },
    );
}

/// The rule under `PORTQ`, then, with no port lock held, the wake by id of whoever it woke, which takes that thread's run-queue lock.
fn rule_then_wake(w: &World, change: impl FnOnce(&mut PortState)) {
    let woke = {
        let mut s = w.portq.lock().unwrap();
        change(&mut s);
        let before = s.woken;
        wake_rule(w, &mut s);
        s.woken > before
    };
    if woke {
        let _rq = w.rq.lock().unwrap();
    }
}

/// The drain, after the switch.
fn drain(w: &World) {
    while w.hooks.take_marked(0).is_some() {
        rule_then_wake(w, |_| {});
    }
}

fn racing_block_and_arrival() {
    let one = std::sync::Arc::new(One(PortGate::new()));
    one.0.reset(GEN, 1);
    let hooks = PortHooks::new(one.clone(), 1);
    let assoc = Assoc::new();
    assert!(one.0.reserve(GEN), "the running thread takes the one unit");
    assoc.join(ObjId::for_model(0, GEN));
    let w = Arc::new(World {
        one,
        hooks,
        portq: Mutex::new(PortState {
            ready: 0,
            inflight: 0,
            waiting: 1,
            woken: 0,
        }),
        rq: Mutex::new(()),
        assoc,
    });
    // (the waiter's filing: its hints published under `PORTQ`)
    {
        let mut s = w.portq.lock().unwrap();
        wake_rule(&w, &mut s);
        assert_eq!(s.woken, 0, "nothing to do yet");
    }
    let under_rq = std::env::var_os("IPF2_WAKE_UNDER_RQ").is_some();
    let blocker = {
        let w = w.clone();
        thread::spawn(move || {
            {
                let _rq = w.rq.lock().unwrap();
                w.hooks.blocked(0, &w.assoc);
                if under_rq {
                    // (negative control: the wake made where the mark is made, under the run-queue lock)
                    drain(&w);
                }
            }
            // the drain, after the switch, with no lock held
            drain(&w);
        })
    };
    let arrival = {
        let w = w.clone();
        thread::spawn(move || rule_then_wake(&w, |s| s.ready += 1))
    };
    blocker.join().unwrap();
    arrival.join().unwrap();
    let s = w.portq.lock().unwrap();
    assert_eq!(
        s.woken,
        1,
        "ready work, room, a waiter and nobody woken (running {})",
        w.one.0.running()
    );
}

#[cfg(loom)]
#[test]
fn a_block_racing_an_arrival_wakes_the_waiter() {
    loom::model(racing_block_and_arrival);
}

#[cfg(shuttle)]
#[test]
fn a_block_racing_an_arrival_wakes_the_waiter() {
    shuttle::check_random(racing_block_and_arrival, 20_000);
}

// ---------------------------------------------------------------- a refile against the waiter's own leave

mod refile {
    use super::thread;
    use abi::signals;
    use kcore::handle::HandleTable;
    use kcore::ipc::{self, KObj};
    use kcore::job::{JobId, Jobs, Limits, Payer};
    use kcore::object::Shared;
    use kcore::observe::{Answer, ObsKind, Via, View};
    use kcore::timer::TimerSet;

    /// `f` on a view of its own, as a hart's hot call has one.
    fn on<R>(shared: &Shared<KObj>, f: impl FnOnce(&mut View<'_, KObj>) -> R) -> R {
        let timers = TimerSet::new();
        let mut ans = Answer::new();
        ans.fit(shared).unwrap();
        let mut view = View::new(shared, &timers, &mut ans);
        f(&mut view)
    }

    /// The waiter gives its wait up (`PORTQ`) and waits on an event instead (the event's lock), on one hart; another, which changed its priority,
    /// refiles it. The record must be on the event's list at the end and on no bucket of the port, and the audit holds: the refile never touched it
    /// after its owner unlinked it.
    fn refile_against_leave() {
        let mut jobs = Jobs::new();
        let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
        let mut reg = ipc::KOwned::new();
        reg.cx().obs_enable().unwrap();
        let mut table = HandleTable::new(16);
        let (port, event) = {
            let mut q = ipc::Quota::new(&mut jobs, Payer::unpoliced(job));
            let port = ipc::port_create_in(&mut reg.cx(), &mut table, &mut q).unwrap();
            let event = ipc::event_create_in(&mut reg.cx(), &mut table, &mut q).unwrap();
            (port, event)
        };
        let po = table.get(port).unwrap().obj;
        let eo = table.get(event).unwrap().obj;
        reg.cx().obs_admit(1).unwrap();
        let rec = reg.reg.obs_rec_of(1).unwrap();
        let shared = reg.reg.shared().clone();
        assert!(on(&shared, |v| v
            .port_waiter_register(rec, po, Via::NONE, || 10)
            .unwrap()));
        let refiler = {
            let shared = shared.clone();
            thread::spawn(move || on(&shared, |v| v.port_refile(rec, || 20)))
        };
        let owner = {
            let shared = shared.clone();
            thread::spawn(move || {
                on(&shared, |v| {
                    v.forget(rec);
                    assert!(v
                        .register(rec, eo, ObsKind::Mask(signals::SIGNALED), Via::NONE)
                        .unwrap());
                })
            })
        };
        refiler.join().unwrap();
        owner.join().unwrap();
        reg.reg.obs_audit().unwrap();
    }

    #[cfg(loom)]
    #[test]
    fn a_refile_never_touches_a_record_its_owner_unlinked() {
        loom::model(refile_against_leave);
    }

    #[cfg(shuttle)]
    #[test]
    fn a_refile_never_touches_a_record_its_owner_unlinked() {
        shuttle::check_random(refile_against_leave, 5_000);
    }
}
