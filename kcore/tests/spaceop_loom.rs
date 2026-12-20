//! NR5: a held-off call's join against the operation's end, under loom and shuttle. A mutex stands for the space's `AS` lock (the operation's state: live or ended,
//! its holder, its list of sleepers, `kcore::fence`'s rules over their `Vec` model). The holder's end marks the operation ended in one hold and collects its
//! sleepers in later ones (16 at a time); a sleeper's join looks at the holder and links in one hold, so it either joins before the end's mark (and the collection
//! finds it) or sees the operation ended and links nothing; a killed sleeper leaves at once (off the list if no end took it).
//!
//! Checked after every run: no sleeper is left linked (a lost wake), no record stays linked. The mutant that
//! collects before it marks the operation ended (a join between the two links after the collection) must be caught (`#[should_panic]`).
//!
//!   RUSTFLAGS="--cfg loom"    cargo test -p kcore --release --test spaceop_loom --target-dir target/loom
//!   RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test spaceop_loom --target-dir target/shuttle
#![cfg(any(loom, shuttle))]

use kcore::aspace::VmoRef;
use kcore::fence::{self, VecSleepers, BATCH};
use std::sync::Arc;

#[cfg(loom)]
use loom::{sync::Mutex, thread};
#[cfg(shuttle)]
use shuttle::{sync::Mutex, thread};

const HOLDER: u64 = 100;

struct Space {
    live: bool,
    s: VecSleepers,
    /// The records that left by themselves (killed).
    left: Vec<bool>,
}

fn space(sleepers: usize) -> Arc<Mutex<Space>> {
    let mut s = VecSleepers::default();
    for i in 0..sleepers {
        s.make(i as u64 + 1, VmoRef::NONE);
    }
    Arc::new(Mutex::new(Space {
        live: true,
        s,
        left: vec![false; sleepers],
    }))
}

/// The join: the look at the holder and the link, one hold.
fn join(w: &Mutex<Space>, i: usize) -> bool {
    let mut f = w.lock().unwrap();
    let holder = f.live.then_some(HOLDER);
    matches!(
        fence::join(&mut f.s, i, Some((0, holder.map(Some))), 0),
        fence::Join::Joined(_)
    )
}

/// A killed sleeper's leave.
fn leave(w: &Mutex<Space>, i: usize) {
    let mut f = w.lock().unwrap();
    let woken = f.s.woken(i);
    fence::leave(&mut f.s, i, woken);
    f.left[i] = true;
}

fn collect_all(w: &Mutex<Space>) {
    loop {
        let mut out = [0u64; BATCH];
        let n = fence::collect(&mut w.lock().unwrap().s, &[VmoRef::NONE], &mut out);
        if n < BATCH {
            break;
        }
    }
}

/// The end: marked ended in one hold, the sleepers collected in later ones (the mutant: the other way round).
fn end(w: &Mutex<Space>, mutant: bool) {
    if mutant {
        collect_all(w);
        thread::yield_now();
        w.lock().unwrap().live = false;
    } else {
        w.lock().unwrap().live = false;
        thread::yield_now();
        collect_all(w);
    }
}

fn check(w: &Mutex<Space>, n: usize) {
    let f = w.lock().unwrap();
    for i in 0..n {
        assert!(!f.s.linked(i), "record {i} is left linked: a lost wake");
        // (a killed sleeper the end woke first leaves all the same: `leave` with `woken` set takes nothing off a list, so nothing is taken twice; the
        // list holds each record at most once, which `linked` above and the end's collection, which unlinks what it takes, together keep)
    }
}

fn model(mutant: bool) {
    let w = space(2);
    let holder = {
        let w = w.clone();
        thread::spawn(move || end(&w, mutant))
    };
    let s1 = {
        let w = w.clone();
        thread::spawn(move || {
            join(&w, 0);
        })
    };
    let s2 = {
        let w = w.clone();
        thread::spawn(move || {
            if join(&w, 1) {
                // (killed while asleep)
                leave(&w, 1);
            }
        })
    };
    for t in [holder, s1, s2] {
        t.join().unwrap();
    }
    check(&w, 2);
}

#[cfg(loom)]
fn run(f: impl Fn() + Sync + Send + 'static) {
    loom::model(f);
}
#[cfg(shuttle)]
fn run(f: impl Fn() + Sync + Send + 'static) {
    shuttle::check_random(f, 2000);
}

#[test]
fn a_join_either_precedes_the_ends_mark_and_is_collected_or_sees_the_end() {
    run(|| model(false));
}

#[test]
#[should_panic(expected = "lost wake")]
fn collecting_before_marking_the_end_loses_a_sleeper() {
    run(|| model(true));
}
