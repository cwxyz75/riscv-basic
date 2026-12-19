//! The cost of read requests does not grow with how many wait (AVR2, OD416 (3), KW1): the index's field reads and writes (`klock::waitlist::INDEX_VISITS`) of making one more
//! request wait, of closing one, and of the supply of a page that has one waiting, counted with 1,000 and with 100,000 other requests waiting for other pages of the same pager.
//! The three numbers at the large size are bounded by a constant over the logarithm of the number waiting, and are within a small factor of the small size's.
use abi::rights::Rights;
use klock::waitlist::INDEX_VISITS;
use std::sync::atomic::Ordering::Relaxed;

mod common;
use common::aread_rig::*;

fn visits() -> u64 {
    INDEX_VISITS.load(Relaxed)
}

/// (making a request wait, closing a waiting request, the supply of a page one request waits for) at `n` other requests waiting.
fn costs(n: u64) -> (u64, u64, u64) {
    let mut w = world();
    // (the host's registry holds 16,384 objects and a handle table 2^18 handles by default: room for n + 2 requests)
    w.us.shared.reg.set_caps(1 << 20, 1 << 30);
    let pages = n + 4;
    let (vmo, vh) = w.pager_vmo(pages);
    // (the requests are charged to a job of their own, with room for every one)
    let rj = w.rj.1;
    for p in 0..n {
        w.read_async([vh, p * PAGE, 8, rj, 0, 0]).unwrap();
    }
    let (_, src) = w.anon(1, 5);
    let v0 = visits();
    let mine = w.read_async([vh, n * PAGE, 8, rj, 0, 0]).unwrap();
    let make = visits() - v0;
    let v1 = visits();
    w.close(mine);
    let close = visits() - v1;
    // (one waiting for page n + 1: the supply of it ends one wait and hands one step over)
    let last = w.read_async([vh, (n + 1) * PAGE, 8, rj, 0, 0]).unwrap();
    let v2 = visits();
    w.supply(vh, n + 1, src);
    let supply = visits() - v2;
    assert_eq!(w.env.take_steps().len(), 1, "one request was handed over");
    w.close(last);
    // (the rest go: a close each)
    while let Some(&(h, _)) = w.live.last() {
        w.close(h);
    }
    let _ = vmo;
    (make, close, supply)
}

#[test]
fn making_closing_and_supplying_cost_the_same_at_every_size() {
    let _ = Rights::NONE;
    // (Miri runs the same code at sizes it can finish)
    let (n_small, n_big) = if cfg!(miri) {
        (50, 400)
    } else {
        (1_000, 100_000)
    };
    let (small, big) = (costs(n_small), costs(n_big));
    eprintln!("index visits (make, close, supply): {small:?} at 1,000 waiting, {big:?} at 100,000");
    // (log2 grows from 10 to 16.6: a factor under 1.7; allow 2)
    for (a, b, what) in [
        (small.0, big.0, "making a request wait"),
        (small.1, big.1, "closing a waiting request"),
        (small.2, big.2, "the supply of one page"),
    ] {
        assert!(a > 0, "{what}: the index was visited");
        assert!(
            b <= a * 2 + 16,
            "{what}: {a} index visits at 1,000 waiting, {b} at 100,000 (the cost grows with the number waiting)"
        );
        assert!(b < 600, "{what}: {b} index visits is not a handful");
    }
}
