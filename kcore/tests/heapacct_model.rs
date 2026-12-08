//! LGS2 (OD313, OD341): the heap's account as atomics (`AtomicHeapAccount`) against the locked one it replaced (`HeapAccount`, the reference).
//! The same random operations on both (payments of both classes, promised builds, their undoing, grants, the setting of the promised part,
//! give-backs, top-ups, surplus and partial takes, repays), one thread: every answer and every reading (headroom, promised, ordinary, drawn,
//! the most drawn, the floor, the charge for a heap) is the reference's after every step. The concurrent half is `heapacct_concurrency`.
mod common;
use common::{Rng, SEEDS};
use kcore::heapacct::{AtomicHeapAccount, HeapAccount};
use kcore::palloc::Class;

fn same(a: &AtomicHeapAccount, r: &HeapAccount, seed: u64, step: usize) {
    let got = (
        a.headroom(),
        a.promised(),
        a.ordinary(),
        a.drawn(),
        a.drawn_most(),
        a.floor(100),
        a.charge_for(37),
    );
    let want = (
        r.headroom(),
        r.promised(),
        r.ordinary(),
        r.drawn(),
        r.drawn_most(),
        r.floor(100),
        r.charge_for(37),
    );
    assert_eq!(got, want, "seed {seed} step {step}");
}

#[test]
fn the_atomic_account_keeps_the_locked_ones_books() {
    for seed in 0..SEEDS {
        let mut rng = Rng::new(seed);
        let a = AtomicHeapAccount::new();
        let mut r = HeapAccount::new();
        for step in 0..300 {
            let n = rng.below(12);
            match rng.below(12) {
                0 | 1 => {
                    let class = if rng.chance(50) { Class::N } else { Class::R };
                    let pa = a.pay(n, class);
                    assert_eq!(pa, r.pay(n, class), "seed {seed} step {step}: pay {n}");
                    // undo some, as a take whose frames were not there
                    if let (Some(p), true) = (pa, rng.chance(20)) {
                        a.unpay(n, p);
                        r.unpay(n, p);
                    }
                }
                2 => {
                    let p = a.pay_promised(n);
                    assert_eq!(
                        p,
                        r.pay_promised(n),
                        "seed {seed} step {step}: pay_promised {n}"
                    );
                    if rng.chance(20) {
                        a.unpay(n, p);
                        r.unpay(n, p);
                    }
                }
                3 => {
                    a.grant(n);
                    r.grant(n);
                }
                4 => {
                    let u = rng.below(40);
                    a.set_promised(u);
                    r.set_promised(u);
                }
                5 => {
                    a.give_back(n);
                    r.give_back(n);
                }
                6 => {
                    a.give_back_promised(n);
                    r.give_back_promised(n);
                }
                7 | 8 => {
                    a.top_up(n * 3);
                    r.top_up(n * 3);
                }
                9 => {
                    let t = rng.below(30);
                    assert_eq!(
                        a.surplus(t),
                        r.surplus(t),
                        "seed {seed} step {step}: surplus {t}"
                    );
                }
                10 => {
                    // a partial take is the reference's surplus above what stays
                    let k = r.ordinary().min(n);
                    assert_eq!(r.surplus(r.ordinary() - k), k);
                    assert_eq!(a.take(n), k, "seed {seed} step {step}: take {n}");
                }
                _ => {
                    // a repay: how many were still drawn
                    let k = r.drawn().min(n);
                    r.repay(n);
                    assert_eq!(a.repay(n), k, "seed {seed} step {step}: repay {n}");
                }
            }
            same(&a, &r, seed, step);
            assert_eq!(a.shortfall(n), r.shortfall(n));
        }
    }
}
