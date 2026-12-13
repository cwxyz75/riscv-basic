//! TTB2: the donation graph with a lock per thread under loom and shuttle. Edges are made under two node locks, chains walked one lock at a time, so the
//! interleavings that matter are: makers of a ring and of a chain over eight (publish, then check: none survives), makers in opposite directions (two locks, ascending: no
//! deadlock), and a walk that crosses an edge that ends meanwhile (the generation it saw: no contribution that no edge owns). At the end of each the audit
//! (DN1 to DN3, from scratch) holds. Run with
//!   RUSTFLAGS="--cfg loom"    cargo test -p kcore --release --features std-cells --test donate_concurrency
//!   RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --features std-cells --test donate_concurrency
//! The negative controls (`fault-donate-check-first`, `fault-donate-no-revalidate`, `fault-donate-pair-unordered`) must fail it (`make os-models`).
#![cfg(any(loom, shuttle))]

use kcore::donate::{self, host::HostGraph, Kind};

#[cfg(loom)]
use loom::{sync::Arc, thread};
#[cfg(shuttle)]
use shuttle::{sync::Arc, thread};

fn graph(prios: &[u8]) -> HostGraph {
    let mut g = HostGraph::new();
    for (i, &p) in prios.iter().enumerate() {
        g.add(i as u64 + 1, p);
    }
    g
}

/// Three makers of A to B, B to C and C to A: whatever the order, no ring is left, at most two edges stand, and every priority is its donors' maximum.
fn ring_makers() {
    let g = Arc::new(graph(&[10, 20, 30]));
    let hs: Vec<_> = [(1u64, 2u64), (2, 3), (3, 1)]
        .into_iter()
        .map(|e| {
            let g = g.clone();
            thread::spawn(move || donate::donate(&*g, e, Kind::Call, &mut |_| {}).is_ok())
        })
        .collect();
    let made = hs
        .into_iter()
        .map(|h| h.join().unwrap())
        .filter(|&m| m)
        .count();
    assert!(made <= 2, "a ring of three edges stands");
    g.audit().unwrap();
}

/// A chain of seven edges stands (eight threads), and two makers race to lengthen it at its two ends: each edge alone makes a chain of eight, both make nine. Whatever
/// the order, no chain over eight stands (the audit), and at most one of the two edges does.
fn chain_makers_over_eight() {
    let g = graph(&[10, 11, 12, 13, 14, 15, 16, 17, 18, 19]);
    for t in 1..8u64 {
        donate::donate(&g, (t, t + 1), Kind::Call, &mut |_| {}).unwrap();
    }
    let g = Arc::new(g);
    let (g1, g2) = (g.clone(), g.clone());
    let a = thread::spawn(move || donate::donate(&*g1, (9, 1), Kind::Call, &mut |_| {}).is_ok());
    let b = thread::spawn(move || donate::donate(&*g2, (8, 10), Kind::Call, &mut |_| {}).is_ok());
    let (a, b) = (a.join().unwrap(), b.join().unwrap());
    assert!(!(a && b), "a chain of nine edges stands");
    g.audit().unwrap();
}

/// Two makers in opposite directions: the locks are taken in ascending order, so neither waits for the other for ever; no cycle is left.
fn opposite_makers() {
    let g = Arc::new(graph(&[10, 20]));
    let (g1, g2) = (g.clone(), g.clone());
    let a = thread::spawn(move || donate::donate(&*g1, (1, 2), Kind::Call, &mut |_| {}).is_ok());
    let b = thread::spawn(move || donate::donate(&*g2, (2, 1), Kind::Fence, &mut |_| {}).is_ok());
    let (a, b) = (a.join().unwrap(), b.join().unwrap());
    assert!(!(a && b), "both directions stand");
    g.audit().unwrap();
}

/// A donor to the head of a chain 2 to 3 to 4 while the middle edge ends and the head's base changes: a walk that crosses an edge that has ended must not
/// carry anything over it (the generation it saw is not the edge's now).
fn walk_crosses_an_ending_edge() {
    let mut g = graph(&[50, 5, 6, 7]);
    // the chain 2 -> 3 -> 4 stands before the threads start
    donate::donate(&g, (2, 3), Kind::Call, &mut |_| {}).unwrap();
    donate::donate(&g, (3, 4), Kind::Call, &mut |_| {}).unwrap();
    let g = Arc::new(g);
    let (g1, g2, g3) = (g.clone(), g.clone(), g.clone());
    let maker = thread::spawn(move || {
        donate::donate(&*g1, (1, 2), Kind::Call, &mut |_| {}).unwrap();
    });
    let ender = thread::spawn(move || donate::revoke(&*g2, 3, &mut |_| {}));
    let setter = thread::spawn(move || donate::set_base(&*g3, 2, 9, &mut |_| {}));
    maker.join().unwrap();
    ender.join().unwrap();
    setter.join().unwrap();
    g.audit().unwrap();
}

/// A thread leaves while a donor makes an edge to it and another ends one: the node's edges all lapse, none is left to or from it.
fn a_thread_leaves_while_edges_are_made() {
    let g = Arc::new(graph(&[10, 20, 30]));
    let (g1, g2) = (g.clone(), g.clone());
    let maker = thread::spawn(move || {
        let _ = donate::donate(&*g1, (3, 2), Kind::Call, &mut |_| {});
    });
    let leaver = thread::spawn(move || donate::gone(&*g2, 2, &mut |_| {}));
    maker.join().unwrap();
    leaver.join().unwrap();
    // (a donor that won the race to the edge is ended by the leaver's own search for its donors)
    g.audit().unwrap();
    assert_eq!(
        donate::target(&*g, 3),
        None,
        "no edge to a thread that left"
    );
}

/// IPF1 (DC1): the server lends **after** its read's section, with no object lock, so the lend races the end of the caller's call (the reply taken, or the
/// deadline passed): no edge survives the call's end, whichever comes first.
fn a_lend_races_the_end_of_the_call() {
    let g = Arc::new(graph(&[10, 20]));
    donate::call_begin(&*g, 1, 7);
    let (g1, g2) = (g.clone(), g.clone());
    let reader = thread::spawn(move || {
        let _ = donate::donate_for_call(&*g1, (1, 7), 2, &mut |_| {});
    });
    let caller = thread::spawn(move || donate::call_end(&*g2, 1, &mut |_| {}));
    reader.join().unwrap();
    caller.join().unwrap();
    assert_eq!(donate::target(&*g, 1), None, "an edge outlives its call");
    g.audit().unwrap();
}

/// The same against a caller that is killed in its call: its end of the call, then the thread's own leaving.
fn a_lend_races_the_callers_kill() {
    let g = Arc::new(graph(&[10, 20]));
    donate::call_begin(&*g, 1, 7);
    let (g1, g2) = (g.clone(), g.clone());
    let reader = thread::spawn(move || {
        let _ = donate::donate_for_call(&*g1, (1, 7), 2, &mut |_| {});
    });
    let killed = thread::spawn(move || {
        donate::call_end(&*g2, 1, &mut |_| {});
        donate::gone(&*g2, 1, &mut |_| {});
    });
    reader.join().unwrap();
    killed.join().unwrap();
    assert_eq!(donate::target(&*g, 1), None, "an edge outlives its thread");
    g.audit().unwrap();
}

#[cfg(loom)]
fn model(f: fn()) {
    let mut b = loom::model::Builder::new();
    b.preemption_bound = Some(3);
    b.check(f);
}

#[cfg(loom)]
#[test]
fn loom_a_lend_races_the_end_of_the_call() {
    model(a_lend_races_the_end_of_the_call);
}
#[cfg(loom)]
#[test]
fn loom_a_lend_races_the_callers_kill() {
    model(a_lend_races_the_callers_kill);
}
#[cfg(loom)]
#[test]
fn loom_ring_makers() {
    model(ring_makers);
}
#[cfg(loom)]
#[test]
fn loom_chain_makers_over_eight() {
    model(chain_makers_over_eight);
}
#[cfg(loom)]
#[test]
fn loom_opposite_makers() {
    model(opposite_makers);
}
#[cfg(loom)]
#[test]
fn loom_walk_crosses_an_ending_edge() {
    model(walk_crosses_an_ending_edge);
}
#[cfg(loom)]
#[test]
fn loom_a_thread_leaves_while_edges_are_made() {
    model(a_thread_leaves_while_edges_are_made);
}
/// T346 (OD160): schedules known to show a planted fault, run before the random search so that the fault's negative control is caught on every run,
/// not on most. Each seed is one schedule of shuttle's random scheduler: the one it prints as "failing seed" when a run catches the fault, replayed with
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

#[cfg(shuttle)]
#[test]
fn shuttle_a_lend_races_the_end_of_the_call() {
    shuttle::check_random(a_lend_races_the_end_of_the_call, 5000);
}
#[cfg(shuttle)]
#[test]
fn shuttle_a_lend_races_the_callers_kill() {
    shuttle::check_random(a_lend_races_the_callers_kill, 5000);
}
#[cfg(shuttle)]
#[test]
fn shuttle_ring_makers() {
    // (`fault-donate-no-revalidate`, then `fault-donate-pair-unordered`)
    known_schedules(
        ring_makers,
        &[
            16086515028499590857,
            13052628321422180320,
            1430222860755089827,
            1631362768237964170,
        ],
    );
    shuttle::check_random(ring_makers, 5000);
}
#[cfg(shuttle)]
#[test]
fn shuttle_chain_makers_over_eight() {
    shuttle::check_random(chain_makers_over_eight, 5000);
}
#[cfg(shuttle)]
#[test]
fn shuttle_opposite_makers() {
    // (`fault-donate-check-first`)
    known_schedules(opposite_makers, &[4627756765324265497, 1794281040683827726]);
    shuttle::check_random(opposite_makers, 5000);
}
#[cfg(shuttle)]
#[test]
fn shuttle_walk_crosses_an_ending_edge() {
    shuttle::check_random(walk_crosses_an_ending_edge, 5000);
}
#[cfg(shuttle)]
#[test]
fn shuttle_a_thread_leaves_while_edges_are_made() {
    shuttle::check_random(a_thread_leaves_while_edges_are_made, 5000);
}
