//! LGS1 (OD313, OD340): the job ledger's counters and per-hart stock (`kcore::ledger`) under the concurrency checkers. Run with
//!   RUSTFLAGS="--cfg loom"    cargo test -p kcore --release --test ledger_concurrency
//!   RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test ledger_concurrency
//! (`make os-models-ledger` runs both, and the negative controls). Without either cfg this file is empty.
//!
//! Small ledgers (a batch of 2, one cell per hart) so that every path runs in a few steps:
//! - **Two harts charging one job near its limit, a third draining.** The job's object limit is 3; hart 0 charges twice (a miss that stocks a batch,
//!   then a hit), hart 1 once, hart 2 drains the job's stock on every hart. After every successful charge the counter is within the limit; at the
//!   end at most 3 charges succeeded, the report is exactly the charges that succeeded (none lost, none doubled) and the counter is that plus the
//!   stock. Negative controls: `fault-ledger-check-then-add` (a charge that looks, then adds: two charges pass the limit together) and
//!   `fault-ledger-take-store` (a stock take that stores what it read less the request: a drain between the two is undone, and the amount is both
//!   in the cell and credited) must each fail it.
//! - **A job's death against a refusal's drain.** The root's object limit is 3 and all of it is the stock of job A on hart 0 (A uses nothing). Hart 0
//!   frees A (its last use is gone); hart 1 charges B one object, which the counters refuse until A's stock is drained by one or the other. The
//!   charge succeeds (exact), and no credit reaches A's record after it is freed. Negative control: `fault-ledger-take-no-busy` (a drain that
//!   empties the cell before it credits the amount: the death sees no cell, and frees a record that still counts the stock) must fail it.
#![cfg(any(loom, shuttle))]

use kcore::job::{JobError, JobId, Limits, Resource};
use kcore::ledger::{Config, Ledger};

#[cfg(loom)]
use loom::{sync::Arc, thread};
#[cfg(shuttle)]
use shuttle::{sync::Arc, thread};

const LIMIT: u64 = 3;

fn small(jobs: usize) -> Config {
    Config {
        jobs,
        cells: 1,
        batch: [2; 4],
    }
}

fn objects(n: u64) -> Limits {
    Limits {
        objects: n,
        ..Limits::UNLIMITED
    }
}

/// Charge one object to the root on `hart`; on success the counter is within the limit at that moment.
fn charge_one(l: &Ledger, hart: usize) -> u64 {
    match l.charge(hart, JobId::ROOT, Resource::Objects, 1) {
        Ok(()) => {
            let c = l.counted(JobId::ROOT, Resource::Objects);
            assert!(c <= LIMIT, "the counter {c} passed the limit {LIMIT}");
            1
        }
        Err(e) => {
            assert_eq!(e, JobError::Exceeded);
            0
        }
    }
}

fn chargers_and_a_drainer() {
    let l = Arc::new(Ledger::new(3, small(1)));
    l.set_limits(0, JobId::ROOT, &objects(LIMIT)).unwrap();
    let h0 = {
        let l = l.clone();
        thread::spawn(move || charge_one(&l, 0) + charge_one(&l, 0))
    };
    let h1 = {
        let l = l.clone();
        thread::spawn(move || charge_one(&l, 1))
    };
    let drainer = {
        let l = l.clone();
        thread::spawn(move || l.drain_job(2, JobId::ROOT))
    };
    let ok = h0.join().unwrap() + h1.join().unwrap();
    drainer.join().unwrap();
    assert!(ok <= LIMIT);
    let counted = l.counted(JobId::ROOT, Resource::Objects);
    assert!(counted <= LIMIT, "the counter {counted} passed the limit");
    assert_eq!(
        l.usage(JobId::ROOT).unwrap().objects,
        ok,
        "the report is the charges that succeeded"
    );
    assert_eq!(counted, ok + l.stocked(JobId::ROOT, Resource::Objects));
    l.drain_job(0, JobId::ROOT);
    assert_eq!(
        l.counted(JobId::ROOT, Resource::Objects),
        ok,
        "no charge lost or doubled"
    );
}

fn death_against_a_refusal() {
    let l = Arc::new(Ledger::new(2, small(3)));
    l.set_limits(0, JobId::ROOT, &objects(3)).unwrap();
    let (a, b) = (JobId::from_index(1), JobId::from_index(2));
    l.create(0, a, JobId::ROOT, &Limits::UNLIMITED).unwrap();
    l.create(0, b, JobId::ROOT, &Limits::UNLIMITED).unwrap();
    // A's one object takes a batch with it; its credit leaves all three in A's cell on hart 0: the root's whole limit is stock
    l.charge(0, a, Resource::Objects, 1).unwrap();
    l.credit(0, a, Resource::Objects, 1);
    assert_eq!(l.stocked(JobId::ROOT, Resource::Objects), 3);
    let killer = {
        let l = l.clone();
        thread::spawn(move || l.free(0, a, None))
    };
    let charger = {
        let l = l.clone();
        thread::spawn(move || l.charge(1, b, Resource::Objects, 1))
    };
    killer.join().unwrap();
    assert_eq!(
        charger.join().unwrap(),
        Ok(()),
        "the refusal is exact: A's stock was drained"
    );
    assert!(!l.exists(a));
    assert_eq!(l.usage(JobId::ROOT).unwrap().objects, 1);
    l.drain_job(0, JobId::ROOT);
    assert_eq!(l.counted(JobId::ROOT, Resource::Objects), 1);
}

/// Bounded preemptions keep each model inside the models job's budget (the controls' races need two).
#[cfg(loom)]
fn bounded() -> loom::model::Builder {
    let mut b = loom::model::Builder::new();
    b.preemption_bound = Some(3);
    b
}

#[cfg(loom)]
#[test]
fn loom_chargers_and_a_drainer() {
    bounded().check(chargers_and_a_drainer);
}

#[cfg(loom)]
#[test]
fn loom_death_against_a_refusal() {
    bounded().check(death_against_a_refusal);
}

#[cfg(shuttle)]
#[test]
fn shuttle_chargers_and_a_drainer() {
    shuttle::check_pct(chargers_and_a_drainer, 20000, 3);
}

#[cfg(shuttle)]
#[test]
fn shuttle_death_against_a_refusal() {
    shuttle::check_pct(death_against_a_refusal, 20000, 3);
}
