//! The client's table of posted accepts (NLIM3): indexed by cookie, and a cookie never repeats a live one.

use svc::PostedSet;

/// Map operations for `n` posts (each a cookie and an insert) and `n` takes in a scrambled order: the most any one call took.
fn steps(n: u32) -> u64 {
    let mut p: PostedSet<u32> = PostedSet::new();
    let mut worst = 0;
    let mut cookies = vec![];
    for i in 0..n {
        let before = p.ops();
        let c = p.fresh_cookie();
        p.insert(c, i).unwrap();
        worst = worst.max(p.ops() - before);
        cookies.push(c);
    }
    for k in 0..n as usize {
        let c = cookies[(k * 7919) % n as usize];
        if let Some(v) = p.take(c) {
            let before = p.ops();
            let c2 = p.fresh_cookie();
            p.insert(c2, v).unwrap();
            worst = worst.max(p.ops() - before);
            let before = p.ops();
            p.take(c2);
            worst = worst.max(p.ops() - before);
        }
    }
    worst
}

#[test]
fn a_post_and_a_take_cost_the_same_at_any_size() {
    let (small, big) = (steps(100), steps(20_000));
    assert!(
        small <= 2 && big <= 2,
        "a call took {small} / {big} map operations"
    );
}

#[test]
fn a_cookie_is_never_a_live_one_and_never_zero_across_the_wrap() {
    let mut p: PostedSet<()> = PostedSet::new();
    p.set_next(u32::MAX - 1);
    p.insert(u32::MAX, ()).unwrap();
    p.insert(1, ()).unwrap();
    p.insert(2, ()).unwrap();
    let mut got = vec![];
    for _ in 0..3 {
        let c = p.fresh_cookie();
        p.insert(c, ()).unwrap();
        got.push(c);
    }
    assert_eq!(
        got,
        [u32::MAX - 1, 3, 4],
        "skips the live MAX, the zero, and the live 1 and 2"
    );
    assert_eq!(p.len(), 6);
}
