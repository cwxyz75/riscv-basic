//! STR14: the work a hold does is independent of how many threads wait for it (the owner's antipatterns: no scan, no work that grows with a caller-chosen size).
//!
//! With `HostGraph::takes` (how many times a node's lock was taken) and `takes_of` (one node's), at queue depths 2 and 1,000 with the same priorities: **a priority change of the last
//! waiter, a leave of the last waiter, an acquire and a hand-over that leaves waiters queued take the same number of node locks**, and none of them takes the lock of a waiter other
//! than the one involved (the first waiter at a hand-over is the one that gets the hold). Depth 1 differs by design (the first waiter makes `hold -> holder`, and the last leave ends it).
use kcore::donate::{self, host::HostGraph};
use kcore::hold::{HoldState, VecQueue};
use kcore::sched::Tid;

/// A hold held by thread 1 with `n` waiters 2..=n+1, all at priority 5 but the last, at 5 too (a change to 9 follows).
struct W {
    g: HostGraph,
    st: HoldState,
    q: VecQueue,
    ids: Vec<usize>,
    n: u64,
}

fn world(n: u64) -> W {
    let mut g = HostGraph::new();
    // (threads: the holder, the n waiters, and one more that comes later)
    for t in 1..=n + 2 {
        g.add(t, 5);
    }
    let node = g.make_hold();
    let mut w = W {
        g,
        st: HoldState::new(node),
        q: VecQueue::default(),
        ids: vec![],
        n,
    };
    let r = &mut 0u32;
    let id = w.q.make(1);
    let _ = w.st.acquire(&mut w.q, &w.g, id, 1, &mut |_| {}, r);
    for t in 2..=n + 1 {
        let id = w.q.make(t);
        w.ids.push(id);
        let _ = w.st.acquire(&mut w.q, &w.g, id, t, &mut |_| {}, r);
    }
    w
}

/// Which nodes' locks `f` took, and how many times in all.
fn takes(w: &mut W, f: impl FnOnce(&mut W)) -> (u64, Vec<Tid>) {
    let ids: Vec<Tid> = w.g.tids();
    let before: Vec<u64> = ids.iter().map(|&t| w.g.takes_of(t)).collect();
    let all = w.g.takes();
    f(w);
    let touched = ids
        .iter()
        .zip(&before)
        .filter(|(&t, &b)| w.g.takes_of(t) != b)
        .map(|(&t, _)| t)
        .collect();
    (w.g.takes() - all, touched)
}

fn last(w: &W) -> Tid {
    w.n + 1
}

/// The four operations on a hold of `n` waiters: the number of node locks each takes, and whose.
fn measure(n: u64) -> [(u64, Vec<Tid>); 4] {
    let mut w = world(n);
    let node = w.st.node();
    // a priority change of the last waiter: it lends 9 to the node and the holder
    let change = takes(&mut w, |w| donate::set_base(&w.g, last(w), 9, &mut |_| {}));
    assert_eq!(donate::eff(&w.g, 1), Some(9));
    assert_eq!(
        change.1,
        vec![1, last(&w), node]
            .into_iter()
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>(),
        "a change of the last waiter's priority takes its own, the node's and the holder's"
    );
    // a new waiter acquires
    let newcomer = n + 2;
    let id = w.q.make(newcomer);
    let acquire = takes(&mut w, |w| {
        let _ =
            w.st.acquire(&mut w.q, &w.g, id, newcomer, &mut |_| {}, &mut 0);
    });
    // the newcomer leaves
    let leave = takes(&mut w, |w| {
        assert!(w.st.leave(&mut w.q, &w.g, id, false, &mut |_| {}, &mut 0));
    });
    // the holder hands over to the first waiter, 2: the others stay queued
    let hand = takes(&mut w, |w| {
        assert_eq!(
            w.st.release(&mut w.q, &w.g, 1, &mut |_| {}, &mut 0),
            Some(2)
        );
    });
    [change, acquire, leave, hand]
}

#[test]
fn the_work_of_a_hold_does_not_grow_with_the_waiters() {
    let small = measure(2);
    let big = measure(1000);
    let names = ["a priority change", "an acquire", "a leave", "a hand-over"];
    for ((s, b), name) in small.iter().zip(&big).zip(names) {
        assert_eq!(s.0, b.0, "{name}: node locks at depth 2 and at depth 1000");
        assert!(s.0 > 0);
        // the locks are those of a handful of nodes: the same count of distinct nodes, whatever the queue's length
        assert_eq!(s.1.len(), b.1.len(), "{name}: nodes touched");
        assert!(b.1.len() <= 4, "{name}: touched {:?}", b.1);
    }
}

#[test]
fn a_hand_over_takes_no_other_waiters_lock() {
    let mut w = world(1000);
    let node = w.st.node();
    let (_, touched) = takes(&mut w, |w| {
        let _ = w.st.release(&mut w.q, &w.g, 1, &mut |_| {}, &mut 0);
    });
    // the old holder, the first waiter (the new holder) and the node: nobody else
    let mut want = vec![1, 2, node];
    want.sort_unstable();
    let mut got = touched;
    got.sort_unstable();
    assert_eq!(got, want);
}

#[test]
fn the_uncontended_path_takes_no_node_lock() {
    let mut w = world(0);
    let before = w.g.takes();
    let _ = w.st.release(&mut w.q, &w.g, 1, &mut |_| {}, &mut 0);
    let id = w.q.make(2);
    let _ = w.st.acquire(&mut w.q, &w.g, id, 2, &mut |_| {}, &mut 0);
    let _ = w.st.release(&mut w.q, &w.g, 2, &mut |_| {}, &mut 0);
    assert_eq!(
        w.g.takes(),
        before,
        "an acquire of a free hold and a release with nobody waiting take no node lock"
    );
}

/// STR14 review: a hold node is found by its index and generation, so the work of finding it does not grow with the number of nodes alive (the owner's antipattern: no list walked on a
/// per-call path). The same walk at 1 and at 10,000 live hold nodes looks at the same number of places, one for each lookup.
#[test]
fn finding_a_hold_node_looks_at_one_place_however_many_nodes_there_are() {
    fn work(extra: usize) -> (u64, u64) {
        let w = world(3);
        // (other holds' nodes, alive: made and never retired)
        let more: Vec<Tid> = (0..extra).map(|_| w.g.make_hold()).collect();
        assert_eq!(w.g.live_holds(), extra + 1);
        let (p0, l0) = w.g.hold_lookups();
        donate::set_base(&w.g, last(&w), 9, &mut |_| {});
        let (p1, l1) = w.g.hold_lookups();
        // (a retired node's id finds nothing, and its place is looked at once)
        w.g.retire_hold(more[0]);
        assert!(donate::eff(&w.g, more[0]).is_none());
        let (p2, l2) = w.g.hold_lookups();
        assert_eq!((p2 - p1, l2 - l1), (1, 1), "a retired node's id: one place");
        assert_eq!(w.g.live_holds(), extra);
        (p1 - p0, l1 - l0)
    }
    let (small, big) = (work(1), work(10_000));
    assert_eq!(small, big, "the places looked at by one priority change");
    assert!(small.1 > 0, "the change does look hold nodes up");
    assert_eq!(small.0, small.1, "one place for each lookup");
}
