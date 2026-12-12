//! LGS2 (OD341, the Fable review's finding 1): the swap areas' slot maps (`kcore::swapmap`) under shuttle. Run with
//!   RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test swapmap_concurrency
//! (`make os-models-ledger` runs it and its negative control). Without the cfg this file is empty.
//!
//! - **A death against a reader.** An area with no slot in use dies while another thread asks whether a slot is in use (a use of its own on the
//!   area, taken with no need for it to be alive): the bitmap is freed only once no one can reach it, the place's word never borrows through its
//!   fields, the dead area is gone and its number can be attached again.
//! - **A last free against a reader.** A dead area's last slot is freed while another thread asks about it: the same.
//!
//! Negative control `fault-swapmap-sub-then-empty` (the uses taken to 0 by a subtraction and the place emptied after it, not in one
//! compare-and-swap that also clears `present`) must fail them.
#![cfg(shuttle)]

use kcore::swapmap::{Attached, HostStore, SwapMap};
use shuttle::{sync::Arc, thread};

/// Area 1's first slot (the global numbering: the area above `SWAP_AREA_SHIFT`).
fn slot0() -> u64 {
    1 << kcore::job::SWAP_AREA_SHIFT
}

fn after(m: &SwapMap) {
    assert!(
        !m.is_area(0xfffff),
        "the place's word borrowed through its fields"
    );
    assert!(!m.is_area(1), "a dead area with no slot in use is gone");
    assert_eq!(m.used(), 0);
    assert_eq!(m.attach(1, 64, None), Attached::Ok);
    assert!(m.alloc(1).is_some());
    m.audit().unwrap();
}

fn death_against_a_reader() {
    let m = Arc::new(SwapMap::new(Box::new(HostStore::default())));
    assert_eq!(m.attach(1, 64, None), Attached::Ok);
    let r = {
        let m = m.clone();
        thread::spawn(move || {
            let _ = m.in_use(slot0());
        })
    };
    assert!(m.kill(1).is_some());
    r.join().unwrap();
    after(&m);
}

fn last_free_against_a_reader() {
    let m = Arc::new(SwapMap::new(Box::new(HostStore::default())));
    assert_eq!(m.attach(1, 64, None), Attached::Ok);
    let s = m.alloc(1).unwrap();
    assert!(m.kill(1).is_some());
    let r = {
        let m = m.clone();
        thread::spawn(move || {
            let _ = m.in_use(s);
        })
    };
    assert!(m.free(s));
    r.join().unwrap();
    after(&m);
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

#[test]
fn shuttle_death_against_a_reader() {
    shuttle::check_random(death_against_a_reader, 50000);
}

#[test]
fn shuttle_last_free_against_a_reader() {
    // (`fault-swapmap-sub-then-empty`)
    known_schedules(
        last_free_against_a_reader,
        &[16696192133678853140, 8311120420455473904],
    );
    shuttle::check_random(last_free_against_a_reader, 50000);
}

/// OMM1 (the re-review's finding 2): attaches and deaths are no longer serialised by a caller. Two attaches of one number race beside the death of
/// another area: at most one succeeds, a place reserved and given back is vacant again, and the map stays whole (no two places of one number, the
/// commit's share of the slots counted once).
fn attaches_of_one_number_race() {
    let m = Arc::new(SwapMap::new(Box::new(HostStore::default())));
    assert_eq!(m.attach(2, 64, None), Attached::Ok);
    let ts: Vec<_> = (0..2)
        .map(|_| {
            let m = m.clone();
            thread::spawn(move || m.attach(1, 64, None))
        })
        .collect();
    let k = {
        let m = m.clone();
        thread::spawn(move || m.kill(2))
    };
    let oks = ts
        .into_iter()
        .map(|t| t.join().unwrap())
        .filter(|r| *r == Attached::Ok)
        .count();
    assert!(k.join().unwrap().is_some());
    assert!(oks <= 1, "two attaches of one number both succeeded");
    assert_eq!(m.is_area(1), oks == 1);
    if oks == 1 {
        assert!(m.kill(1).is_some());
    }
    assert!(m.kill(1).is_none(), "one place of the number, killed once");
    m.audit().unwrap();
    // (every place is vacant again: eight attaches of new numbers succeed)
    for n in 10..18 {
        assert_eq!(
            m.attach(n, 64, None),
            Attached::Ok,
            "a place was left reserved"
        );
    }
}

#[test]
fn shuttle_attaches_of_one_number_race() {
    shuttle::check_random(attaches_of_one_number_race, 20000);
    shuttle::check_pct(attaches_of_one_number_race, 20000, 3);
}
