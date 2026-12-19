//! OMM2 (P8): a walk's fence sleepers in the fenced VMO's family, under loom and shuttle. The rules are `kcore::fence`'s, over its `Vec` model of the
//! list (`VecSleepers`; `klock/tests/waitlist.rs` runs the real list). A mutex stands for the family's `VMO` lock (the fence's mark, the walker, the
//! list), an atomic for `WALKS_ENDED`, and a second mutex for the donation graph (each sleeper's one edge).
//!
//! * **A walker** has its fence up (the mark and itself as the VMO's walker, one hold). Its last section takes the mark down and bumps `WALKS_ENDED` in
//!   one hold; its end then collects the VMO's sleepers (a later hold), takes their lends back with the family's lock let go, and clears the walker
//!   where it is still itself.
//! * **A second walker** puts its fence up once the first's mark is down (a takeover: it becomes the VMO's walker), then ends as the first.
//! * **A sleeper**: its access is refused while a mark is up (`seen` = `WALKS_ENDED` read in that hold); then, in one hold, it looks at the counter and the
//!   walker and links, lending to the walker. A killed sleeper leaves at once: unlinked if no end took it, its lend taken back.
//!
//! Checked after every run (every walk ended): no sleeper is left linked (a lost wake); each was woken at most once, by an end after its join; a
//! sleeper woken by the end of the walker it lent to has had that lend taken back by the end (before any leave); every lend made was revoked exactly
//! once (by the end or by the sleeper's own leave). Negative controls (each must FAIL):
//!   --features fault-fence-join-split        the join looks at the counter in one hold and links in another
//!   --features fault-fence-collect-before-bump  the walker's end collects before its last section bumps the counter
//!
//!   RUSTFLAGS="--cfg loom"    cargo test -p kcore --release --test fence_model --target-dir target/loom
//!   RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test fence_model --target-dir target/shuttle
#![cfg(any(loom, shuttle))]

use kcore::aspace::VmoRef;
use kcore::fence::{self, Sleepers, VecSleepers, BATCH};
use std::collections::HashMap;
use std::sync::Arc;

#[cfg(loom)]
use loom::{
    sync::atomic::{AtomicU64, Ordering},
    sync::Mutex,
    thread,
};
#[cfg(shuttle)]
use shuttle::{
    sync::atomic::{AtomicU64, Ordering},
    sync::Mutex,
    thread,
};

const VMO: VmoRef = VmoRef { id: 10, uid: 10 };
const W1: u64 = 100;
const W2: u64 = 200;

/// The family's state under its lock.
struct Fam {
    s: VecSleepers,
    /// The fence's mark on the VMO, and its walker.
    mark: bool,
    walker: Option<u64>,
    /// A step counter, and for each record the step of its join and of each wake.
    step: u64,
    joined: Vec<u64>,
    /// Each wake of a record: the step and the walker whose end it was.
    wakes: Vec<Vec<(u64, u64)>>,
    /// The walker each record lent to at its join (none: refused).
    lent_to: Vec<Option<u64>>,
}

/// The donation graph: each sleeper's one edge (to a walker), and the lends made and revoked per record.
struct Graph {
    edge: HashMap<u64, u64>,
    made: Vec<u32>,
    revoked: Vec<u32>,
    /// The record each thread's edge was made for.
    rec_of: HashMap<u64, usize>,
}

struct World {
    fam: Mutex<Fam>,
    ended: AtomicU64,
    graph: Mutex<Graph>,
}

fn world(sleepers: usize) -> Arc<World> {
    let mut s = VecSleepers::default();
    for i in 0..sleepers {
        s.make(i as u64 + 1, VMO);
    }
    Arc::new(World {
        fam: Mutex::new(Fam {
            s,
            // (the first walk's fence is up: its first section ran before anyone looked)
            mark: true,
            walker: Some(W1),
            step: 0,
            joined: vec![0; sleepers],
            wakes: vec![Vec::new(); sleepers],
            lent_to: vec![None; sleepers],
        }),
        ended: AtomicU64::new(0),
        graph: Mutex::new(Graph {
            edge: HashMap::new(),
            made: vec![0; sleepers],
            revoked: vec![0; sleepers],
            rec_of: HashMap::new(),
        }),
    })
}

/// The lend of record `i`'s thread to `walker` (under the family's lock, as the kernel's: `VMO` before `PI`).
fn lend(w: &World, i: usize, walker: u64) -> bool {
    let me = i as u64 + 1;
    if walker == me {
        return false;
    }
    let mut g = w.graph.lock().unwrap();
    if g.edge.contains_key(&me) {
        return false;
    }
    g.edge.insert(me, walker);
    g.made[i] += 1;
    g.rec_of.insert(me, i);
    true
}

/// The end's take-back of `t`'s lend to `walker`, if it is still in place.
fn unlend(w: &World, t: u64, walker: u64) {
    let mut g = w.graph.lock().unwrap();
    if g.edge.get(&t) == Some(&walker) {
        g.edge.remove(&t);
        let i = g.rec_of[&t];
        g.revoked[i] += 1;
    }
}

/// The sleeper's own take-back: its edge, whoever it is to.
fn take_back(w: &World, i: usize) {
    let me = i as u64 + 1;
    let mut g = w.graph.lock().unwrap();
    if g.edge.remove(&me).is_some() {
        g.revoked[i] += 1;
    }
}

/// Record `i`'s access, refused while a mark is up, then its join. Whether it linked. A refused join (a walk ended, no walker) looks again, once.
fn sleeper(w: &World, i: usize) -> bool {
    for _ in 0..2 {
        let seen = {
            let f = w.fam.lock().unwrap();
            if !f.mark {
                return false;
            }
            w.ended.load(Ordering::SeqCst)
        };
        thread::yield_now();
        if join(w, i, seen) {
            return true;
        }
    }
    false
}

/// The join: the look and the link in one hold (the control: two holds).
fn join(w: &World, i: usize, seen: u64) -> bool {
    let mut f = w.fam.lock().unwrap();
    let now = w.ended.load(Ordering::SeqCst);
    let walker = f.walker;
    if cfg!(feature = "fault-fence-join-split") {
        if now != seen || walker.is_none() {
            return false;
        }
        drop(f);
        thread::yield_now();
        f = w.fam.lock().unwrap();
        f.s.link(i);
        let wk = walker.unwrap_or(0);
        linked(w, &mut f, i, wk);
        return true;
    }
    match fence::join(&mut f.s, i, walker, (now, seen)) {
        fence::Join::Joined(wk) => {
            linked(w, &mut f, i, wk);
            true
        }
        _ => false,
    }
}

/// After a link, in its hold: the step noted and the lend made.
fn linked(w: &World, f: &mut Fam, i: usize, walker: u64) {
    f.step += 1;
    f.joined[i] = f.step;
    // (a record makes a fresh node at each join: its mark cleared)
    f.s.reset(i);
    let lent = lend(w, i, walker);
    f.s.set_lent(i, lent);
    f.lent_to[i] = lent.then_some(walker);
}

/// A killed sleeper's leave: off the list if no end took it, its lend taken back.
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

/// A walk's last section (the mark down, the bump) and its end (the collection, the lends back, the walker cleared).
fn end_walk(w: &World, me: u64) {
    let last = |w: &World| {
        let mut f = w.fam.lock().unwrap();
        f.mark = false;
        w.ended.fetch_add(1, Ordering::SeqCst);
    };
    if cfg!(feature = "fault-fence-collect-before-bump") {
        collect_all(w, me);
        thread::yield_now();
        last(w);
    } else {
        last(w);
        thread::yield_now();
        collect_all(w, me);
    }
    let mut f = w.fam.lock().unwrap();
    if f.walker == Some(me) {
        f.walker = None;
    }
}

/// The end's collection, a batch at a time, the lends taken back with the family's lock let go.
fn collect_all(w: &World, me: u64) {
    loop {
        let mut out = [0u64; BATCH];
        let n = {
            let mut f = w.fam.lock().unwrap();
            let before: Vec<bool> = (0..f.joined.len()).map(|i| f.s.woken(i)).collect();
            let n = fence::collect(&mut f.s, &[VMO], &mut out);
            f.step += 1;
            let step = f.step;
            for (i, b) in before.iter().enumerate() {
                if !*b && f.s.woken(i) {
                    f.wakes[i].push((step, me));
                }
            }
            n
        };
        for &t in &out[..n] {
            unlend(w, t, me);
        }
        if n < BATCH {
            break;
        }
    }
}

/// A second walk of the VMO: its fence goes up if the first's mark is down (else it is refused, as a `Busy` call), then it ends.
fn second_walker(w: &World) {
    {
        let mut f = w.fam.lock().unwrap();
        if f.mark {
            return;
        }
        f.mark = true;
        f.walker = Some(W2);
    }
    thread::yield_now();
    end_walk(w, W2);
}

/// After every thread: no record linked, each woken at most once and after its join, and every lend revoked once (the woken sleepers leave first).
fn check(w: &World) {
    let n = {
        let f = w.fam.lock().unwrap();
        let n = f.joined.len();
        for i in 0..n {
            assert!(
                !f.s.linked(i),
                "record {i} is left linked after the last walk's end: a lost wake"
            );
            assert!(f.wakes[i].len() <= 1, "record {i} woken {:?}", f.wakes[i]);
            if let Some(&(at, _)) = f.wakes[i].first() {
                assert!(at > f.joined[i], "record {i} woken before its join");
            }
        }
        // (before any leave: a record the end of the walker it lent to woke has had that lend taken back by the end itself)
        let g = w.graph.lock().unwrap();
        for i in 0..n {
            if let (Some(to), Some(&(_, by))) = (f.lent_to[i], f.wakes[i].first()) {
                if to == by {
                    assert_ne!(
                        g.edge.get(&(i as u64 + 1)),
                        Some(&to),
                        "record {i}: the end of walker {to} woke it and left its lend in place"
                    );
                }
            }
        }
        n
    };
    // (each woken sleeper leaves, as it does when it runs again)
    for i in 0..n {
        leave(w, i);
    }
    let g = w.graph.lock().unwrap();
    for i in 0..n {
        assert_eq!(
            g.made[i], g.revoked[i],
            "record {i}: {} lends made, {} revoked",
            g.made[i], g.revoked[i]
        );
    }
    assert!(g.edge.is_empty(), "a lend outlived its wait: {:?}", g.edge);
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
        // (a fixed seed first, so the negative controls are caught on every run)
        shuttle::Runner::new(
            shuttle::scheduler::PctScheduler::new_from_seed(0, 3, 300),
            Default::default(),
        )
        .run(move || h());
        shuttle::check_random(move || f(), 3000);
        shuttle::check_pct(move || g(), 3000, 3);
    }
}

/// P8: a sleeper beside the walk's end. Whatever the order, a sleeper that joined is collected by the end, and one that looked after the bump does not
/// link.
#[test]
fn a_sleeper_beside_the_walks_end_is_never_left() {
    explore(|| {
        let w = world(1);
        let w1 = w.clone();
        let a = thread::spawn(move || end_walk(&w1, W1));
        sleeper(&w, 0);
        a.join().unwrap();
        check(&w);
    });
}

/// Two sleepers, one of them killed as soon as it joined (its leave races the end's collection and the end's take-back of its lend).
#[test]
fn a_killed_sleeper_leaves_beside_the_walks_end() {
    explore(|| {
        let w = world(2);
        let w1 = w.clone();
        let a = thread::spawn(move || end_walk(&w1, W1));
        let w2 = w.clone();
        let b = thread::spawn(move || {
            sleeper(&w2, 1);
            leave(&w2, 1);
        });
        sleeper(&w, 0);
        a.join().unwrap();
        b.join().unwrap();
        check(&w);
    });
}

/// A second walker takes the VMO over between the first walk's last section and its end: a sleeper of either walk is woken by one of the ends, and its
/// lend (to whichever walker it joined) is taken back once.
#[test]
fn a_second_walker_takes_the_vmo_over() {
    explore(|| {
        let w = world(1);
        let w1 = w.clone();
        let a = thread::spawn(move || end_walk(&w1, W1));
        let w2 = w.clone();
        let b = thread::spawn(move || second_walker(&w2));
        sleeper(&w, 0);
        a.join().unwrap();
        b.join().unwrap();
        check(&w);
    });
}

/// Everything at once (shuttle's random and PCT schedules; loom's bound is too small for five threads): the walker, two sleepers (one killed), a second
/// walker.
#[cfg(shuttle)]
#[test]
fn two_sleepers_two_walkers_and_a_kill() {
    explore(|| {
        let w = world(2);
        let mut hs = Vec::new();
        let w1 = w.clone();
        hs.push(thread::spawn(move || end_walk(&w1, W1)));
        let w2 = w.clone();
        hs.push(thread::spawn(move || second_walker(&w2)));
        let w3 = w.clone();
        hs.push(thread::spawn(move || {
            sleeper(&w3, 1);
            leave(&w3, 1);
        }));
        sleeper(&w, 0);
        for h in hs {
            h.join().unwrap();
        }
        check(&w);
    });
}
