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
    known_pct(fill_against_a_lowering, 0, 3, 100); // (`fault-commit-no-recheck`)
    shuttle::check_pct(fill_against_a_lowering, 20000, 3);
}

#[cfg(shuttle)]
#[test]
fn shuttle_input_against_moves() {
    shuttle::check_pct(input_against_moves, 20000, 3);
}

// Fable review of LGS2 (findings 2, 3 and 4): three races with more steps, under shuttle's random-priority search only.

/// A refusal summing against a credit's merge and a stock that is taken between its add and its look: hart 1 holds 8 of stock, 92 is
/// committed against a limit of 100; hart 0 charges 5 while another thread credits, charges and takes stock so that the exact count never
/// passes 92. The 5 is always admitted. Negative controls `fault-commit-settle-after-add` (the look after the failed add) and
/// `fault-commit-merge-unmarked` (a merge outside `filling`) must fail it.
#[cfg(shuttle)]
fn refusal_against_a_merge() {
    let c = Commit::new(Box::new(HostHarts::new(3)), 8);
    c.set_ram(100);
    c.charge_on(1, 1).unwrap(); // a fill: charged 9, hart 1 holds 8, committed 1
    c.charge_on(2, 91).unwrap(); // exact: charged 100, committed 92
    assert_eq!((c.charged(), c.stock(), c.committed()), (100, 8, 92));
    let c = Arc::new(c);
    let b = {
        let c = c.clone();
        thread::spawn(move || {
            c.credit_on(0, 7); // committed 85
            c.charge_on(2, 4).unwrap(); // 89
            c.credit_on(2, 8); // 81
            c.charge_on(0, 7).unwrap(); // 88
        })
    };
    let a = c.charge_on(0, 5).is_ok();
    b.join().unwrap();
    assert!(a, "refused though the exact count never passed 92 of 100");
    assert_eq!(c.committed(), 93);
}

/// A credit's flush past the cap against a drain of the same cell: no reading of the pressure input sees `stocked` with the flushed cell's
/// counted half and not the move that publishes it (the exact room is 956 or 959; the counted lag allows down to 950). Negative control
/// `fault-commit-flush-outside-move` must fail it.
#[cfg(shuttle)]
fn flush_against_a_drain() {
    let c = Commit::new(Box::new(HostHarts::new(2)), 4);
    c.set_ram(1000);
    c.charge_on(0, 50).unwrap(); // a batch or more: exact, no stock
    c.credit_on(0, 3);
    c.credit_on(0, 3); // hart 0's cell holds 6, counted 0; committed 44
    assert_eq!((c.stock(), c.committed()), (6, 44));
    let c = Arc::new(c);
    let b = {
        let c = c.clone();
        thread::spawn(move || {
            c.credit_on(0, 3); // past the cap: a flush; committed 41
        })
    };
    let d = {
        let c = c.clone();
        thread::spawn(move || c.drain())
    };
    for _ in 0..3 {
        if let Some((room, _)) = c.input_room(|| 0) {
            assert!((950..=959).contains(&room), "the input read {room}");
        }
    }
    b.join().unwrap();
    d.join().unwrap();
}

/// A note that meets a move whose end does not note (the grant handed to the heap): at rest the pressure cell holds what the books say.
/// Negative control `fault-machine-note-gives-up` must fail it.
#[cfg(shuttle)]
fn note_against_a_quiet_move() {
    let cell: &'static kcore::pressure::PressureCell =
        Box::leak(Box::new(kcore::pressure::PressureCell::new()));
    let m = Arc::new(kcore::machine::Machine::new(
        Box::new(HostHarts::new(2)),
        8,
        Box::new(kcore::swapmap::NoStore),
        Some(cell),
    ));
    m.set_commit_limit(1000);
    m.charge_heap_grant(8).unwrap();
    assert_eq!(cell.room(), 992);
    let b = {
        let m = m.clone();
        thread::spawn(move || {
            m.take_heap_grant();
        })
    };
    m.charge(100).unwrap();
    b.join().unwrap();
    assert_eq!(m.commit_room(), 892);
    assert_eq!(
        cell.room(),
        892,
        "the cell at rest is not what the books say"
    );
}

#[cfg(shuttle)]
#[test]
fn shuttle_refusal_against_a_merge() {
    // (`fault-commit-settle-after-add`: the random scheduler's seeds; `fault-commit-merge-unmarked`: the PCT scheduler's, depth 6, from seeds that showed it in
    // fewer than 300 iterations each)
    known_schedules(
        refusal_against_a_merge,
        &[14497799645841732320, 4895248997514603726],
    );
    known_pct(refusal_against_a_merge, 7, 6, 1000);
    known_pct(refusal_against_a_merge, 9, 6, 1000);
    shuttle::check_random(refusal_against_a_merge, 50000);
    shuttle::check_pct(refusal_against_a_merge, 300000, 6);
}

#[cfg(shuttle)]
#[test]
fn shuttle_flush_against_a_drain() {
    known_pct(flush_against_a_drain, 0, 4, 100); // (`fault-commit-flush-outside-move`)
    shuttle::check_pct(flush_against_a_drain, 300000, 4);
}

#[cfg(shuttle)]
#[test]
fn shuttle_note_against_a_quiet_move() {
    known_pct(note_against_a_quiet_move, 0, 3, 20); // (`fault-machine-note-gives-up`)
    shuttle::check_pct(note_against_a_quiet_move, 20000, 3);
}

/// Two refusals summing at once (the Opus re-review): each drains, and one may read a cell the other has taken but not yet given back to
/// `charged`. 92 is committed against a limit of 100 with hart 1's stock of 8; two charges of 4 both fit and both are admitted. Negative
/// control `fault-commit-drain-unmarked` must fail it.
#[cfg(shuttle)]
fn two_refusals_against_a_drain() {
    let c = Commit::new(Box::new(HostHarts::new(3)), 8);
    c.set_ram(100);
    c.charge_on(1, 1).unwrap(); // a fill: charged 9, hart 1 holds 8
    c.charge_on(2, 91).unwrap(); // charged 100, committed 92
    let c = Arc::new(c);
    let b = {
        let c = c.clone();
        thread::spawn(move || c.charge_on(2, 4).is_ok())
    };
    let a = c.charge_on(0, 4).is_ok();
    let b = b.join().unwrap();
    assert!(a && b, "refused though 92 + 4 + 4 <= 100 (a {a}, b {b})");
    assert_eq!(c.committed(), 100);
}

#[cfg(shuttle)]
#[test]
fn shuttle_two_refusals_against_a_drain() {
    known_pct(two_refusals_against_a_drain, 0, 3, 200); // (`fault-commit-drain-unmarked`)
    shuttle::check_pct(two_refusals_against_a_drain, 20000, 3);
}
