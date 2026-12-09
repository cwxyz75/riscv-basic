//! T335 C (OD284): a thread a walk's fence holds off lends its effective priority to the walker until it leaves its wait or the walk's end takes the
//! lend back (the donation graph, as a PI futex's waiter); the walk's end wakes exactly the threads asleep on its VMOs, however many, a thread whose
//! lend was refused among them, and no other donor of the walker.
use kcore::donate::{self, host::HostGraph, Kind};
use ksys::fence::{
    fence_enter, fence_leave, fence_unlend, fence_wake, is_fenced, register, unregister, Entered,
    Walkers,
};
use ksys::{FenceLink, FenceLinks};

const WALKER: u64 = 10;
const MID: u64 = 20;
const SRC: u64 = 0x100;
const CHILD: u64 = 0x200;

fn world(sleepers: &[(u64, u8)]) -> (FenceLinks, Walkers, HostGraph) {
    let mut threads = FenceLinks::new();
    let mut d = HostGraph::new();
    for &(t, prio) in [(WALKER, 5u8), (MID, 30)].iter().chain(sleepers) {
        threads.try_insert(t, FenceLink::default()).unwrap();
        d.add(t, prio);
    }
    let mut walkers = Walkers::new();
    walkers.reserve(2).unwrap();
    register(&mut walkers, &[SRC, CHILD], WALKER);
    (threads, walkers, d)
}

/// Every sleeper of `vmos`, woken as the kernel wakes them (16 at a time), with their lends taken back.
fn end_walk(
    threads: &mut FenceLinks,
    walkers: &mut Walkers,
    d: &HostGraph,
    vmos: &[u64],
) -> Vec<u64> {
    let mut woken = Vec::new();
    // (bounded: a wake that kept giving the same threads would loop forever)
    for _ in 0..50 {
        let mut out = [0u64; 16];
        let mut n = 0;
        for &v in vmos {
            n += fence_wake((threads, walkers), v, &mut out[n..]);
        }
        if n == 0 {
            break;
        }
        for &t in &out[..n] {
            fence_unlend(d, t, WALKER, &mut |_| {});
        }
        woken.extend_from_slice(&out[..n]);
    }
    unregister(walkers, vmos, WALKER);
    woken.sort();
    woken
}

#[test]
fn a_held_off_thread_lends_its_priority_to_the_walker_until_the_walk_ends() {
    // a walker at 5, a busy thread at 30, a faulter at 50
    let (mut threads, mut walkers, d) = world(&[(1, 50)]);
    let mut changes = Vec::new();
    let e = fence_enter((&mut threads, &mut walkers), &d, (1, SRC), &mut |c| {
        changes.push(c)
    });
    assert_eq!(e, Entered::Lent);
    assert!(is_fenced(&threads, 1));
    assert_eq!(
        donate::eff(&d, WALKER),
        Some(50),
        "the walker runs at the held-off thread's priority"
    );
    assert!(
        donate::eff(&d, WALKER) > donate::eff(&d, MID),
        "and so before the busy thread"
    );
    assert!(
        changes.iter().any(|c| c.tid == WALKER && c.eff == 50),
        "the kernel is told"
    );
    // the walk ends: the sleeper is woken once, the lend goes, the record goes
    assert_eq!(
        end_walk(&mut threads, &mut walkers, &d, &[SRC, CHILD]),
        vec![1]
    );
    assert!(!is_fenced(&threads, 1));
    assert_eq!(donate::eff(&d, WALKER), Some(5));
    assert!(walkers.is_empty(), "the records went");
    // its own leave after the wake changes nothing, and a second one neither
    fence_leave((&mut threads, &mut walkers), &d, 1, &mut |_| {});
    fence_leave((&mut threads, &mut walkers), &d, 1, &mut |_| {});
    assert_eq!(donate::eff(&d, WALKER), Some(5));
    assert_eq!(threads.get(&1).unwrap().fence, None);
    d.audit().unwrap();
}

#[test]
fn the_walker_runs_at_the_best_of_the_threads_it_holds_off_and_a_leaver_takes_its_lend_back() {
    let (mut threads, mut walkers, d) = world(&[(1, 40), (2, 60), (3, 45)]);
    for (t, v) in [(1, SRC), (2, CHILD), (3, SRC)] {
        assert_eq!(
            fence_enter((&mut threads, &mut walkers), &d, (t, v), &mut |_| {}),
            Entered::Lent
        );
    }
    assert_eq!(donate::eff(&d, WALKER), Some(60));
    // the best one leaves before the end (killed): off its list, its lend gone, the walker drops to the next best
    fence_leave((&mut threads, &mut walkers), &d, 2, &mut |_| {});
    assert!(!is_fenced(&threads, 2));
    assert_eq!(donate::eff(&d, WALKER), Some(45));
    // one in the middle of a list leaves too: the list stays whole
    fence_leave((&mut threads, &mut walkers), &d, 3, &mut |_| {});
    assert_eq!(
        end_walk(&mut threads, &mut walkers, &d, &[SRC, CHILD]),
        vec![1],
        "only the one left asleep"
    );
    assert_eq!(donate::eff(&d, WALKER), Some(5));
    d.audit().unwrap();
}

#[test]
fn the_walks_end_wakes_every_sleeper_however_many_and_no_other_donor() {
    // 100 sleepers (no table, no cap), and a thread lending to the walker for another reason (a channel_call client)
    let sleepers: Vec<(u64, u8)> = (100..200).map(|t| (t, 20)).collect();
    let (mut threads, mut walkers, mut d) = world(&sleepers);
    threads.try_insert(7, FenceLink::default()).unwrap();
    d.add(7, 33);
    donate::donate(&d, (7, WALKER), Kind::Call, &mut |_| {}).unwrap();
    for &(t, _) in &sleepers {
        fence_enter(
            (&mut threads, &mut walkers),
            &d,
            (t, if t % 2 == 0 { SRC } else { CHILD }),
            &mut |_| {},
        );
    }
    assert_eq!(
        end_walk(&mut threads, &mut walkers, &d, &[SRC, CHILD]),
        (100..200).collect::<Vec<_>>()
    );
    assert_eq!(
        donate::target(&d, 7),
        Some(WALKER),
        "the other donor still lends"
    );
    assert_eq!(donate::eff(&d, WALKER), Some(33));
    d.audit().unwrap();
}

#[test]
fn a_thread_whose_lend_is_refused_is_still_woken_and_a_foreign_lend_is_left_alone() {
    let (mut threads, mut walkers, mut d) = world(&[(1, 40), (2, 40), (3, 40)]);
    // 1 already lends elsewhere (to MID): the graph refuses a second lend; it sleeps unlent, and its leave does not touch its lend to MID
    donate::donate(&d, (1, MID), Kind::Call, &mut |_| {}).unwrap();
    assert_eq!(
        fence_enter((&mut threads, &mut walkers), &d, (1, SRC), &mut |_| {}),
        Entered::Unlent
    );
    // the walker itself held off by its own walk: unlent
    threads.get_mut(&WALKER).unwrap();
    assert_eq!(
        fence_enter((&mut threads, &mut walkers), &d, (WALKER, SRC), &mut |_| {}),
        Entered::Unlent
    );
    fence_leave((&mut threads, &mut walkers), &d, WALKER, &mut |_| {});
    // a VMO no walk fences: nothing to sleep on
    assert_eq!(
        fence_enter((&mut threads, &mut walkers), &d, (2, 0x999), &mut |_| {}),
        Entered::NoWalk
    );
    assert!(!is_fenced(&threads, 2));
    // a chain into 3 as long as the graph allows: its lend is refused (TooDeep)
    let mut prev = 3;
    for t in 1000..1000 + kcore::donate::MAX_DONATION_DEPTH as u64 {
        threads.try_insert(t, FenceLink::default()).unwrap();
        d.add(t, 1);
        if donate::donate(&d, (t, prev), Kind::Call, &mut |_| {}).is_err() {
            break;
        }
        prev = t;
    }
    let e = fence_enter((&mut threads, &mut walkers), &d, (3, CHILD), &mut |_| {});
    assert_eq!(e, Entered::Unlent, "a chain too long");
    assert_eq!(
        end_walk(&mut threads, &mut walkers, &d, &[SRC, CHILD]),
        vec![1, 3],
        "the unlent are woken with the rest"
    );
    fence_leave((&mut threads, &mut walkers), &d, 1, &mut |_| {});
    assert_eq!(
        donate::target(&d, 1),
        Some(MID),
        "the lend to another thread stays"
    );
    d.audit().unwrap();
}

#[test]
fn a_sleeper_whose_walker_left_the_graph_leaves_cleanly() {
    let (mut threads, mut walkers, d) = world(&[(1, 40)]);
    fence_enter((&mut threads, &mut walkers), &d, (1, SRC), &mut |_| {});
    donate::gone(&d, WALKER, &mut |_| {});
    fence_leave((&mut threads, &mut walkers), &d, 1, &mut |_| {});
    assert!(!is_fenced(&threads, 1));
    assert_eq!(donate::target(&d, 1), None);
    assert!(end_walk(&mut threads, &mut walkers, &d, &[SRC, CHILD]).is_empty());
    d.audit().unwrap();
}

#[test]
fn a_sleeper_whose_record_goes_leaves_the_list_whole() {
    let mut us = ksys::UserState::new();
    let mut d = HostGraph::new();
    for t in [WALKER, 1, 2, 3] {
        us.add_thread(t, 1, None).unwrap();
        d.add(t, 10);
    }
    us.walkers.reserve(1).unwrap();
    register(&mut us.walkers, &[SRC], WALKER);
    for t in [1, 2, 3] {
        fence_enter(
            (&mut us.fence_links, &mut us.walkers),
            &d,
            (t, SRC),
            &mut |_| {},
        );
    }
    // the middle one's record goes (its thread ended asleep)
    us.unregister_thread(2, &mut kcore::job::Jobs::new());
    donate::gone(&d, 2, &mut |_| {});
    let mut out = [0u64; 16];
    let n = fence_wake((&mut us.fence_links, &mut us.walkers), SRC, &mut out);
    let mut woken = out[..n].to_vec();
    woken.sort();
    assert_eq!(woken, vec![1, 3], "both others are still found");
}

/// `end_walk` for a walker other than `WALKER`.
fn end_walk_by(
    threads: &mut FenceLinks,
    walkers: &mut Walkers,
    d: &HostGraph,
    vmos: &[u64],
    walker: u64,
) -> Vec<u64> {
    let mut woken = Vec::new();
    // (bounded, as `end_walk`)
    for _ in 0..50 {
        let mut out = [0u64; 16];
        let mut n = 0;
        for &v in vmos {
            n += fence_wake((threads, walkers), v, &mut out[n..]);
        }
        if n == 0 {
            break;
        }
        for &t in &out[..n] {
            fence_unlend(d, t, walker, &mut |_| {});
        }
        woken.extend_from_slice(&out[..n]);
    }
    unregister(walkers, vmos, walker);
    woken.sort();
    woken
}

fn enter(threads: &mut FenceLinks, walkers: &mut Walkers, d: &HostGraph, me: u64) -> Entered {
    fence_enter((threads, walkers), d, (me, SRC), &mut |_| {})
}

fn leave(threads: &mut FenceLinks, walkers: &mut Walkers, d: &HostGraph, me: u64) {
    fence_leave((threads, walkers), d, me, &mut |_| {});
}

/// Review 2, finding 1: a walk's last section has run (its mark is down) but its end has not yet woken its sleepers when a second walk of the same
/// VMO registers. The second walk takes the record over **with its list**: whichever end comes first wakes the first walk's sleeper, and that
/// sleeper's own leave takes back its lend to the first walker (`fence_lent`), never left in place. This order: the second walk ends first.
#[test]
fn a_second_walk_of_the_vmo_keeps_the_first_walks_sleepers_when_it_ends_first() {
    const W2: u64 = 11;
    let (mut threads, mut walkers, d) = world(&[(1, 50), (2, 40), (W2, 6)]);
    assert_eq!(enter(&mut threads, &mut walkers, &d, 1), Entered::Lent);
    assert_eq!(donate::eff(&d, WALKER), Some(50));
    // the first walk's last section has run; before its end wakes anyone, W2 begins a walk of the same VMO
    walkers.reserve(1).unwrap();
    register(&mut walkers, &[SRC], W2);
    assert_eq!(enter(&mut threads, &mut walkers, &d, 2), Entered::Lent);
    assert_eq!(
        donate::eff(&d, W2),
        Some(40),
        "a new sleeper lends to the new walker"
    );
    // W2's end comes first: it wakes both, and takes back only the lend made to it
    assert_eq!(
        end_walk_by(&mut threads, &mut walkers, &d, &[SRC], W2),
        vec![1, 2],
        "the first walk's sleeper is not lost"
    );
    assert_eq!(donate::eff(&d, W2), Some(6));
    assert_eq!(
        donate::eff(&d, WALKER),
        Some(50),
        "1's lend is to the first walker"
    );
    // each woken thread leaves: 1's lend to the first walker goes with it
    leave(&mut threads, &mut walkers, &d, 1);
    leave(&mut threads, &mut walkers, &d, 2);
    assert_eq!(
        donate::eff(&d, WALKER),
        Some(5),
        "no lend outlives its wait (DN3)"
    );
    // the first walk's end, late, finds nobody and takes its own other record
    assert_eq!(
        end_walk(&mut threads, &mut walkers, &d, &[SRC, CHILD]),
        Vec::<u64>::new()
    );
    assert!(walkers.is_empty(), "the records went");
    for t in [1, 2] {
        let r = threads.get(&t).unwrap();
        assert_eq!((r.fence, r.lent, r.woken), (None, false, false));
    }
    d.audit().unwrap();
}

/// The other order: the first walk's end wakes every sleeper on the record, the second walk's too; the second walk's sleeper, its walk still
/// running, joins it again and lends again, and the record stays the second walk's until its end. A sleeper of the second walk killed mid-list
/// leaves the list whole.
#[test]
fn a_second_walk_of_the_vmo_keeps_the_first_walks_sleepers_when_the_first_ends_first() {
    const W2: u64 = 11;
    let (mut threads, mut walkers, d) = world(&[(1, 50), (2, 40), (3, 45), (W2, 6)]);
    assert_eq!(enter(&mut threads, &mut walkers, &d, 1), Entered::Lent);
    walkers.reserve(1).unwrap();
    register(&mut walkers, &[SRC], W2);
    assert_eq!(enter(&mut threads, &mut walkers, &d, 2), Entered::Lent);
    assert_eq!(enter(&mut threads, &mut walkers, &d, 3), Entered::Lent);
    assert_eq!(donate::eff(&d, W2), Some(45));
    // 3 is killed in the middle of the list (2 before it, 1 after it): the list stays whole
    leave(&mut threads, &mut walkers, &d, 3);
    assert_eq!(donate::eff(&d, W2), Some(40));
    // the first walk's end: both remaining sleepers woken; only the lend to the first walker goes
    assert_eq!(
        end_walk(&mut threads, &mut walkers, &d, &[SRC, CHILD]),
        vec![1, 2]
    );
    assert_eq!(donate::eff(&d, WALKER), Some(5));
    assert_eq!(
        donate::eff(&d, W2),
        Some(40),
        "2's lend is to the second walker"
    );
    assert!(
        walkers.get(&SRC).is_some(),
        "the second walk's record stays"
    );
    leave(&mut threads, &mut walkers, &d, 1);
    // 2 leaves (its lend goes), finds its walk still running and joins it again
    leave(&mut threads, &mut walkers, &d, 2);
    assert_eq!(donate::eff(&d, W2), Some(6));
    assert_eq!(enter(&mut threads, &mut walkers, &d, 2), Entered::Lent);
    assert_eq!(donate::eff(&d, W2), Some(40));
    assert_eq!(
        end_walk_by(&mut threads, &mut walkers, &d, &[SRC], W2),
        vec![2]
    );
    leave(&mut threads, &mut walkers, &d, 2);
    assert_eq!(donate::eff(&d, W2), Some(6));
    assert!(walkers.is_empty());
    d.audit().unwrap();
}
