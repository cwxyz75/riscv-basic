//! The collector's lift under shuttle (ORG3, pair P11): the lift is **asked** by any call with one atomic add (`Shared::on_refusal`, `Words::ask_lift`) and
//! **applied** by the collector thread alone, at the start of each unit (`kcore::collect::Boost`), to its own priority. Three requesters (callers refused for
//! want of memory) ask while the collector runs real passes over a real registry; a fourth thread plays a creating call that **helps** (`collector::help`: it
//! runs a unit of the collector's work on its own thread, under the same state).
//!
//! After every interleaving, once the requesters are done and the collector has served what was asked:
//! * the collector's priority is its base, `COLLECTOR_PRIO` (no lift is left on: the flag and the priority cannot drift, because one thread writes both);
//! * the helper's priority (its caller's) is what it was: a helper never sets a priority.
//!
//! Negative controls (each must FAIL): `fault-lift-caller-sets` (a requester sets the collector's priority itself, as the old `lift_in_section` did, so
//! the collector's own lowering and the caller's raise cross and the priority is left up with the flag down) and `fault-lift-help-sets` (a helper's `apply`
//! sets a priority from the helper's thread: its caller's).
//!
//!   RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test collector_lift --target-dir target/shuttle
//!   RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --features fault-lift-caller-sets --test collector_lift --target-dir target/neg-shuttle
//!   RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --features fault-lift-help-sets --test collector_lift --target-dir target/neg-shuttle
#![cfg(shuttle)]

use kcore::collect::{Boost, Role};
use kcore::object::SweepStep;
use kcore::pressure::Level;
use kcore::sync::{AtomicBool, AtomicUsize, Ordering};
use shuttle::{sync::Arc, sync::Mutex, thread};

const COLLECTOR_PRIO: usize = 8;
const LIFTED: usize = 20;
const CALLER_PRIO: usize = 12;

fn model() {
    let mut owned = kcore::ipc::KOwned::new();
    let shared = owned.reg.shared().clone();
    // (what the collector's lock covers: the pass state and the boost; the world's owner)
    let state = Arc::new(Mutex::new((owned, Boost::new())));
    let prio = Arc::new(AtomicUsize::new(COLLECTOR_PRIO));
    let helper_prio = Arc::new(AtomicUsize::new(CALLER_PRIO));
    let done = Arc::new(AtomicBool::new(false));

    let collector = {
        let (shared, state, prio, done) =
            (shared.clone(), state.clone(), prio.clone(), done.clone());
        thread::spawn(move || {
            let mut idle = 0;
            loop {
                let finished = done.load(Ordering::SeqCst);
                {
                    let mut g = state.lock().unwrap();
                    let (o, boost) = &mut *g;
                    boost.apply(Role::Collector, &shared, Level::Normal, &mut |up| {
                        prio.store(if up { LIFTED } else { COLLECTOR_PRIO }, Ordering::SeqCst)
                    });
                    if shared.pass_wanted() {
                        assert!(o.pass_begin());
                        let mut n = 0;
                        while !matches!(o.pass_step(1), SweepStep::Done(_)) {
                            n += 1;
                            assert!(n < 200, "a pass does not end");
                        }
                        // (the end of the unit, in its hold: a lift served by the pass that just ended is lowered before the thread sleeps)
                        boost.apply(Role::Collector, &shared, Level::Normal, &mut |up| {
                            prio.store(if up { LIFTED } else { COLLECTOR_PRIO }, Ordering::SeqCst)
                        });
                        idle = 0;
                        continue;
                    }
                }
                if finished && !shared.pass_wanted() {
                    idle += 1;
                    if idle > 1 {
                        return;
                    }
                }
                thread::yield_now();
            }
        })
    };
    let requesters: Vec<_> = (0..3)
        .map(|_| {
            let (shared, prio) = (shared.clone(), prio.clone());
            thread::spawn(move || {
                shared.note_event();
                let ask = shared.on_refusal();
                if cfg!(feature = "fault-lift-caller-sets") && ask.lift {
                    // (the old way: the caller sets the collector's priority)
                    prio.store(LIFTED, Ordering::SeqCst);
                }
            })
        })
        .collect();
    let helper = {
        let (shared, state, helper_prio) = (shared.clone(), state.clone(), helper_prio.clone());
        thread::spawn(move || {
            // a creating call's help: one unit's start, on the caller's thread
            let mut g = state.lock().unwrap();
            let (_o, boost) = &mut *g;
            boost.apply(Role::Helper, &shared, Level::Normal, &mut |up| {
                helper_prio.store(if up { LIFTED } else { COLLECTOR_PRIO }, Ordering::SeqCst)
            });
        })
    };
    for r in requesters {
        r.join().unwrap();
    }
    helper.join().unwrap();
    done.store(true, Ordering::SeqCst);
    collector.join().unwrap();
    assert_eq!(
        helper_prio.load(Ordering::SeqCst),
        CALLER_PRIO,
        "a helper set its caller's priority"
    );
    assert!(!shared.pass_wanted(), "a request was left unserved");
    // (no further unit: the kernel's thread lowers a lift in the hold of the unit that served it, before it sleeps)
    assert_eq!(
        prio.load(Ordering::SeqCst),
        COLLECTOR_PRIO,
        "the collector's priority did not return to its base"
    );
}

#[test]
fn three_requesters_and_the_collector_leave_its_priority_at_the_base_and_a_helper_sets_none() {
    for &seed in KNOWN {
        shuttle::check_random_with_seed(model, seed, 1);
    }
    shuttle::check_pct(model, 3000, 3);
    shuttle::check_random(model, 3000);
}

/// T346 (OD160): schedules known to show the controls, each a "failing seed" a run with the fault printed: two for `fault-lift-caller-sets`, then two for
/// `fault-lift-help-sets`.
const KNOWN: &[u64] = &[
    2642504880940527079,
    10470616175303268878,
    13165117651755596455,
    1843669056233649847,
];

/// A lift asked while a pass runs with no event since it began has no pass to hurry: the pass's end serves it, and it does not lift the next pass.
#[test]
fn a_lift_asked_with_nothing_to_hurry_is_not_left_pending() {
    shuttle::check_random(stale_lift, 1);
}

fn stale_lift() {
    let mut o = kcore::ipc::KOwned::new();
    let shared = o.reg.shared().clone();
    shared.note_event();
    assert!(o.pass_begin());
    // (a refusal now: a pass runs, no event since it began: the ask is made, no pass is asked for)
    let ask = shared.on_refusal();
    assert!(ask.lift && !ask.wake);
    let mut n = 0;
    while !matches!(o.pass_step(1), SweepStep::Done(_)) {
        n += 1;
        assert!(n < 200);
    }
    assert!(
        !shared.lift_wanted(Level::Normal),
        "a stale lift would boost the next, unrelated pass"
    );
}
