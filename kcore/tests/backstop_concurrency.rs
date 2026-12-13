//! OLF1: the backstop under the model checkers. `RUSTFLAGS="--cfg loom" cargo test -p kcore --release --test backstop_concurrency`.
#![cfg(any(loom, shuttle))]

use kcore::backstop::Backstop;

#[cfg(loom)]
use loom::{sync::Arc, thread};
#[cfg(shuttle)]
use shuttle::{sync::Arc, thread};

fn explore(f: impl Fn() + Send + Sync + 'static) {
    #[cfg(loom)]
    loom::model(f);
    #[cfg(shuttle)]
    shuttle::check_random(f, 3000);
}

/// Two harts reserve at the limit while a third releases: the units out never pass the limit, and what is granted is backed by a unit.
#[test]
fn two_reserving_at_the_limit_and_one_releasing_never_pass_it() {
    explore(|| {
        let b = Arc::new(Backstop::new(4, 3));
        assert!(b.reserve(2, 2));
        let takers: Vec<_> = (0..2)
            .map(|h| {
                let b = b.clone();
                thread::spawn(move || {
                    let got = b.reserve(h, 2);
                    assert!(b.reserved() <= 2);
                    u64::from(got)
                })
            })
            .collect();
        let r = {
            let b = b.clone();
            thread::spawn(move || b.release(2, 2))
        };
        r.join().unwrap();
        let got: u64 = takers.into_iter().map(|t| t.join().unwrap()).sum();
        assert!(got <= 2);
        assert_eq!(b.reserved(), got + b.stocked());
    });
}

/// The window between a refill's add and its stocking (OLF1): with room for exactly both, a reservation that runs beside another hart's refill is
/// never refused (the refill's batch is on its way to a stock, where the drain finds it).
#[test]
fn a_reservation_beside_a_refill_is_not_refused_below_the_limit() {
    explore(|| {
        // (32 over two harts: a refill of two; 30 are out, so two are left)
        let b = Arc::new(Backstop::new(2, 2));
        for _ in 0..30 {
            assert!(b.reserve(0, 32));
        }
        assert_eq!((b.reserved(), b.stocked()), (30, 0));
        let other = {
            let b = b.clone();
            thread::spawn(move || assert!(b.reserve(1, 32)))
        };
        assert!(b.reserve(0, 32));
        other.join().unwrap();
        assert_eq!((b.reserved(), b.stocked()), (32, 0));
        assert!(!b.reserve(1, 32));
    });
}

/// The window between a drain's emptying of a stock and its subtraction (OLF1 review): with two units free and two harts asking, neither is refused,
/// although each may drain the stock the other is about to need.
#[test]
fn a_reservation_beside_a_drain_is_not_refused_below_the_limit() {
    explore(|| {
        // (72 over three harts: a refill of three; 70 units are out on hart 2 with two stocked there)
        let b = Arc::new(Backstop::new(3, 3));
        for _ in 0..70 {
            assert!(b.reserve(2, 72));
        }
        assert_eq!((b.reserved(), b.stocked()), (72, 2));
        let other = {
            let b = b.clone();
            thread::spawn(move || b.reserve(1, 72))
        };
        let here = b.reserve(0, 72);
        assert!(other.join().unwrap() && here, "refused below the limit");
    });
}
