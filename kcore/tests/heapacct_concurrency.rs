//! LGS2 (OD313, OD341): the heap's account as atomics (`AtomicHeapAccount`) under loom: every change of the headroom word is one
//! compare-and-swap, so concurrent payments, top-ups and grants each land once. Run with
//!   RUSTFLAGS="--cfg loom" cargo test -p kcore --release --test heapacct_concurrency
//! (`make os-models-ledger` runs it, and the negative control). Without the cfg this file is empty.
//! - **Two payments for the last unit**: exactly one is paid from the headroom; the other, class R, is refused.
//! - **A payment against a top-up and a grant**: the headroom ends at what the three moves make, the promised part at the grant.
//!
//! Negative control: `fault-heapacct-load-store` (the word read, then stored in place of the compare-and-swap: a payment between the two is
//! lost) must fail it.
#![cfg(loom)]

use kcore::heapacct::{AtomicHeapAccount, Paid};
use kcore::palloc::Class;
use loom::{sync::Arc, thread};

fn bounded() -> loom::model::Builder {
    let mut b = loom::model::Builder::new();
    b.preemption_bound = Some(3);
    b
}

#[test]
fn two_payments_for_the_last_unit() {
    bounded().check(|| {
        let a = Arc::new(AtomicHeapAccount::new());
        a.top_up(1);
        let h = {
            let a = a.clone();
            thread::spawn(move || a.pay(1, Class::R))
        };
        let x = a.pay(1, Class::R);
        let y = h.join().unwrap();
        let paid = [x, y]
            .iter()
            .filter(|p| **p == Some(Paid::Headroom))
            .count();
        assert_eq!(paid, 1, "one unit paid {paid} times");
        assert_eq!(a.headroom(), 0);
    });
}

#[test]
fn a_payment_against_a_top_up_and_a_grant() {
    bounded().check(|| {
        let a = Arc::new(AtomicHeapAccount::new());
        a.top_up(2);
        let h1 = {
            let a = a.clone();
            thread::spawn(move || a.top_up(3))
        };
        let h2 = {
            let a = a.clone();
            thread::spawn(move || a.grant(4))
        };
        assert_eq!(a.pay(2, Class::R), Some(Paid::Headroom));
        h1.join().unwrap();
        h2.join().unwrap();
        assert_eq!((a.headroom(), a.promised(), a.ordinary()), (7, 4, 3));
    });
}
