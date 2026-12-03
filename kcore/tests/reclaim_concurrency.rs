//! T321 (PG1, PG2, TLB2): a reclaim drop racing a fault and a store never loses a store. Three harts share one pager page, clean and mapped read-only:
//! one reads it (a fault that uses the page: the sweep's second chance), one stores to it (the fault that makes it dirty and writable), and one runs the
//! reclaim sweep (pick under the lock, then the take, which drops the page only if it is still clean: `range_step` leaves a dirty or in-transit page).
//! A store that was made must still be in the page at the end: the page is present and not clean, or no store was made; a page that was dropped answers
//! the next fault with a request to the pager (the store then waits, it is not lost). Run with
//!   RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test reclaim_concurrency
//! (`make os-models` does). Without the cfg this file is empty. The negative control drops the page whatever its state (a dirty page dropped): the same
//! body must then fail.
#![cfg(shuttle)]

use kcore::pagemap::{PageMap, PageState};
use shuttle::{
    sync::{Arc, Mutex},
    thread,
};

struct Kernel {
    map: PageMap,
    /// A store was made to the page (under the lock, as the fault that made the page dirty).
    stored: bool,
    /// The page was dropped while it held a store.
    lost: bool,
}

fn drop_never_loses_a_store(buggy: bool) {
    let mut map = PageMap::new();
    map.insert(0, 100).unwrap();
    let k = Arc::new(Mutex::new(Kernel {
        map,
        stored: false,
        lost: false,
    }));
    let (k1, k2) = (k.clone(), k.clone());
    // the reader: a fault that uses the page (the page stays present or asks the pager)
    let reader = thread::spawn(move || {
        for _ in 0..2 {
            k1.lock().unwrap().map.touch(0);
        }
    });
    // the storer: the write fault, when the page is there
    let storer = thread::spawn(move || {
        let mut k = k2.lock().unwrap();
        if k.map.state(0).is_some() {
            k.map.mark_dirty(0);
            k.stored = true;
        }
    });
    // the sweep: a pick, then the drop of what it named, as the decommit's take does (it keeps what is not clean)
    for _ in 0..3 {
        let mut g = k.lock().unwrap();
        if buggy {
            if g.map.state(0) == Some(PageState::Dirty) {
                g.lost = true;
            }
            g.map.remove(0);
            continue;
        }
        let Some(sc) = g.map.reclaim_scan(0) else {
            continue;
        };
        if let Some((a, b)) = sc.run {
            for p in a..b {
                if g.map.state(p) == Some(PageState::Clean) {
                    g.map.remove(p);
                }
            }
        }
    }
    reader.join().unwrap();
    storer.join().unwrap();
    let g = k.lock().unwrap();
    assert!(!g.lost, "a lost store: a dirty page was dropped");
    if g.stored {
        assert!(
            matches!(
                g.map.state(0),
                Some(PageState::Dirty) | Some(PageState::Transit)
            ),
            "a lost store: the page is not there dirty after a store was made"
        );
    }
}

#[test]
fn shuttle_a_drop_racing_a_fault_and_a_store_never_loses_the_store() {
    shuttle::check_random(|| drop_never_loses_a_store(false), 3000);
}

#[test]
#[should_panic(expected = "a lost store")]
fn shuttle_dropping_a_dirty_page_loses_the_store() {
    shuttle::check_random(|| drop_never_loses_a_store(true), 3000);
}
