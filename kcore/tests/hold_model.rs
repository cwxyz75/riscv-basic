//! STR1, STR14: the rules of a hold (`kcore::hold`) over a `Vec` queue and the host donation graph: the hand-over in order, with the lend through the hold's node following the holder,
//! and a waiter that leaves taking its priority with it. The priorities in depth are `hold_prio_model.rs`; the concurrency of the hold is `hold_loom.rs`.
use kcore::donate::{self, host::HostGraph};
use kcore::hold::{Acquired, HoldState, Queue, VecQueue};

#[test]
fn handed_over_in_order_and_the_lend_follows() {
    let mut g = HostGraph::new();
    for (t, p) in [(1, 2), (2, 5), (3, 9), (4, 1)] {
        g.add(t, p);
    }
    let (mut h, mut q) = (HoldState::new(g.make_hold()), VecQueue::default());
    let r = &mut 0u32;
    let n: Vec<usize> = [2, 3, 4].iter().map(|&t| q.make(t)).collect();
    assert_eq!(
        h.acquire(&mut VecQueue::default(), &g, 0, 1, &mut |_| {}, r),
        Acquired::Held
    );
    for &i in &n {
        let t = q.who(i);
        assert_eq!(
            h.acquire(&mut q, &g, i, t, &mut |_| {}, r),
            Acquired::Queued
        );
    }
    // the holder (priority 2) runs at the best of the waiters (9): every waiter lends to the hold's node, and the node to the holder
    assert_eq!(donate::eff(&g, 1), Some(9));
    assert_eq!(donate::target(&g, 2), Some(h.node()));
    assert_eq!(donate::target(&g, 3), Some(h.node()));
    assert_eq!(donate::target(&g, h.node()), Some(1));
    assert_eq!(h.release(&mut q, &g, 1, &mut |_| {}, r), Some(2));
    assert!(q.granted(n[0]));
    assert_eq!(donate::eff(&g, 1), Some(2));
    assert_eq!(donate::eff(&g, 2), Some(9));
    assert_eq!(donate::target(&g, 2), None);
    assert_eq!(donate::target(&g, h.node()), Some(2));
    assert_eq!(h.release(&mut q, &g, 2, &mut |_| {}, r), Some(3));
    assert_eq!(donate::eff(&g, 3), Some(9));
    assert_eq!(h.release(&mut q, &g, 3, &mut |_| {}, r), Some(4));
    assert_eq!(donate::target(&g, h.node()), None);
    assert_eq!(h.release(&mut q, &g, 4, &mut |_| {}, r), None);
    assert!(h.is_free());
    assert_eq!(*r, 0);
    donate::audit(&g, &g.tids()).unwrap();
}

#[test]
fn a_waiter_that_leaves_takes_its_priority_with_it() {
    let mut g = HostGraph::new();
    for (t, p) in [(1, 2), (2, 3), (3, 9)] {
        g.add(t, p);
    }
    let (mut h, mut q) = (HoldState::new(g.make_hold()), VecQueue::default());
    let r = &mut 0u32;
    let _ = h.acquire(&mut VecQueue::default(), &g, 0, 1, &mut |_| {}, r);
    let (a, b) = (q.make(2), q.make(3));
    let _ = h.acquire(&mut q, &g, a, 2, &mut |_| {}, r);
    let _ = h.acquire(&mut q, &g, b, 3, &mut |_| {}, r);
    assert_eq!(donate::eff(&g, 1), Some(9));
    // the best waiter is killed: the holder drops to the next best
    assert!(h.leave(&mut q, &g, b, false, &mut |_| {}, &mut 0));
    assert_eq!(donate::eff(&g, 1), Some(3));
    // the last waiter is killed: nobody lends, and the node's edge to the holder ends
    assert!(h.leave(&mut q, &g, a, false, &mut |_| {}, &mut 0));
    assert_eq!(donate::eff(&g, 1), Some(2));
    assert_eq!(donate::eff(&g, 2), Some(3));
    assert_eq!(donate::target(&g, h.node()), None);
    assert_eq!(h.release(&mut q, &g, 1, &mut |_| {}, r), None);
    donate::audit(&g, &g.tids()).unwrap();
}
