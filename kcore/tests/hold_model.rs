//! STR1: the rules of a hold (`kcore::hold`) over a `Vec` queue and the host donation graph: the hand-over in order, with the lend following the first waiter, and a waiter that leaves
//! taking its priority with it. The concurrency of the hold is `hold_loom.rs`.
use kcore::donate::{self, host::HostGraph};
use kcore::hold::{Acquired, HoldState, Queue, VecQueue};

#[test]
fn handed_over_in_order_and_the_lend_follows() {
    let mut g = HostGraph::new();
    for (t, p) in [(1, 2), (2, 5), (3, 9), (4, 1)] {
        g.add(t, p);
    }
    let (mut h, mut q) = (HoldState::new(), VecQueue::default());
    let n: Vec<usize> = [(2, 5), (3, 9), (4, 1)]
        .iter()
        .map(|&(t, p)| q.make(t, p))
        .collect();
    assert_eq!(
        h.acquire(&mut VecQueue::default(), &g, 0, 1, &mut |_| {}),
        Acquired::Held
    );
    for &i in &n {
        let t = q.who(i).0;
        assert_eq!(h.acquire(&mut q, &g, i, t, &mut |_| {}), Acquired::Queued);
    }
    // the holder (priority 2) runs at the best of the waiters (9), through the first waiter's one edge
    assert_eq!(donate::eff(&g, 1), Some(9));
    assert_eq!(donate::target(&g, 2), Some(1));
    assert_eq!(donate::target(&g, 3), None);
    assert_eq!(h.release(&mut q, &g, 1, &mut |_| {}), Some(2));
    assert!(q.granted(n[0]));
    assert_eq!(donate::eff(&g, 1), Some(2));
    assert_eq!(donate::eff(&g, 2), Some(9));
    assert_eq!(donate::target(&g, 3), Some(2));
    assert_eq!(h.release(&mut q, &g, 2, &mut |_| {}), Some(3));
    assert_eq!(donate::eff(&g, 3), Some(9));
    assert_eq!(h.release(&mut q, &g, 3, &mut |_| {}), Some(4));
    assert_eq!(h.release(&mut q, &g, 4, &mut |_| {}), None);
    assert!(h.is_free());
    donate::audit(&g, &g.tids()).unwrap();
}

#[test]
fn a_waiter_that_leaves_takes_its_priority_with_it() {
    let mut g = HostGraph::new();
    for (t, p) in [(1, 2), (2, 3), (3, 9)] {
        g.add(t, p);
    }
    let (mut h, mut q) = (HoldState::new(), VecQueue::default());
    let _ = h.acquire(&mut VecQueue::default(), &g, 0, 1, &mut |_| {});
    let (a, b) = (q.make(2, 3), q.make(3, 9));
    let _ = h.acquire(&mut q, &g, a, 2, &mut |_| {});
    let _ = h.acquire(&mut q, &g, b, 3, &mut |_| {});
    assert_eq!(donate::eff(&g, 1), Some(9));
    // the best waiter is killed: the holder drops to the next best
    assert!(h.leave(&mut q, &g, b, false, &mut |_| {}));
    assert_eq!(donate::eff(&g, 1), Some(3));
    // the first waiter is killed: nobody lends
    assert!(h.leave(&mut q, &g, a, false, &mut |_| {}));
    assert_eq!(donate::eff(&g, 1), Some(2));
    assert_eq!(donate::eff(&g, 2), Some(3));
    assert_eq!(h.release(&mut q, &g, 1, &mut |_| {}), None);
    donate::audit(&g, &g.tids()).unwrap();
}
