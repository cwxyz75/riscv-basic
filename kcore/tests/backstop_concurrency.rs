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
        let b = Arc::new(Backstop::new(2, 4, 3));
        assert!(b.reserve(2));
        let takers: Vec<_> = (0..2)
            .map(|h| {
                let b = b.clone();
                thread::spawn(move || {
                    let got = b.reserve(h);
                    assert!(b.reserved() <= 2);
                    u64::from(got)
                })
            })
            .collect();
        let r = {
            let b = b.clone();
            thread::spawn(move || b.release(2))
        };
        r.join().unwrap();
        let got: u64 = takers.into_iter().map(|t| t.join().unwrap()).sum();
        assert!(got <= 2);
        assert_eq!(b.reserved(), got + b.stocked());
    });
}
