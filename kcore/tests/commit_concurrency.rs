//! LGS2 (OD313, OD341): the machine's commit counter (`kcore::commit`) under the concurrency checkers. Run with
//!   RUSTFLAGS="--cfg loom"    cargo test -p kcore --release --test commit_concurrency
//!   RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test commit_concurrency
//! (`make os-models-ledger` runs both, and the negative controls). Without either cfg this file is empty.
//!
//! Small counters (a batch of 2, two cells) so that every path runs in a few steps:
//! - **Two charges near the limit.** The limit is 3; two harts charge 2 each (charges of a batch or more go to the counter exactly): exactly one is
//!   admitted. Negative control `fault-commit-check-then-add` (a charge that looks, then adds) must fail it.
//! - **A stocked charge against a refusal's drain.** Hart 0 holds a stock; it charges from it while hart 1 makes a charge that only fits once the
//!   stock is summed. Both are admitted (the exact count admits both), and the exact report is every charge. Negative control
//!   `fault-commit-take-store` (a stock take that stores what it read less the request: a drain between the two is undone) must fail it.
//! - **A fill against a lowering.** Hart 0's charge fills its cell under the old limit while hart 1 lowers the limit to what is committed: no stock is
//!   left to pass the new limit, so a later charge is refused. Negative control `fault-commit-no-recheck` (a fill that does not look again).
//! - **The pressure input against a fill, a merge and a drain**: any reading the input gives is a room the exact count had at some moment, never a transfer
//!   half done.
#![cfg(any(loom, shuttle))]

use kcore::commit::{Commit, HostHarts};

#[cfg(loom)]
use loom::{sync::Arc, thread};
#[cfg(shuttle)]
use shuttle::{sync::Arc, thread};

fn small(ram: u64) -> Arc<Commit> {
    let c = Commit::new(Box::new(HostHarts::new(2)), 2);
    c.set_ram(ram);
    Arc::new(c)
}

fn two_charges_near_the_limit() {
    let c = small(3);
    let h = {
        let c = c.clone();
        thread::spawn(move || c.charge_on(1, 2).is_ok() as u64)
    };
    let a = c.charge_on(0, 2).is_ok() as u64;
    let b = h.join().unwrap();
    assert_eq!(a + b, 1, "two charges of 2 against a limit of 3");
    assert_eq!(c.committed(), 2);
}

fn stocked_charge_against_a_drain() {
    let c = small(10);
    // hart 0 stocks: 1 used, a batch of 2 in its cell (the fill is clear of the slack: 3 <= 10 - 4)
    c.charge_on(0, 1).unwrap();
    assert_eq!((c.charged(), c.stock()), (3, 2));
    let h = {
        let c = c.clone();
        // 8 more fits the exact count (1 + 1 + 8 = 10) but not the estimate (3 + 8): the stock is summed
        thread::spawn(move || c.charge_on(1, 8).is_ok())
    };
    let a = c.charge_on(0, 1).is_ok();
    let b = h.join().unwrap();
    assert!(a && b, "the exact count admits both ({a}, {b})");
    assert_eq!(c.committed(), 10, "a charge lost or doubled");
    assert_eq!(c.charged(), c.committed() + c.stock());
}

fn fill_against_a_lowering() {
    let c = small(10);
    let h = {
        let c = c.clone();
        thread::spawn(move || c.set_ram(1))
    };
    let a = c.charge_on(0, 1).is_ok();
    h.join().unwrap();
    // under either limit the one page fits: admitted, and the machine is full
    assert!(a);
    assert_eq!(c.committed(), 1);
    assert!(
        c.charge_on(0, 1).is_err(),
        "a stock filled under the old limit passed the new one"
    );
}

fn input_against_moves() {
    let c = small(10);
    let h = {
        let c = c.clone();
        thread::spawn(move || {
            c.charge_on(1, 1).unwrap(); // a fill: 1 used, 2 stocked
            c.credit_on(1, 1); // a merge
            c.drain_hart(1); // a drain
        })
    };
    // the exact room is 10 or 9 (or 10 again); a merged credit is counted at the cell's next count, so no reading is below 9
    for _ in 0..2 {
        if let Some((room, _)) = c.input_room(|| 0) {
            assert!(
                (9..=10).contains(&room),
                "the input read a move half done: {room}"
            );
        }
    }
    h.join().unwrap();
    assert_eq!(c.input_room(|| 0).map(|r| r.0), Some(10));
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
fn loom_two_charges_near_the_limit() {
    bounded().check(two_charges_near_the_limit);
}

#[cfg(loom)]
#[test]
fn loom_stocked_charge_against_a_drain() {
    bounded().check(stocked_charge_against_a_drain);
}

#[cfg(loom)]
#[test]
fn loom_fill_against_a_lowering() {
    bounded().check(fill_against_a_lowering);
}

#[cfg(loom)]
#[test]
fn loom_input_against_moves() {
    bounded().check(input_against_moves);
}

#[cfg(shuttle)]
#[test]
fn shuttle_two_charges_near_the_limit() {
    shuttle::check_pct(two_charges_near_the_limit, 20000, 3);
}

#[cfg(shuttle)]
#[test]
fn shuttle_stocked_charge_against_a_drain() {
    shuttle::check_pct(stocked_charge_against_a_drain, 20000, 3);
}

#[cfg(shuttle)]
#[test]
fn shuttle_fill_against_a_lowering() {
    shuttle::check_pct(fill_against_a_lowering, 20000, 3);
}

#[cfg(shuttle)]
#[test]
fn shuttle_input_against_moves() {
    shuttle::check_pct(input_against_moves, 20000, 3);
}
