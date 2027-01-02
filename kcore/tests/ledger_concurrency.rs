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
//! - **A lowering against a credit.** A credit being stocked against the first lowering of the job's limit below its usage, and a credit that brings
//!   a marked job back within against a second lowering: no stock is left below a job above its limit, and a charge is refused. Negative controls
//!   (shuttle): `fault-ledger-no-recheck` (a fill that does not look again) and `fault-ledger-clear-unversioned` (a clear that ignores a marking
//!   since its look).
//! - **A charge against a lowering** that looks at usage before the charge lands: the job, above its new limit, stays marked. Negative control
//!   `fault-ledger-charge-no-remark` (shuttle).
//! - **A stale hint against a drain** (OD515): a lookup whose hint names a cell now another job's. Negative control `fault-ledger-hint-unchecked`.
//! - **A busy hinted cell against a refill** (OD515, two cells a hart): the hint names a cell a drain holds while the job is filled elsewhere.
//! - **A credit's merge against a drain**, and **an eviction against the evicted job's death**: nothing lost or doubled, no credit to a freed record.
//! - **A job's last release against a drain of its stock** (T355): the release passes its check that the job has no usage while another hart is
//!   moving the job's stock back to the counters (a check made of a report, the counter less the stock, read one after the other, saw the stock as
//!   usage).
#![cfg(any(loom, shuttle))]

use kcore::job::{JobError, JobId, Jobs, Limits, Resource};
use kcore::ledger::{Config, Ledger};

#[cfg(loom)]
use loom::{sync::Arc, thread};
#[cfg(shuttle)]
use shuttle::{sync::Arc, thread};

const LIMIT: u64 = 3;

fn small() -> Config {
    Config {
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
    let l = Arc::new(Ledger::with_capacity(3, small(), 1));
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
    let l = Arc::new(Ledger::with_capacity(2, small(), 3));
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

const O: Resource = Resource::Objects;

/// A job of usage 6 with no stock (three charges of a batch: exact).
fn job_of_six(l: &Ledger) -> JobId {
    let j = JobId::from_index(1);
    l.create(0, j, JobId::ROOT, &Limits::UNLIMITED).unwrap();
    for _ in 0..3 {
        l.charge(0, j, O, 2).unwrap();
    }
    assert_eq!((l.counted(j, O), l.stocked(j, O)), (6, 0));
    j
}

/// After the race: the job's usage is above its limit, so no stock is held below it and a charge is refused.
fn over_and_unstocked(l: &Ledger, j: JobId) {
    l.credit(0, j, O, 1);
    assert_eq!(
        l.stocked(j, O),
        0,
        "a credit was stocked under a job above its limit"
    );
    assert_eq!(l.charge(0, j, O, 1), Err(JobError::Exceeded));
}

/// A credit being stocked (hart 0) against the first lowering of the job's limit below its usage (hart 1): the fill's look again or the lowering's
/// drain catches it. Negative control `fault-ledger-no-recheck`.
fn credit_against_lowering() {
    let l = Arc::new(Ledger::with_capacity(2, small(), 2));
    let j = job_of_six(&l);
    let a = {
        let l = l.clone();
        thread::spawn(move || l.credit(0, j, O, 1))
    };
    let b = {
        let l = l.clone();
        thread::spawn(move || l.set_limits(1, j, &objects(3)).unwrap())
    };
    a.join().unwrap();
    b.join().unwrap();
    assert_eq!(
        l.stocked(j, O),
        0,
        "a credit was stocked under a job above its limit"
    );
    assert_eq!(l.counted(j, O), 5);
    over_and_unstocked(&l, j);
}

/// A credit that brings a marked job back within its limit (hart 0, which clears the mark) against a lowering below its usage again (hart 1): the
/// mark is not lost. Negative control `fault-ledger-clear-unversioned`.
fn clear_against_lowering() {
    let l = Arc::new(Ledger::with_capacity(2, small(), 2));
    let j = job_of_six(&l);
    l.set_limits(0, j, &objects(5)).unwrap();
    let a = {
        let l = l.clone();
        thread::spawn(move || l.credit(0, j, O, 1))
    };
    let b = {
        let l = l.clone();
        thread::spawn(move || l.set_limits(1, j, &objects(3)).unwrap())
    };
    a.join().unwrap();
    b.join().unwrap();
    over_and_unstocked(&l, j);
}

/// A charge to the counters (hart 0, a batch: exact) against a lowering of the job's limit (hart 1) that reads usage 2 within the new limit 3: if
/// the charge lands, the job is above its limit and stays marked, so a later credit is not stocked and a charge is refused. Negative control
/// `fault-ledger-charge-no-remark`.
fn charge_against_lowering() {
    let l = Arc::new(Ledger::with_capacity(2, small(), 2));
    let j = JobId::from_index(1);
    l.create(0, j, JobId::ROOT, &Limits::UNLIMITED).unwrap();
    l.charge(0, j, O, 2).unwrap();
    let a = {
        let l = l.clone();
        thread::spawn(move || l.charge(0, j, O, 2))
    };
    let b = {
        let l = l.clone();
        thread::spawn(move || l.set_limits(1, j, &objects(3)).unwrap())
    };
    let charged = a.join().unwrap();
    b.join().unwrap();
    if charged.is_ok() {
        assert_eq!(l.counted(j, O), 4);
        over_and_unstocked(&l, j);
    } else {
        assert_eq!(l.counted(j, O), 2);
    }
}

/// A charge, a credit into the hart's cell (a merge) and a charge from it (hart 0) against a drain of the job (hart 1): nothing lost or doubled.
fn credit_against_drain() {
    let l = Arc::new(Ledger::with_capacity(2, small(), 1));
    let a = {
        let l = l.clone();
        thread::spawn(move || {
            l.charge(0, JobId::ROOT, O, 1).unwrap();
            l.credit(0, JobId::ROOT, O, 1);
            l.charge(0, JobId::ROOT, O, 1).unwrap();
        })
    };
    let b = {
        let l = l.clone();
        thread::spawn(move || l.drain_job(1, JobId::ROOT))
    };
    a.join().unwrap();
    b.join().unwrap();
    assert_eq!(l.usage(JobId::ROOT).unwrap().objects, 1);
    l.drain_job(0, JobId::ROOT);
    assert_eq!(l.counted(JobId::ROOT, O), 1, "no charge lost or doubled");
}

/// OD515: a ledger of one cell a hart, so the hint always names it. Hart 0 charges B, which takes the cell A's stock was in (by an eviction, or
/// into the cell a drain has emptied), and then charges A, whose lookup reads the hinted cell holding B's word (or, as the drain of A on hart 1
/// goes, a busy or an empty one). Each job's counter is its usage and its stock, nothing else: a hinted cell is believed only for its own job.
/// Negative control `fault-ledger-hint-unchecked`.
fn a_stale_hint_against_a_drain() {
    let l = Arc::new(Ledger::with_capacity(2, small(), 3));
    let (a, b) = (JobId::from_index(1), JobId::from_index(2));
    l.create(0, a, JobId::ROOT, &Limits::UNLIMITED).unwrap();
    l.create(0, b, JobId::ROOT, &Limits::UNLIMITED).unwrap();
    l.charge(0, a, O, 1).unwrap();
    let x = {
        let l = l.clone();
        thread::spawn(move || {
            l.charge(0, b, O, 1).unwrap();
            l.charge(0, a, O, 1).unwrap();
        })
    };
    let y = {
        let l = l.clone();
        thread::spawn(move || l.drain_job(1, a))
    };
    x.join().unwrap();
    y.join().unwrap();
    for (j, used) in [(a, 2), (b, 1)] {
        assert_eq!(l.usage(j).unwrap().objects, used, "the usage of {j:?}");
        assert_eq!(
            l.counted(j, O),
            used + l.stocked(j, O),
            "{j:?} counts its usage and its stock"
        );
    }
}

/// OD515: two cells a hart. A's hinted cell is busy in hart 1's drain while hart 0 charges A again and may fill A's other cell; the hint still
/// names the first, busy or by then empty, and a lookup must go past it to the new one.
fn a_busy_hinted_cell_against_a_refill() {
    let l = Arc::new(Ledger::with_capacity(
        2,
        Config {
            cells: 2,
            batch: [2; 4],
        },
        2,
    ));
    let a = JobId::from_index(1);
    l.create(0, a, JobId::ROOT, &Limits::UNLIMITED).unwrap();
    l.charge(0, a, O, 1).unwrap();
    assert_eq!(l.looks(0, a, O), Some(1)); // (the first cell, which an untouched hint names)
    let x = {
        let l = l.clone();
        thread::spawn(move || {
            l.charge(0, a, O, 1).unwrap();
            l.charge(0, a, O, 1).unwrap();
        })
    };
    let y = {
        let l = l.clone();
        thread::spawn(move || l.drain_job(1, a))
    };
    x.join().unwrap();
    y.join().unwrap();
    assert_eq!(l.usage(a).unwrap().objects, 3);
    assert_eq!(l.counted(a, O), 3 + l.stocked(a, O));
}

/// A miss of job B on hart 0 that evicts job A's cell (one cell a hart) against A's death on hart 1: no credit reaches A's freed record.
fn eviction_against_death() {
    let l = Arc::new(Ledger::with_capacity(2, small(), 3));
    let (a, b) = (JobId::from_index(1), JobId::from_index(2));
    l.create(0, a, JobId::ROOT, &Limits::UNLIMITED).unwrap();
    l.create(0, b, JobId::ROOT, &Limits::UNLIMITED).unwrap();
    l.charge(0, a, O, 1).unwrap();
    l.credit(0, a, O, 1);
    let x = {
        let l = l.clone();
        thread::spawn(move || l.charge(0, b, O, 1).unwrap())
    };
    let y = {
        let l = l.clone();
        thread::spawn(move || l.free(1, a, None))
    };
    x.join().unwrap();
    y.join().unwrap();
    assert!(!l.exists(a));
    assert_eq!(l.usage(JobId::ROOT).unwrap().objects, 1);
    l.drain_job(0, JobId::ROOT);
    assert_eq!(l.counted(JobId::ROOT, O), 1);
}

/// T355: the last release of a job whose stock holds 65 objects (a charge's batch and its credit), through `Jobs` as the kernel's, against a drain
/// of that stock on another hart (a refusal's or a lowered limit's drain, and what an eviction does to one cell). The job uses nothing, so no check
/// on its death may see usage, and the drain's credit must land before the record is freed.
fn release_against_a_drain() {
    let jobs = Jobs::new();
    let j = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    jobs.charge(j, O, 1).unwrap();
    jobs.credit(j, O, 1);
    assert_eq!(jobs.counters().stocked(j, O), 65);
    let releaser = {
        let jobs = jobs.clone();
        thread::spawn(move || jobs.release(j))
    };
    jobs.counters().drain_job(0, JobId::ROOT);
    releaser.join().unwrap();
    assert!(!jobs.exists(j));
    let root = jobs.counters();
    root.drain_job(0, JobId::ROOT);
    assert_eq!(root.counted(JobId::ROOT, O), 0, "no credit lost or doubled");
}

/// STR5: a move of two pages between siblings (hart 0) against a charge of a third job below the same parent (hart 1), the parent's limit being exactly what the two together
/// use: the move does not touch the parent, so **both succeed on every schedule** and the parent's counter never passes its limit. A move that charged the receiver's whole chain and
/// then credited the sender's (negative control `fault-ledger-transfer-charges-all`) would be refused for the parent's limit or let the other charge in between.
fn a_move_against_a_charge() {
    let l = Arc::new(Ledger::with_capacity(2, small(), 5));
    let (p, a, b, c) = (
        JobId::from_index(1),
        JobId::from_index(2),
        JobId::from_index(3),
        JobId::from_index(4),
    );
    let pages = |n| Limits {
        pages: n,
        ..Limits::UNLIMITED
    };
    l.create(0, p, JobId::ROOT, &pages(3)).unwrap();
    for j in [a, b, c] {
        l.create(0, j, p, &Limits::UNLIMITED).unwrap();
    }
    l.charge(0, a, Resource::Pages, 2).unwrap();
    l.drain_job(0, p);
    let mover = {
        let l = l.clone();
        thread::spawn(move || {
            let r = l.transfer(0, a, b, Resource::Pages, 2);
            assert!(
                l.counted(p, Resource::Pages) <= 3,
                "the parent passed its limit"
            );
            r
        })
    };
    let charger = {
        let l = l.clone();
        thread::spawn(move || {
            let r = l.charge(1, c, Resource::Pages, 1);
            assert!(
                l.counted(p, Resource::Pages) <= 3,
                "the parent passed its limit"
            );
            r
        })
    };
    assert_eq!(
        mover.join().unwrap(),
        Ok(()),
        "the move does not touch the parent"
    );
    assert_eq!(
        charger.join().unwrap(),
        Ok(()),
        "the parent has room for the charge whatever the move does"
    );
    assert_eq!(l.usage(p).unwrap().pages, 3);
    assert_eq!(
        (
            l.usage(a).unwrap().pages,
            l.usage(b).unwrap().pages,
            l.usage(c).unwrap().pages
        ),
        (0, 2, 1)
    );
    l.drain_job(0, p);
    assert_eq!(
        l.counted(p, Resource::Pages),
        3,
        "no page lost or counted twice"
    );
}

/// STR5, OD224 (2): a move through the harts' stock (hart 0: the receiver's cell is filled and the sender's cell takes the page) against a charge on hart 1 that finds the parent's
/// limit reached by the stock and drains it. The move succeeds on every schedule and the usage afterwards is exact, whether the charge was refused for the batch in flight or not, and a charge after the move always finds room (the stock is drained for it) (a move that
/// forgot the sender's side, negative control `fault-ledger-transfer-stock-leaks`, leaves the sender charged).
fn a_stocked_move_against_a_drain() {
    let l = Arc::new(Ledger::with_capacity(2, small(), 5));
    let (p, a, b, c) = (
        JobId::from_index(1),
        JobId::from_index(2),
        JobId::from_index(3),
        JobId::from_index(4),
    );
    let pages = |n| Limits {
        pages: n,
        ..Limits::UNLIMITED
    };
    l.create(0, p, JobId::ROOT, &pages(5)).unwrap();
    for j in [a, b, c] {
        l.create(0, j, p, &Limits::UNLIMITED).unwrap();
    }
    l.charge(0, a, Resource::Pages, 2).unwrap();
    l.drain_job(0, p);
    let mover = {
        let l = l.clone();
        thread::spawn(move || l.transfer(0, a, b, Resource::Pages, 1))
    };
    let charger = {
        let l = l.clone();
        thread::spawn(move || l.charge(1, c, Resource::Pages, 2))
    };
    assert_eq!(mover.join().unwrap(), Ok(()), "the move fits every limit");
    // (the charge may meet the batch the move has in flight, charged and not yet in a cell, which no drain can reach: a refusal then is the stock's, as for a charge's miss)
    let got = charger.join().unwrap().is_ok();
    let c_pages = if got { 2 } else { 0 };
    assert_eq!(
        (
            l.usage(a).unwrap().pages,
            l.usage(b).unwrap().pages,
            l.usage(c).unwrap().pages
        ),
        (1, 1, c_pages)
    );
    assert_eq!(l.usage(p).unwrap().pages, 2 + c_pages);
    l.drain_job(0, p);
    assert_eq!(
        l.counted(p, Resource::Pages),
        2 + c_pages,
        "no page lost or counted twice"
    );
    // (and with the move done, the stock it left is drained for the charge)
    assert_eq!(l.charge(1, c, Resource::Pages, 2 - c_pages), Ok(()));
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

#[cfg(loom)]
#[test]
fn loom_a_move_against_a_charge() {
    bounded().check(a_move_against_a_charge);
}

#[cfg(loom)]
#[test]
fn loom_a_stocked_move_against_a_drain() {
    bounded().check(a_stocked_move_against_a_drain);
}

#[cfg(shuttle)]
#[test]
fn shuttle_a_stocked_move_against_a_drain() {
    shuttle::check_pct(a_stocked_move_against_a_drain, 20000, 3);
}

#[cfg(shuttle)]
#[test]
fn shuttle_a_move_against_a_charge() {
    known_pct(a_move_against_a_charge, 0, 3, 20); // (`fault-ledger-transfer-charges-all`)
    shuttle::check_pct(a_move_against_a_charge, 20000, 3);
}

#[cfg(loom)]
#[test]
fn loom_charge_against_lowering() {
    bounded().check(charge_against_lowering);
}

/// T346 (OD160): a search of shuttle's PCT scheduler from a fixed seed (`PctScheduler::new_from_seed`), run before the random-seeded search so that a fault's
/// negative control is caught on every run: the same seed and count give the same schedules every time. Each count is a few times the iterations the seed
/// needed to show the fault when it was chosen. Without the fault the search is a few more schedules. When a change moves the schedules and a control is no
/// longer caught (`scripts/neg_control.sh` says so), run the control's command with the fault and a larger count, and put the smallest that catches it, times a few, here.
#[cfg(shuttle)]
fn known_pct(f: impl Fn() + Send + Sync + 'static, seed: u64, depth: usize, iterations: usize) {
    shuttle::Runner::new(
        shuttle::scheduler::PctScheduler::new_from_seed(seed, depth, iterations),
        Default::default(),
    )
    .run(f);
}

#[cfg(shuttle)]
#[test]
fn shuttle_charge_against_lowering() {
    known_pct(charge_against_lowering, 0, 3, 100); // (`fault-ledger-charge-no-remark`)
    shuttle::check_pct(charge_against_lowering, 20000, 3);
}

#[cfg(loom)]
#[test]
fn loom_credit_against_lowering() {
    bounded().check(credit_against_lowering);
}

#[cfg(shuttle)]
#[test]
fn shuttle_credit_against_lowering() {
    known_pct(credit_against_lowering, 0, 3, 100); // (`fault-ledger-no-recheck`)
    shuttle::check_pct(credit_against_lowering, 20000, 3);
}

#[cfg(loom)]
#[test]
fn loom_clear_against_lowering() {
    bounded().check(clear_against_lowering);
}

#[cfg(shuttle)]
#[test]
fn shuttle_clear_against_lowering() {
    known_pct(clear_against_lowering, 0, 3, 200); // (`fault-ledger-clear-unversioned`)
    shuttle::check_pct(clear_against_lowering, 20000, 3);
}

#[cfg(loom)]
#[test]
fn loom_credit_against_drain() {
    bounded().check(credit_against_drain);
}

#[cfg(shuttle)]
#[test]
fn shuttle_credit_against_drain() {
    shuttle::check_pct(credit_against_drain, 20000, 3);
}

#[cfg(loom)]
#[test]
fn loom_a_stale_hint_against_a_drain() {
    bounded().check(a_stale_hint_against_a_drain);
}

#[cfg(shuttle)]
#[test]
fn shuttle_a_stale_hint_against_a_drain() {
    shuttle::check_pct(a_stale_hint_against_a_drain, 20000, 3);
}

#[cfg(loom)]
#[test]
fn loom_a_busy_hinted_cell_against_a_refill() {
    bounded().check(a_busy_hinted_cell_against_a_refill);
}

#[cfg(shuttle)]
#[test]
fn shuttle_a_busy_hinted_cell_against_a_refill() {
    shuttle::check_pct(a_busy_hinted_cell_against_a_refill, 20000, 3);
}

#[cfg(loom)]
#[test]
fn loom_eviction_against_death() {
    bounded().check(eviction_against_death);
}

#[cfg(shuttle)]
#[test]
fn shuttle_eviction_against_death() {
    shuttle::check_pct(eviction_against_death, 20000, 3);
}

#[cfg(loom)]
#[test]
fn loom_release_against_a_drain() {
    bounded().check(release_against_a_drain);
}

#[cfg(shuttle)]
#[test]
fn shuttle_release_against_a_drain() {
    shuttle::check_pct(release_against_a_drain, 20000, 3);
}

#[cfg(shuttle)]
#[test]
fn shuttle_chargers_and_a_drainer() {
    shuttle::check_pct(chargers_and_a_drainer, 20000, 3);
}

#[cfg(shuttle)]
#[test]
fn shuttle_death_against_a_refusal() {
    known_pct(death_against_a_refusal, 0, 3, 20); // (`fault-ledger-take-no-busy`)
    shuttle::check_pct(death_against_a_refusal, 20000, 3);
}
