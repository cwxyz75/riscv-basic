//! NR3: the chain a supply held off part-way makes, under loom and shuttle: the sleepers of the supply's source `S` lend to the supplier; the supplier, waiting
//! for the holder `H` of its destination `D`, is itself a sleeper of `D` and lends to `H`. The rules are `kcore::fence`'s (the same family's `VMO` lock for both
//! VMOs, the donation graph's own mutex, `VMO` before `PI`).
//!
//! * **`H`** holds `D`: its last section takes the mark down and bumps `D`'s end counter in one hold; its end collects `D`'s sleepers, takes their lends back and
//!   clears the holder.
//! * **The supplier `T`** holds `S` (its mark is up, `T` is `S`'s walker). It looks at `D`: while `H`'s mark is up it joins `D`'s sleepers (look at the counter and
//!   holder and link in one hold, the lend to `H` in the same) and sleeps until woken; woken, it leaves the wait and looks again. When `D` is free it ends its
//!   own hold on `S`: the mark down, the counter bumped, the sleepers of `S` collected, their lends to `T` taken back.
//! * **A sleeper `X` of `S`**: refused while `S`'s mark is up, it joins `S`'s sleepers (lending to `T`) and sleeps until woken.
//!
//! Checked after every run: no sleeper is left linked and none sleeps for ever (a sleeper that is never woken is the failure: the run deadlocks), each was woken
//! at most once and after its join, the lend of `T` to `H` was in place while `T` slept (the chain has its two edges), and every lend made was revoked exactly once.
//! Negative control (must FAIL):
//!   --features fault-chain-supplier-end-skips-collect  a supplier that waited ends its hold on `S` without waking `S`'s sleepers (the `fence::ended` after the wait forgotten)
//!
//!   RUSTFLAGS="--cfg loom"    cargo test -p kcore --release --test fence_chain --target-dir target/loom
//!   RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test fence_chain --target-dir target/shuttle
#![cfg(any(loom, shuttle))]

use kcore::aspace::VmoRef;
use kcore::fence::{self, Sleepers, VecSleepers, BATCH};
use std::collections::HashMap;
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

const S: VmoRef = VmoRef { id: 20, uid: 20 };
const D: VmoRef = VmoRef { id: 21, uid: 21 };
/// Records: `X` (a sleeper of `S`) and `SUP` (the supplier as a sleeper of `D`); their thread ids.
const X: usize = 0;
const SUP: usize = 1;
const TID_X: u64 = 1;
const TID_T: u64 = 50;
const TID_H: u64 = 60;

fn tid(i: usize) -> u64 {
    if i == X {
        TID_X
    } else {
        TID_T
    }
}

struct Hold {
    mark: bool,
    walker: Option<u64>,
    ended: u64,
}

struct Fam {
    s: VecSleepers,
    src: Hold,
    dst: Hold,
    step: u64,
    joined: [u64; 2],
    wakes: [Vec<u64>; 2],
    /// Whether the supplier slept at all, and whether its lend to `H` was in place while it did.
    slept: bool,
    chain_seen: bool,
}

struct Graph {
    edge: HashMap<u64, u64>,
    made: [u32; 2],
    revoked: [u32; 2],
}

struct World {
    fam: Mutex<Fam>,
    /// The sleepers' wait (the thread's sleep): an end that woke some notifies it.
    cv: Condvar,
    graph: Mutex<Graph>,
}

fn world() -> Arc<World> {
    let mut s = VecSleepers::default();
    s.make(TID_X, S);
    s.make(TID_T, D);
    Arc::new(World {
        cv: Condvar::new(),
        fam: Mutex::new(Fam {
            s,
            // (the supply's first batch moved: `S` is marked, `T` its walker; a holder `H` took `D` after it)
            src: Hold {
                mark: true,
                walker: Some(TID_T),
                ended: 0,
            },
            dst: Hold {
                mark: true,
                walker: Some(TID_H),
                ended: 0,
            },
            step: 0,
            joined: [0; 2],
            wakes: [Vec::new(), Vec::new()],
            slept: false,
            chain_seen: false,
        }),
        graph: Mutex::new(Graph {
            edge: HashMap::new(),
            made: [0; 2],
            revoked: [0; 2],
        }),
    })
}

/// The lend of record `i`'s thread to `walker` (the graph's one edge per thread).
fn lend(w: &World, i: usize, walker: u64) -> bool {
    let me = tid(i);
    if walker == me {
        return false;
    }
    let mut g = w.graph.lock().unwrap();
    if g.edge.contains_key(&me) {
        return false;
    }
    g.edge.insert(me, walker);
    g.made[i] += 1;
    true
}

fn rec_of(t: u64) -> usize {
    if t == TID_X {
        X
    } else {
        SUP
    }
}

/// The end's take-back of `t`'s lend to `walker`.
fn unlend(w: &World, t: u64, walker: u64) {
    let mut g = w.graph.lock().unwrap();
    if g.edge.get(&t) == Some(&walker) {
        g.edge.remove(&t);
        g.revoked[rec_of(t)] += 1;
    }
}

fn take_back(w: &World, i: usize) {
    let mut g = w.graph.lock().unwrap();
    if g.edge.remove(&tid(i)).is_some() {
        g.revoked[i] += 1;
    }
}

/// One wait of record `i` on VMO `v` (`which`: its hold): while the hold's mark is up, join (look and link in one hold, the lend in it), then sleep until woken,
/// leave. Whether a wait was made.
fn wait_on(w: &World, i: usize, v: VmoRef) -> bool {
    let seen = {
        let f = w.fam.lock().unwrap();
        let h = if v == S { &f.src } else { &f.dst };
        if !h.mark {
            return false;
        }
        h.ended
    };
    thread::yield_now();
    let joined = {
        let mut f = w.fam.lock().unwrap();
        let (now, holder) = {
            let h = if v == S { &f.src } else { &f.dst };
            (h.ended, h.mark.then_some(h.walker))
        };
        match fence::join(&mut f.s, i, Some((now, holder)), seen) {
            fence::Join::Joined(wk) => {
                f.step += 1;
                f.joined[i] = f.step;
                f.s.reset(i);
                let lent = wk.is_some_and(|wk| lend(w, i, wk));
                f.s.set_lent(i, lent);
                if i == SUP {
                    f.slept = true;
                    f.chain_seen |= lent && wk == Some(TID_H);
                }
                true
            }
            _ => false,
        }
    };
    if !joined {
        return true;
    }
    // (asleep: only an end wakes it; a sleeper never woken blocks for good, which the model checkers report as a deadlock)
    {
        let mut f = w.fam.lock().unwrap();
        while !f.s.woken(i) {
            f = w.cv.wait(f).unwrap();
        }
    }
    leave(w, i);
    true
}

/// The sleeper's leave after a wake: the node an end took off is its own already, only its lend is taken back.
fn leave(w: &World, i: usize) {
    let mut f = w.fam.lock().unwrap();
    let woken = f.s.woken(i);
    let lent = f.s.lent(i);
    fence::leave(&mut f.s, i, woken);
    f.s.set_lent(i, false);
    drop(f);
    if lent {
        take_back(w, i);
    }
}

/// A hold's last section (the mark down, the counter bumped) and its end (the collection of `v`'s sleepers, the lends back, the walker cleared).
fn end_hold(w: &World, v: VmoRef, me: u64, collect: bool) {
    {
        let mut f = w.fam.lock().unwrap();
        let h = if v == S { &mut f.src } else { &mut f.dst };
        h.mark = false;
        h.ended += 1;
    }
    thread::yield_now();
    if collect {
        loop {
            let mut out = [0u64; BATCH];
            let n = {
                let mut f = w.fam.lock().unwrap();
                let before: Vec<bool> = (0..2).map(|i| f.s.woken(i)).collect();
                let n = fence::collect(&mut f.s, &[v], &mut out);
                f.step += 1;
                let step = f.step;
                for (i, b) in before.iter().enumerate() {
                    if !*b && f.s.woken(i) {
                        f.wakes[i].push(step);
                    }
                }
                n
            };
            for &t in &out[..n] {
                unlend(w, t, me);
            }
            if n > 0 {
                w.cv.notify_all();
            }
            if n < BATCH {
                break;
            }
        }
    }
    let mut f = w.fam.lock().unwrap();
    let h = if v == S { &mut f.src } else { &mut f.dst };
    if h.walker == Some(me) && !h.mark {
        h.walker = None;
    }
}

/// The supplier's remaining work: wait for `D`'s holder while one is up, then end its hold on `S`.
fn supplier(w: &World) {
    let mut waited = false;
    while wait_on(w, SUP, D) {
        waited = true;
        // (a wait that found the mark down, or that was woken, looks again: the loop ends when `D` is free)
        if !w.fam.lock().unwrap().dst.mark {
            break;
        }
    }
    let collect = !(cfg!(feature = "fault-chain-supplier-end-skips-collect") && waited);
    end_hold(w, S, TID_T, collect);
}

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

fn check(w: &World) {
    let f = w.fam.lock().unwrap();
    for i in 0..2 {
        assert!(!f.s.linked(i), "record {i} is left linked: a lost wake");
        assert!(f.wakes[i].len() <= 1, "record {i} woken {:?}", f.wakes[i]);
        if let Some(&at) = f.wakes[i].first() {
            assert!(at > f.joined[i], "record {i} woken before its join");
        }
    }
    assert!(!f.src.mark && !f.dst.mark, "a hold was left up");
    if f.slept {
        assert!(
            f.chain_seen,
            "the supplier slept on D's holder without lending to it"
        );
    }
    let g = w.graph.lock().unwrap();
    for i in 0..2 {
        assert_eq!(
            g.made[i], g.revoked[i],
            "record {i}: {} lends made, {} revoked",
            g.made[i], g.revoked[i]
        );
    }
    assert!(g.edge.is_empty(), "a lend outlived its wait: {:?}", g.edge);
}

/// The chain: `X` sleeps on the supply's source, the supplier on its destination's holder, and the holder's end wakes the supplier, whose own end then wakes `X`.
#[test]
fn the_suppliers_sleepers_are_woken_when_the_supplier_waited_for_a_holder() {
    explore(|| {
        let w = world();
        let (w1, w2) = (w.clone(), w.clone());
        let h = thread::spawn(move || end_hold(&w1, D, TID_H, true));
        let t = thread::spawn(move || supplier(&w2));
        wait_on(&w, X, S);
        h.join().unwrap();
        t.join().unwrap();
        check(&w);
    });
}
