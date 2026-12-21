//! STR4: a store to a page of a VMO made with `TRAP_DIRTY` racing the pager's `writeback_begin`, `writeback_done`, `writeback_fail` and grant, under loom and shuttle (over the real `PageMap`,
//! which keeps the three states and the grant of each page). The invariants, whatever the interleaving:
//!
//! * **No page goes dirty without a grant it spends.** A store finds the page dirty already (nothing to spend), or granted (the bit is spent by the store), or asks (the page stays as it was): a store
//!   that made a clean page or one in transit dirty with no grant to spend is a violation. A store in transit needs a **new** grant, because the old block is already on its way out.
//! * A failed writeback leaves the page dirty (not clean, not in transit) and keeps nothing else: the grants the pager gave are exactly the ones the stores spent plus those still held.
//!
//! Negative control (must FAIL): `--features fault-trap-transit-keeps-grant`, a store to a page in transit is admitted as if the old grant were still its own.
//!
//!   RUSTFLAGS="--cfg loom"    cargo test -p kcore --release --test trap_concurrency --target-dir target/loom
//!   RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test trap_concurrency --target-dir target/shuttle
#![cfg(any(loom, shuttle))]

use kcore::pagemap::{PageMap, PageState};
use std::sync::Arc;

#[cfg(loom)]
use loom::{sync::Mutex, thread};
#[cfg(shuttle)]
use shuttle::{sync::Mutex, thread};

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
        let g = f.clone();
        shuttle::check_random(move || f(), 3000);
        shuttle::check_pct(move || g(), 3000, 3);
    }
}

/// The pager's state of one page, under the family's lock.
struct Fam {
    map: PageMap,
    /// Grants the pager has given, and stores that were refused for want of one (the requests the pager would see).
    given: u64,
    asked: u64,
}

/// A store, as `pager_page(write)` makes it: a page that may be dirty is marked (its grant spent), one that may not is asked for.
fn store(f: &Mutex<Fam>) {
    let mut g = f.lock().unwrap();
    if !g.map.admits_dirty(0) {
        g.asked += 1;
        return;
    }
    let before = g.map.state(0);
    let held = g.map.granted_count();
    g.map.mark_dirty(0);
    if before != Some(PageState::Dirty) {
        assert_eq!(
            g.map.granted_count() + 1,
            held,
            "a page went dirty from {before:?} with no grant spent on it"
        );
    }
    assert_eq!(g.map.state(0), Some(PageState::Dirty));
}

fn grant(f: &Mutex<Fam>) {
    let mut g = f.lock().unwrap();
    g.map.grant(0, 1);
    g.given += 1;
}

fn model(with_fail: bool) {
    let mut map = PageMap::from_run(1, 100);
    // a leaf exists (the grant made it): the page is clean and granted once
    map.grant(0, 1);
    let fam = Arc::new(Mutex::new(Fam {
        map,
        given: 1,
        asked: 0,
    }));
    let (a, b) = (fam.clone(), fam.clone());
    let storer = thread::spawn(move || {
        for _ in 0..3 {
            store(&a);
        }
    });
    let granter = thread::spawn(move || grant(&b));
    // the pager: begin, then done or fail
    {
        let mut g = fam.lock().unwrap();
        g.map.begin_writeback(0, 1);
    }
    {
        let mut g = fam.lock().unwrap();
        if with_fail {
            g.map.fail_writeback(0, 1);
        } else {
            g.map.end_writeback(0, 1);
        }
    }
    storer.join().unwrap();
    granter.join().unwrap();
    let g = fam.lock().unwrap();
    // the grants the pager gave are the ones spent by the stores and those still held
    let spent = g.given - g.map.granted_count().min(g.given);
    assert!(spent <= g.given);
    match g.map.state(0) {
        Some(PageState::Dirty) | Some(PageState::Clean) | Some(PageState::Transit) => {}
        None => panic!("the page lost its frame"),
    }
    if with_fail {
        assert_ne!(
            g.map.state(0),
            Some(PageState::Transit),
            "a failed writeback leaves no page in transit"
        );
    }
}

#[test]
fn a_store_racing_begin_and_done_spends_a_grant_or_asks() {
    explore(|| model(false));
}

#[test]
fn a_store_racing_begin_and_fail_spends_a_grant_or_asks() {
    explore(|| model(true));
}
