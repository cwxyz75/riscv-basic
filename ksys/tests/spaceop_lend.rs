//! NR5 (OD419): a thread held off by a call in flight on an address space's range (an unmap or a REPLACE: `kcore::aspace::AddressSpace::op_begin`) lends its
//! effective priority to the thread that runs the call until it leaves its wait or the call's end takes the lend back (the donation graph, as a PI futex's waiter and
//! a walk's fence sleeper); the call's end wakes exactly the threads asleep on its operation, however many, a thread whose lend was refused among them, and no other
//! donor of the holder; a kill of the sleeper takes its lend back; a call that ends in an abort or a kill of its thread ends its operation the same way. The space is a
//! model here: each live operation's holder and its list of sleepers (`kcore::fence::VecSleepers`), as one hold of the space's `AS` lock would see them. (The rules of
//! who joins and who the end collects are `kcore`'s `space_ops_model`.)
use kcore::aspace::VmoRef;
use kcore::donate::{self, host::HostGraph, Kind};
use kcore::fence::{VecSleepers, BATCH};
use ksys::spaceop::{
    op_collect, op_join, op_leave, op_take_back, op_unlend, settle, Entered, Waited,
};
use std::collections::HashMap;

const HOLDER: u64 = 10;
const MID: u64 = 20;

/// One space: each operation's holder (live) and its sleepers, and each thread's node (made at its join, as the kernel's on its stack).
struct Space {
    holders: HashMap<u32, u64>,
    lists: HashMap<u32, VecSleepers>,
    node: HashMap<u64, (u32, usize)>,
}

fn world(sleepers: &[(u64, u8)]) -> (Space, HostGraph) {
    let mut d = HostGraph::new();
    for &(t, prio) in [(HOLDER, 5u8), (MID, 30)].iter().chain(sleepers) {
        d.add(t, prio);
    }
    let mut s = Space {
        holders: HashMap::new(),
        lists: HashMap::new(),
        node: HashMap::new(),
    };
    s.holders.insert(1, HOLDER);
    (s, d)
}

/// Thread `me`'s call was refused for operation `token`; it joins (one hold of the space).
fn enter(s: &mut Space, d: &HostGraph, me: u64, token: u32) -> Entered {
    let list = s.lists.entry(token).or_default();
    let id = list.make(me, VmoRef::NONE);
    s.node.insert(me, (token, id));
    let holder = s.holders.get(&token).copied();
    op_join(list, d, (id, me), holder, &mut |_| {})
}

/// Thread `me` leaves its wait (woken, killed or interrupted), as the kernel does after its sleep.
fn leave(s: &mut Space, d: &HostGraph, me: u64) {
    if let Some((token, id)) = s.node.remove(&me) {
        let list = s.lists.get_mut(&token).unwrap();
        let woken = list.woken(id);
        op_leave(list, d, (id, me), woken, &mut |_| {});
    }
}

fn asleep(s: &Space, me: u64) -> bool {
    s.node
        .get(&me)
        .is_some_and(|&(t, id)| s.lists.get(&t).is_some_and(|l| l.linked(id)))
}

/// The call of operation `token`, run by `holder`, has ended: the operation is marked ended, then its sleepers are collected 16 at a time and their lends taken back.
fn end_op(s: &mut Space, d: &HostGraph, token: u32, holder: u64) -> Vec<u64> {
    s.holders.remove(&token);
    let mut woken = Vec::new();
    if let Some(list) = s.lists.get_mut(&token) {
        // (bounded: a collection that kept giving the same threads would loop forever)
        for _ in 0..50 {
            let mut out = [0u64; BATCH];
            let n = op_collect(list, &mut out);
            for &t in &out[..n] {
                op_unlend(d, t, holder, &mut |_| {});
            }
            woken.extend_from_slice(&out[..n]);
            if n < BATCH {
                break;
            }
        }
        assert!(
            list.list.is_empty(),
            "a sleeper is left on an ended operation"
        );
    }
    woken.sort();
    woken
}

#[test]
fn a_held_off_call_lends_its_priority_to_the_holder_until_the_call_ends() {
    // a holder at 5, a busy thread at 30, a refused REPLACE at 50
    let (mut s, d) = world(&[(1, 50)]);
    let mut changes = Vec::new();
    let id = s.lists.entry(1).or_default().make(1, VmoRef::NONE);
    s.node.insert(1, (1, id));
    let e = op_join(
        s.lists.get_mut(&1).unwrap(),
        &d,
        (id, 1),
        Some(HOLDER),
        &mut |c| changes.push(c),
    );
    assert_eq!(e, Entered::Lent);
    assert!(asleep(&s, 1));
    assert_eq!(
        donate::eff(&d, HOLDER),
        Some(50),
        "the holder runs at the held-off thread's priority"
    );
    assert!(
        donate::eff(&d, HOLDER) > donate::eff(&d, MID),
        "and so before the busy thread"
    );
    assert!(
        changes.iter().any(|c| c.tid == HOLDER && c.eff == 50),
        "the kernel is told"
    );
    // the call ends: the sleeper is woken once, the lend goes
    assert_eq!(end_op(&mut s, &d, 1, HOLDER), vec![1]);
    assert!(!asleep(&s, 1));
    assert_eq!(donate::eff(&d, HOLDER), Some(5));
    // its own leave after the wake changes nothing
    leave(&mut s, &d, 1);
    assert_eq!(donate::eff(&d, HOLDER), Some(5));
    d.audit().unwrap();
}

#[test]
fn a_join_after_the_calls_end_does_not_link() {
    let (mut s, d) = world(&[(1, 50)]);
    // the operation ended before the refused call reached the list: no holder, nothing linked, nothing lent, the call is made again at once
    s.holders.remove(&1);
    assert_eq!(enter(&mut s, &d, 1, 1), Entered::NoWalk);
    assert!(!asleep(&s, 1));
    assert_eq!(donate::eff(&d, HOLDER), Some(5));
    d.audit().unwrap();
}

#[test]
fn the_holder_runs_at_the_best_of_the_threads_it_holds_off_and_a_killed_sleeper_takes_its_lend_back(
) {
    let (mut s, d) = world(&[(1, 40), (2, 60), (3, 45)]);
    for t in [1, 2, 3] {
        assert_eq!(enter(&mut s, &d, t, 1), Entered::Lent);
    }
    assert_eq!(donate::eff(&d, HOLDER), Some(60));
    // the best one is killed before the end: off the list, its lend gone, the holder drops to the next best
    leave(&mut s, &d, 2);
    assert_eq!(donate::eff(&d, HOLDER), Some(45));
    // one in the middle of the list leaves too: the list stays whole
    leave(&mut s, &d, 3);
    assert_eq!(
        end_op(&mut s, &d, 1, HOLDER),
        vec![1],
        "only the one left asleep"
    );
    assert_eq!(donate::eff(&d, HOLDER), Some(5));
    d.audit().unwrap();
}

#[test]
fn the_end_wakes_every_sleeper_however_many_and_no_other_donor_nor_another_operations_sleeper() {
    // 100 sleepers (no table, no cap), a thread lending to the holder for another reason (a channel_call client), and a sleeper of another operation
    let sleepers: Vec<(u64, u8)> = (100..200).map(|t| (t, 20)).collect();
    let (mut s, mut d) = world(&sleepers);
    d.add(7, 33);
    donate::donate(&d, (7, HOLDER), Kind::Call, &mut |_| {}).unwrap();
    for &(t, _) in &sleepers {
        assert_eq!(enter(&mut s, &d, t, 1), Entered::Lent);
    }
    d.add(300, 20);
    s.holders.insert(2, MID);
    assert_eq!(enter(&mut s, &d, 300, 2), Entered::Lent);
    assert_eq!(
        end_op(&mut s, &d, 1, HOLDER),
        (100..200).collect::<Vec<_>>()
    );
    assert!(asleep(&s, 300), "the other operation's sleeper stays");
    assert_eq!(
        donate::target(&d, 7),
        Some(HOLDER),
        "the other donor still lends"
    );
    assert_eq!(donate::eff(&d, HOLDER), Some(33));
    d.audit().unwrap();
}

#[test]
fn a_sleeper_whose_lend_is_refused_is_still_woken_and_a_foreign_lend_is_left_alone() {
    let (mut s, mut d) = world(&[(1, 40), (3, 40)]);
    // 1 already lends elsewhere (to MID): the graph refuses a second lend; it sleeps unlent, and its leave does not touch its lend to MID
    donate::donate(&d, (1, MID), Kind::Call, &mut |_| {}).unwrap();
    assert_eq!(enter(&mut s, &d, 1, 1), Entered::Unlent);
    // the holder itself held off by its own operation (a REPLACE over a range its own unmap holds): unlent
    assert_eq!(enter(&mut s, &d, HOLDER, 1), Entered::Unlent);
    leave(&mut s, &d, HOLDER);
    // a chain into 3 as long as the graph allows: its lend is refused (TooDeep)
    let mut prev = 3;
    for t in 1000..1000 + kcore::donate::MAX_DONATION_DEPTH as u64 {
        d.add(t, 1);
        if donate::donate(&d, (t, prev), Kind::Call, &mut |_| {}).is_err() {
            break;
        }
        prev = t;
    }
    assert_eq!(enter(&mut s, &d, 3, 1), Entered::Unlent, "a chain too long");
    assert_eq!(
        end_op(&mut s, &d, 1, HOLDER),
        vec![1, 3],
        "the unlent are woken with the rest"
    );
    leave(&mut s, &d, 1);
    assert_eq!(
        donate::target(&d, 1),
        Some(MID),
        "the lend to another thread stays"
    );
    d.audit().unwrap();
}

/// The holder's thread is killed (an unmapper) or gives up (a REPLACE's abort): either way its call ends its operation, which wakes every sleeper and takes each
/// lend back; a holder that has left the graph by then (its thread ended) leaves each sleeper to take its own lend back as it leaves.
#[test]
fn a_holder_that_left_the_graph_still_wakes_its_sleepers_and_they_leave_cleanly() {
    let (mut s, d) = world(&[(1, 40)]);
    assert_eq!(enter(&mut s, &d, 1, 1), Entered::Lent);
    donate::gone(&d, HOLDER, &mut |_| {});
    assert_eq!(end_op(&mut s, &d, 1, HOLDER), vec![1]);
    leave(&mut s, &d, 1);
    assert!(!asleep(&s, 1));
    assert_eq!(donate::target(&d, 1), None);
    d.audit().unwrap();
}

/// The kernel's decision at the end of a wait (`spaceop::wait`): a kill gives up, whatever else; a wake by the end makes the call again and leaves a pending interrupt
/// for the next wait; an interrupt with no wake answers INTERRUPTED (and is taken); nothing at all is a spurious wake and the call is made again.
#[test]
fn a_wait_ends_as_killed_remade_or_interrupted() {
    let mut taken = false;
    assert_eq!(
        settle(true, true, || {
            taken = true;
            true
        }),
        Waited::Killed
    );
    assert!(!taken, "a kill takes no interrupt");
    assert_eq!(
        settle(false, true, || {
            taken = true;
            true
        }),
        Waited::Remake
    );
    assert!(!taken, "a wake by the end leaves the interrupt pending");
    assert_eq!(
        settle(false, false, || {
            taken = true;
            true
        }),
        Waited::Interrupted
    );
    assert!(taken);
    assert_eq!(
        settle(false, false, || false),
        Waited::Remake,
        "a spurious wake"
    );
}

/// An interrupted sleeper (the kernel's slow `leave`: not woken, still linked): off the list in the hold of the space, its lend gone, the holder back to its own
/// priority, and the end that follows finds nobody (nothing is woken twice). The sleeper's own call then answers INTERRUPTED (`settle`).
#[test]
fn an_interrupted_sleeper_leaves_the_list_and_its_lend_and_the_end_wakes_nobody() {
    let (mut s, d) = world(&[(1, 50), (2, 40)]);
    assert_eq!(enter(&mut s, &d, 1, 1), Entered::Lent);
    assert_eq!(enter(&mut s, &d, 2, 1), Entered::Lent);
    assert_eq!(donate::eff(&d, HOLDER), Some(50));
    // 1 is interrupted: not woken, so it takes itself off
    assert!(!s.lists[&1].woken(s.node[&1].1));
    leave(&mut s, &d, 1);
    assert!(!asleep(&s, 1));
    assert_eq!(donate::target(&d, 1), None);
    assert_eq!(
        donate::eff(&d, HOLDER),
        Some(40),
        "the holder keeps only 2's lend"
    );
    assert_eq!(settle(false, false, || true), Waited::Interrupted);
    assert_eq!(
        end_op(&mut s, &d, 1, HOLDER),
        vec![2],
        "the end wakes the one left"
    );
    d.audit().unwrap();
}

/// The target's teardown collects every sleeper with no holder to take lends back from (`abandon_all`): a sleeper that was on its slow leave meanwhile finds its
/// operation gone and takes its own lend back (review finding 2): no lend outlives the wait.
#[test]
fn a_sleeper_collected_by_the_teardown_takes_its_own_lend_back() {
    let (mut s, d) = world(&[(1, 50)]);
    assert_eq!(enter(&mut s, &d, 1, 1), Entered::Lent);
    // the teardown: the operation ends, its sleepers are collected, nobody unlends (no holder is named)
    s.holders.remove(&1);
    let mut out = [0u64; BATCH];
    let n = op_collect(s.lists.get_mut(&1).unwrap(), &mut out);
    assert_eq!(n, 1);
    assert_eq!(
        donate::eff(&d, HOLDER),
        Some(50),
        "nobody took the lend back"
    );
    // the sleeper's leave: the operation is gone, so it takes its own lend back
    s.node.remove(&1);
    op_take_back(&d, 1, &mut |_| {});
    assert_eq!(donate::target(&d, 1), None);
    assert_eq!(donate::eff(&d, HOLDER), Some(5));
    d.audit().unwrap();
}
