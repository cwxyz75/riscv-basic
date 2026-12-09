//! MLK4: the payment side of a refill of the heap's run cache (`runcache::pay_batch`, `unpay_untaken`; the kernel's `heap::refill_runs` calls them under `HEAP`).
//! The first run is paid as a request is; the others only from headroom that stays above the low mark; what paid for runs the leaf did not give goes back as it
//! was paid (a class-N draw is undrawn, headroom is topped up), so the account balances whatever the leaf gave. Mutation-checked by hand on the real functions (the
//! low-mark test removed from `pay_batch`; the first payment unpaid as headroom in `unpay_untaken`: two tests fail on each); the `control_` tests show what
//! the mutants do to the account.

use kcore::heapacct::{AtomicHeapAccount, Paid};
use kcore::palloc::Class;
use kcore::runcache::{pay_batch, unpay_untaken};

const LOW: u64 = 512;

fn account(headroom: u64) -> AtomicHeapAccount {
    let a = AtomicHeapAccount::new();
    a.top_up(headroom);
    a
}

#[test]
fn the_extra_runs_stop_at_the_low_mark() {
    let a = account(LOW + 3);
    let (k, first) = pay_batch(&a, 1, Class::R, 8, LOW);
    assert_eq!(
        k, 3,
        "paid while headroom stays at or above the low mark after them"
    );
    assert_eq!(first, Some(Paid::Headroom));
    assert_eq!(a.ordinary(), LOW);
}

#[test]
fn the_first_run_is_paid_below_the_mark_and_a_second_is_not() {
    let a = account(2);
    let (k, first) = pay_batch(&a, 1, Class::R, 8, LOW);
    assert_eq!((k, first), (1, Some(Paid::Headroom)));
    assert_eq!(a.ordinary(), 1);
}

#[test]
fn class_r_with_no_headroom_pays_nothing() {
    let a = account(0);
    assert_eq!(pay_batch(&a, 4, Class::R, 4, LOW), (0, None));
    assert_eq!((a.ordinary(), a.drawn()), (0, 0));
}

#[test]
fn class_n_draws_the_reserve_for_its_one_run_and_undraws_it_when_the_leaf_gives_none() {
    let a = account(0);
    let (k, first) = pay_batch(&a, 2, Class::N, 1, LOW);
    assert_eq!((k, first), (1, Some(Paid::Reserve)));
    assert_eq!(a.drawn(), 2);
    unpay_untaken(&a, 2, first, k, 0);
    assert_eq!(
        (a.drawn(), a.ordinary()),
        (0, 0),
        "the reserve is repaid, headroom is not credited"
    );
}

#[test]
fn a_short_batch_gives_back_exactly_what_the_missing_runs_cost() {
    for want in 1..=8usize {
        for got in 0..=want {
            let a = account(LOW + 64);
            let before = a.ordinary();
            let (k, first) = pay_batch(&a, 2, Class::R, want, LOW);
            assert_eq!(k, want);
            assert_eq!(a.ordinary(), before - 2 * k as u64);
            unpay_untaken(&a, 2, first, k, got.min(k));
            assert_eq!(
                a.ordinary(),
                before - 2 * got.min(k) as u64,
                "want {want}, got {got}"
            );
            assert_eq!(a.drawn(), 0);
        }
    }
}

#[test]
fn a_class_n_first_run_that_is_not_given_is_undrawn_even_with_extra_headroom_runs() {
    // (class N takes one run, but the helper is also used for class R after a draw: the first payment keeps its kind)
    let a = account(0);
    let (k, first) = pay_batch(&a, 1, Class::N, 1, LOW);
    a.top_up(LOW + 8);
    unpay_untaken(&a, 1, first, k, 0);
    assert_eq!((a.drawn(), a.ordinary()), (0, LOW + 8));
}

/// Negative control: giving the first run's payment back as headroom, whatever it was, strands a class-N draw (the reserve stays drawn) and credits headroom
/// that was never paid. Run by hand on the real function, with `unpay_untaken` changed to unpay the first run as headroom, `a_class_n_first_run...` and `class_n_draws...` fail.
#[test]
fn control_a_mutant_that_unpays_everything_as_headroom_strands_the_reserve() {
    let a = account(0);
    let (k, _first) = pay_batch(&a, 2, Class::N, 1, LOW);
    for _ in 0..k {
        a.unpay(2, Paid::Headroom); // (the mutant)
    }
    assert_ne!(
        (a.drawn(), a.ordinary()),
        (0, 0),
        "the mutant is caught: the draw stays and headroom grew"
    );
}

/// Negative control: a batch that pays its extra runs past the low mark (the mutant: a low mark of 0) leaves the headroom under it.
#[test]
fn control_a_mutant_without_the_low_mark_goes_below_it() {
    let a = account(LOW + 3);
    let (k, _) = pay_batch(&a, 1, Class::R, 8, 0);
    assert_eq!(k, 8);
    assert!(
        a.ordinary() < LOW,
        "the mutant is caught: headroom is under the low mark"
    );
}
