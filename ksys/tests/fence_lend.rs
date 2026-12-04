//! T335 C (OD284): a thread a walk's fence holds off lends its effective priority to the walker until it leaves its wait or the walk's end takes the
//! lend back (the donation graph, as a PI futex's waiter); the walk's end wakes exactly the threads asleep on its VMOs, however many, a thread whose
//! lend was refused among them, and no other donor of the walker.
use kcore::donate::Donations;
use ksys::fence::{
    fence_enter, fence_leave, fence_unlend, fence_wake, is_fenced, register, unregister, Entered,
    Walkers,
};
use ksys::{Threads, UThread};

const WALKER: u64 = 10;
const MID: u64 = 20;
const SRC: u64 = 0x100;
const CHILD: u64 = 0x200;

fn world(sleepers: &[(u64, u8)]) -> (Threads, Walkers, Donations) {
    let mut threads = Threads::new();
    let mut d = Donations::new();
    for &(t, prio) in [(WALKER, 5u8), (MID, 30)].iter().chain(sleepers) {
        threads.try_insert(t, UThread::default()).unwrap();
        d.add_thread(t, prio).unwrap();
    }
    let mut walkers = Walkers::new();
    walkers.reserve(2).unwrap();
    register(&mut walkers, &[SRC, CHILD], WALKER);
    (threads, walkers, d)
}

/// Every sleeper of `vmos`, woken as the kernel wakes them (16 at a time), with their lends taken back.
fn end_walk(
    threads: &mut Threads,
    walkers: &mut Walkers,
    d: &mut Donations,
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
    let (mut threads, mut walkers, mut d) = world(&[(1, 50)]);
    let mut changes = Vec::new();
    let e = fence_enter((&mut threads, &mut walkers), &mut d, (1, SRC), &mut |c| {
        changes.extend_from_slice(c)
    });
    assert_eq!(e, Entered::Lent);
    assert!(is_fenced(&threads, 1));
    assert_eq!(
        d.eff(WALKER),
        Some(50),
        "the walker runs at the held-off thread's priority"
    );
    assert!(d.eff(WALKER) > d.eff(MID), "and so before the busy thread");
    assert!(
        changes.iter().any(|c| c.tid == WALKER && c.eff == 50),
        "the kernel is told"
    );
    // the walk ends: the sleeper is woken once, the lend goes, the record goes
    assert_eq!(
        end_walk(&mut threads, &mut walkers, &mut d, &[SRC, CHILD]),
        vec![1]
    );
    assert!(!is_fenced(&threads, 1));
    assert_eq!(d.eff(WALKER), Some(5));
    assert!(walkers.is_empty(), "the records went");
    // its own leave after the wake changes nothing, and a second one neither
    fence_leave((&mut threads, &mut walkers), &mut d, 1, &mut |_| {});
    fence_leave((&mut threads, &mut walkers), &mut d, 1, &mut |_| {});
    assert_eq!(d.eff(WALKER), Some(5));
    assert_eq!(threads.get(&1).unwrap().fence, None);
    d.audit().unwrap();
}

#[test]
fn the_walker_runs_at_the_best_of_the_threads_it_holds_off_and_a_leaver_takes_its_lend_back() {
    let (mut threads, mut walkers, mut d) = world(&[(1, 40), (2, 60), (3, 45)]);
    for (t, v) in [(1, SRC), (2, CHILD), (3, SRC)] {
        assert_eq!(
            fence_enter((&mut threads, &mut walkers), &mut d, (t, v), &mut |_| {}),
            Entered::Lent
        );
    }
    assert_eq!(d.eff(WALKER), Some(60));
    // the best one leaves before the end (killed): off its list, its lend gone, the walker drops to the next best
    fence_leave((&mut threads, &mut walkers), &mut d, 2, &mut |_| {});
    assert!(!is_fenced(&threads, 2));
    assert_eq!(d.eff(WALKER), Some(45));
    // one in the middle of a list leaves too: the list stays whole
    fence_leave((&mut threads, &mut walkers), &mut d, 3, &mut |_| {});
    assert_eq!(
        end_walk(&mut threads, &mut walkers, &mut d, &[SRC, CHILD]),
        vec![1],
        "only the one left asleep"
    );
    assert_eq!(d.eff(WALKER), Some(5));
    d.audit().unwrap();
}

#[test]
fn the_walks_end_wakes_every_sleeper_however_many_and_no_other_donor() {
    // 100 sleepers (no table, no cap), and a thread lending to the walker for another reason (a channel_call client)
    let sleepers: Vec<(u64, u8)> = (100..200).map(|t| (t, 20)).collect();
    let (mut threads, mut walkers, mut d) = world(&sleepers);
    threads.try_insert(7, UThread::default()).unwrap();
    d.add_thread(7, 33).unwrap();
    d.donate(7, WALKER).unwrap();
    for &(t, _) in &sleepers {
        fence_enter(
            (&mut threads, &mut walkers),
            &mut d,
            (t, if t % 2 == 0 { SRC } else { CHILD }),
            &mut |_| {},
        );
    }
    assert_eq!(
        end_walk(&mut threads, &mut walkers, &mut d, &[SRC, CHILD]),
        (100..200).collect::<Vec<_>>()
    );
    assert_eq!(d.target(7), Some(WALKER), "the other donor still lends");
    assert_eq!(d.eff(WALKER), Some(33));
    d.audit().unwrap();
}

#[test]
fn a_thread_whose_lend_is_refused_is_still_woken_and_a_foreign_lend_is_left_alone() {
    let (mut threads, mut walkers, mut d) = world(&[(1, 40), (2, 40), (3, 40)]);
    // 1 already lends elsewhere (to MID): the graph refuses a second lend; it sleeps unlent, and its leave does not touch its lend to MID
    d.donate(1, MID).unwrap();
    assert_eq!(
        fence_enter((&mut threads, &mut walkers), &mut d, (1, SRC), &mut |_| {}),
        Entered::Unlent
    );
    // the walker itself held off by its own walk: unlent
    threads.get_mut(&WALKER).unwrap();
    assert_eq!(
        fence_enter(
            (&mut threads, &mut walkers),
            &mut d,
            (WALKER, SRC),
            &mut |_| {}
        ),
        Entered::Unlent
    );
    fence_leave((&mut threads, &mut walkers), &mut d, WALKER, &mut |_| {});
    // a VMO no walk fences: nothing to sleep on
    assert_eq!(
        fence_enter(
            (&mut threads, &mut walkers),
            &mut d,
            (2, 0x999),
            &mut |_| {}
        ),
        Entered::NoWalk
    );
    assert!(!is_fenced(&threads, 2));
    // a chain into 3 as long as the graph allows: its lend is refused (TooDeep)
    let mut prev = 3;
    for t in 1000..1000 + kcore::donate::MAX_DONATION_DEPTH as u64 {
        threads.try_insert(t, UThread::default()).unwrap();
        d.add_thread(t, 1).unwrap();
        if d.donate(t, prev).is_err() {
            break;
        }
        prev = t;
    }
    let e = fence_enter(
        (&mut threads, &mut walkers),
        &mut d,
        (3, CHILD),
        &mut |_| {},
    );
    assert_eq!(e, Entered::Unlent, "a chain too long");
    assert_eq!(
        end_walk(&mut threads, &mut walkers, &mut d, &[SRC, CHILD]),
        vec![1, 3],
        "the unlent are woken with the rest"
    );
    fence_leave((&mut threads, &mut walkers), &mut d, 1, &mut |_| {});
    assert_eq!(d.target(1), Some(MID), "the lend to another thread stays");
    d.audit().unwrap();
}

#[test]
fn a_sleeper_whose_walker_left_the_graph_leaves_cleanly() {
    let (mut threads, mut walkers, mut d) = world(&[(1, 40)]);
    fence_enter((&mut threads, &mut walkers), &mut d, (1, SRC), &mut |_| {});
    d.remove_thread(WALKER);
    fence_leave((&mut threads, &mut walkers), &mut d, 1, &mut |_| {});
    assert!(!is_fenced(&threads, 1));
    assert_eq!(d.target(1), None);
    assert!(end_walk(&mut threads, &mut walkers, &mut d, &[SRC, CHILD]).is_empty());
    d.audit().unwrap();
}

#[test]
fn a_sleeper_whose_record_goes_leaves_the_list_whole() {
    let mut us = ksys::UserState::new();
    let mut d = Donations::new();
    for t in [WALKER, 1, 2, 3] {
        us.threads.try_insert(t, UThread::default()).unwrap();
        d.add_thread(t, 10).unwrap();
    }
    us.walkers.reserve(1).unwrap();
    register(&mut us.walkers, &[SRC], WALKER);
    for t in [1, 2, 3] {
        fence_enter(
            (&mut us.threads, &mut us.walkers),
            &mut d,
            (t, SRC),
            &mut |_| {},
        );
    }
    // the middle one's record goes (its thread ended asleep)
    us.unregister_thread(2, &mut kcore::job::Jobs::new());
    let _ = d.remove_thread(2);
    let mut out = [0u64; 16];
    let n = fence_wake((&mut us.threads, &mut us.walkers), SRC, &mut out);
    let mut woken = out[..n].to_vec();
    woken.sort();
    assert_eq!(woken, vec![1, 3], "both others are still found");
}
