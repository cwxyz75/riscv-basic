//! OMM1: `klock::waitlist`, the intrusive list of a pager's waiters (nodes on the waiters' own stacks, under the pager's lock), under loom and on the host
//! under Miri.
//!
//! Checked:
//! * **Link, unlink and end-and-collect from two threads.** Each waiter links its node under the lock; an ender ends every node in batches (unlink, then
//!   the result stored, the ender's last touch) while a waiter may cancel its own; every node ends once, by its ender or by its owner, and the list is empty.
//! * **A node is freed as soon as its owner sees its result** (the owner drops it right after the `Acquire` load): the ender never touches it after its
//!   store. Under Miri a touch after the free is a use after free; under loom the node's result word is the model's atomic.
//! * **The links** (host tests): the FIFO order, unlink in the middle, at the ends and of the only node, and `remove_own` of a node not on the list.
//!
//!   RUSTFLAGS="--cfg loom" cargo test -p klock --release --test waitlist --target-dir target/loom
//!   cargo +nightly miri test -p klock --test waitlist
use kcore::pager::{self, WaitHead, WaitNode, Waiters, BATCH};
use klock::waitlist::WaitList;

#[cfg(loom)]
use loom::{
    sync::{Arc, Condvar, Mutex},
    thread,
};
#[cfg(not(loom))]
use std::{
    sync::{Arc, Condvar, Mutex},
    thread,
};

/// A thread's wake (the scheduler's): a flag the waker sets and the waiter takes, under a mutex with a condition variable (the model checker's under loom).
struct Park {
    flag: Mutex<bool>,
    cv: Condvar,
}
impl Park {
    fn new() -> Park {
        Park {
            flag: Mutex::new(false),
            cv: Condvar::new(),
        }
    }
    fn wait(&self) {
        let mut f = self.flag.lock().unwrap();
        while !*f {
            f = self.cv.wait(f).unwrap();
        }
        *f = false;
    }
    fn wake(&self) {
        *self.flag.lock().unwrap() = true;
        self.cv.notify_one();
    }
}

/// The order of the linked nodes' threads.
#[cfg(not(loom))]
fn order(head: &mut WaitHead) -> Vec<u64> {
    // SAFETY: the test owns the head and every node linked through it outlives this look.
    let l = unsafe { WaitList::new(head) };
    let mut out = Vec::new();
    let mut cur = l.first();
    while let Some(id) = cur {
        out.push(l.node(id).0);
        cur = l.next(id);
    }
    out
}

#[cfg(not(loom))]
#[test]
fn the_list_is_a_fifo_and_unlinks_anywhere() {
    let mut head = WaitHead::new();
    let nodes: Vec<Box<WaitNode>> = (1..=4)
        .map(|t| {
            Box::new(WaitNode::new(
                t,
                kcore::aspace::VmoRef { id: 7, uid: 7 },
                t % 2,
            ))
        })
        .collect();
    {
        // SAFETY: the nodes are boxed here and outlive the list's use; each is unlinked before it is dropped.
        let mut l = unsafe { WaitList::new(&mut head) };
        for n in &nodes {
            pager::link(&mut l, WaitList::id_of(n));
        }
    }
    assert_eq!(order(&mut head), vec![1, 2, 3, 4]);
    {
        // SAFETY: as above.
        let mut l = unsafe { WaitList::new(&mut head) };
        assert!(l.remove_own(&nodes[1]), "a middle node");
        assert!(!l.remove_own(&nodes[1]), "not on the list any more");
    }
    assert_eq!(order(&mut head), vec![1, 3, 4]);
    {
        // SAFETY: as above.
        let mut l = unsafe { WaitList::new(&mut head) };
        assert!(l.remove_own(&nodes[0]), "the first");
        assert!(l.remove_own(&nodes[3]), "the last");
    }
    assert_eq!(order(&mut head), vec![3]);
    {
        // SAFETY: as above.
        let mut l = unsafe { WaitList::new(&mut head) };
        let mut out = [0u64; BATCH];
        assert_eq!(pager::end_where(&mut l, &|_, _| true, 1, &mut out), 1);
        assert_eq!(out[0], 3);
    }
    assert!(head.is_empty());
    assert_eq!(nodes[2].result(), Some(Ok(())));
    assert!(nodes.iter().all(|n| !n.is_linked()));
}

/// The once-per-page rule on the real list: the first waiter of a page carries its request, a later one none; a cancel passes it on.
#[cfg(not(loom))]
#[test]
fn the_first_waiter_of_a_page_carries_its_request() {
    let mut head = WaitHead::new();
    let a = Box::new(WaitNode::new(1, kcore::aspace::VmoRef { id: 7, uid: 7 }, 0));
    let b = Box::new(WaitNode::new(2, kcore::aspace::VmoRef { id: 7, uid: 7 }, 0));
    let c = Box::new(WaitNode::new(3, kcore::aspace::VmoRef { id: 7, uid: 7 }, 1));
    // SAFETY: the nodes outlive the list's use and are unlinked before they are dropped.
    let mut l = unsafe { WaitList::new(&mut head) };
    assert!(pager::link(&mut l, WaitList::id_of(&a)));
    assert!(!pager::link(&mut l, WaitList::id_of(&b)));
    assert!(pager::link(&mut l, WaitList::id_of(&c)));
    assert_eq!(
        pager::claim(&mut l),
        Some((kcore::aspace::VmoRef { id: 7, uid: 7 }, 0))
    );
    assert_eq!(pager::claim(&mut l), None, "one claim at a time");
    assert!(
        l.remove_own(&a),
        "the carrier leaves while its request is written"
    );
    assert_eq!(
        b.req(),
        pager::REQ_SENDING,
        "the next waiter of the page holds it"
    );
    pager::claim_done(&mut l, (kcore::aspace::VmoRef { id: 7, uid: 7 }, 0), false);
    assert_eq!(b.req(), pager::REQ_UNSENT, "not written: unsent again");
    assert_eq!(pager::pending_pages(&l), 2);
    let mut out = [0u64; BATCH];
    assert_eq!(pager::end_where(&mut l, &|_, _| true, 1, &mut out), 2);
}

/// Waiters on threads link a node each (on the heap here, freed by their owner the moment its result is seen), an ender ends them all, and one waiter
/// cancels its own if it is still linked. Every node ends once, nothing is left linked, and no node is touched after its owner freed it.
fn model() {
    let head = Arc::new(Mutex::new(WaitHead::new()));
    let ended = Arc::new(Mutex::new(Vec::<u64>::new()));
    let parks = Arc::new([Park::new(), Park::new()]);
    // (each waiter says when it has linked: the main thread's last end comes after both links)
    let linked = Arc::new([Park::new(), Park::new()]);
    let mut ws = Vec::new();
    for tid in 1..=2u64 {
        let (head, parks, linked) = (head.clone(), parks.clone(), linked.clone());
        ws.push(thread::spawn(move || {
            let node = Box::new(WaitNode::new(
                tid,
                kcore::aspace::VmoRef { id: 7, uid: 7 },
                0,
            ));
            {
                let mut h = head.lock().unwrap();
                // SAFETY: the head is under its mutex; the node is freed only after its result is seen, or after it was taken off below.
                let mut l = unsafe { WaitList::new(&mut h) };
                pager::link(&mut l, WaitList::id_of(&node));
            }
            if tid == 2 {
                // (a cancel: its own node off the list if an ender did not take it first)
                let mut h = head.lock().unwrap();
                // SAFETY: as above.
                let mut l = unsafe { WaitList::new(&mut h) };
                if l.remove_own(&node) {
                    drop(h);
                    linked[1].wake();
                    return 0u32;
                }
            }
            linked[tid as usize - 1].wake();
            // the owner looks for its result (the ender's store, `Release`) and frees the node the moment it sees one; after two looks it waits for the
            // main thread's last end (its wake) and then must see one
            for _ in 0..2 {
                let r = node.result_word();
                if r != 0 {
                    drop(node);
                    return r;
                }
                thread::yield_now();
            }
            parks[tid as usize - 1].wait();
            let r = node.result_word();
            assert_ne!(r, 0, "woken by the last end with no result");
            drop(node);
            r
        }));
    }
    let ender = {
        let (head, ended) = (head.clone(), ended.clone());
        thread::spawn(move || {
            for _ in 0..3 {
                let mut out = [0u64; BATCH];
                let n = {
                    let mut h = head.lock().unwrap();
                    // SAFETY: as above.
                    let mut l = unsafe { WaitList::new(&mut h) };
                    pager::end_where(&mut l, &|_, _| true, 1, &mut out)
                };
                // (the wakes would be made here, after the lock: by id, never through the nodes)
                ended.lock().unwrap().extend_from_slice(&out[..n]);
                thread::yield_now();
            }
        })
    };
    ender.join().unwrap();
    linked[0].wait();
    linked[1].wait();
    // (a last end with the ender done and both waiters linked: a node linked after the ender's last look is ended now)
    {
        let mut out = [0u64; BATCH];
        let mut h = head.lock().unwrap();
        // SAFETY: as above.
        let mut l = unsafe { WaitList::new(&mut h) };
        let n = pager::end_where(&mut l, &|_, _| true, 1, &mut out);
        drop(h);
        ended.lock().unwrap().extend_from_slice(&out[..n]);
    }
    assert!(
        head.lock().unwrap().is_empty(),
        "nothing is left linked before the wakes"
    );
    for p in parks.iter() {
        p.wake();
    }
    let results: Vec<u32> = ws.into_iter().map(|w| w.join().unwrap()).collect();
    let ended = ended.lock().unwrap().clone();
    assert!(head.lock().unwrap().is_empty(), "nothing is left linked");
    assert_eq!(results[0], 1, "the first waiter was ended");
    match results[1] {
        0 => assert!(!ended.contains(&2), "cancelled and ended"),
        1 => assert!(ended.contains(&2)),
        r => panic!("result {r}"),
    }
    let mut once = ended.clone();
    once.sort_unstable();
    once.dedup();
    assert_eq!(once.len(), ended.len(), "a thread ended twice: {ended:?}");
}

#[cfg(loom)]
#[test]
fn link_end_and_cancel_from_threads() {
    let mut b = loom::model::Builder::new();
    b.preemption_bound = Some(3);
    b.check(model);
}

#[cfg(not(loom))]
#[test]
fn link_end_and_cancel_from_threads() {
    for _ in 0..if cfg!(miri) { 48 } else { 200 } {
        model();
    }
}

/// OMM2: the same list over a walk's fence sleepers (`WaitList<FenceSleeper>`, linked at the front): a join links, an end collects the nodes of its
/// VMOs only (marked woken after the unlink), and a killed sleeper's leave takes its node out of the middle.
#[cfg(not(loom))]
#[test]
fn fence_sleepers_join_and_an_end_collects_its_vmos_only() {
    use kcore::fence::{self, FenceSleeper, Join};
    use kcore::pager::ListNode;
    let mut head = WaitHead::new();
    let nodes: Vec<Box<FenceSleeper>> = [(1, 7), (2, 8), (3, 7), (4, 7)]
        .iter()
        .map(|&(t, v)| {
            Box::new(FenceSleeper::new(
                t,
                kcore::aspace::VmoRef { id: v, uid: v },
            ))
        })
        .collect();
    // SAFETY: the nodes outlive the list's use and are unlinked before they are dropped.
    let mut l: WaitList<'_, FenceSleeper> = unsafe { WaitList::new(&mut head) };
    for n in &nodes {
        assert_eq!(
            fence::join(&mut l, WaitList::id_of(n), Some(99), (5, 5)),
            Join::Joined(99)
        );
    }
    assert_eq!(
        fence::join(&mut l, WaitList::id_of(&nodes[0]), Some(99), (6, 5)),
        Join::Ended,
        "a join after a bump links nothing"
    );
    // thread 3 is killed: off the middle of the list
    assert!(fence::leave(&mut l, WaitList::id_of(&nodes[2]), false));
    assert!(!nodes[2].is_linked() && !nodes[2].is_woken());
    // (linked at the front: the newest first)
    let mut out = [0u64; 1];
    assert_eq!(
        fence::collect(&mut l, &[kcore::aspace::VmoRef { id: 7, uid: 7 }], &mut out),
        1
    );
    assert_eq!(out, [4]);
    let mut out = [0u64; fence::BATCH];
    assert_eq!(
        fence::collect(&mut l, &[kcore::aspace::VmoRef { id: 7, uid: 7 }], &mut out),
        1
    );
    assert_eq!(out[0], 1);
    assert!(nodes[0].is_woken() && nodes[3].is_woken() && !nodes[1].is_woken());
    assert!(l.contains(&nodes[1]), "the other VMO's sleeper stays");
    assert!(fence::leave(&mut l, WaitList::id_of(&nodes[1]), false));
    assert!(head.is_empty());
    assert!(nodes.iter().all(|n| !n.is_linked()));
}
