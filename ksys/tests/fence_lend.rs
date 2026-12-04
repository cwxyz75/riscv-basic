//! T335 C (OD284): a thread a walk's fence holds off lends its effective priority to the walker until the walk ends or it leaves the wait (the
//! donation graph, as a PI futex's waiter); the walk's end wakes exactly the threads asleep on it, however many, and no other donor of the walker.
use kcore::donate::Donations;
use ksys::fence::{fence_enter, fence_leave, fence_wake, is_fenced};
use ksys::{Threads, UThread};

const WALKER: u64 = 10;
const MID: u64 = 20;

fn world(sleepers: &[(u64, u8)]) -> (Threads, Donations) {
    let mut threads = Threads::new();
    let mut d = Donations::new();
    for &(t, prio) in [(WALKER, 5u8), (MID, 30)].iter().chain(sleepers) {
        threads.try_insert(t, UThread::default()).unwrap();
        d.add_thread(t, prio).unwrap();
    }
    (threads, d)
}

#[test]
fn a_held_off_thread_lends_its_priority_to_the_walker_until_the_walk_ends() {
    // a walker at 5, a busy thread at 30, a faulter at 50
    let (mut threads, mut d) = world(&[(1, 50)]);
    let mut changes = Vec::new();
    assert!(fence_enter(&mut threads, &mut d, (1, WALKER), &mut |c| {
        changes.extend_from_slice(c)
    }));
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
    // the walk ends: the sleeper is woken (once), and lends until it leaves its wait, as it runs again
    let mut out = [0u64; 4];
    let n = fence_wake(&mut threads, &mut d, WALKER, &mut out, &mut |_| {});
    assert_eq!(&out[..n], &[1]);
    assert!(!is_fenced(&threads, 1));
    assert_eq!(
        fence_wake(&mut threads, &mut d, WALKER, &mut out, &mut |_| {}),
        0,
        "woken once"
    );
    assert_eq!(
        d.eff(WALKER),
        Some(50),
        "the walker keeps the lend through its call's tail"
    );
    fence_leave(&mut threads, &mut d, 1, &mut |_| {});
    assert_eq!(d.eff(WALKER), Some(5));
    fence_leave(&mut threads, &mut d, 1, &mut |_| {});
    assert_eq!(d.eff(WALKER), Some(5), "a second leave changes nothing");
    d.audit().unwrap();
}

#[test]
fn the_walker_runs_at_the_best_of_the_threads_it_holds_off_and_a_leaver_takes_its_lend_back() {
    let (mut threads, mut d) = world(&[(1, 40), (2, 60), (3, 45)]);
    for t in [1, 2, 3] {
        fence_enter(&mut threads, &mut d, (t, WALKER), &mut |_| {});
    }
    assert_eq!(d.eff(WALKER), Some(60));
    // the best one leaves (killed): the walker drops to the next best
    fence_leave(&mut threads, &mut d, 2, &mut |_| {});
    assert!(!is_fenced(&threads, 2));
    assert_eq!(d.eff(WALKER), Some(45));
    d.audit().unwrap();
}

#[test]
fn the_walks_end_wakes_every_sleeper_however_many_and_no_other_donor() {
    // 100 sleepers (no table, no cap), and a thread lending to the walker for another reason (a channel_call client)
    let sleepers: Vec<(u64, u8)> = (100..200).map(|t| (t, 20)).collect();
    let (mut threads, mut d) = world(&sleepers);
    threads.try_insert(7, UThread::default()).unwrap();
    d.add_thread(7, 33).unwrap();
    d.donate(7, WALKER).unwrap();
    for &(t, _) in &sleepers {
        fence_enter(&mut threads, &mut d, (t, WALKER), &mut |_| {});
    }
    let mut woken = Vec::new();
    // (bounded: a wake that kept giving the same threads would loop forever)
    for _ in 0..20 {
        let mut out = [0u64; 16];
        let n = fence_wake(&mut threads, &mut d, WALKER, &mut out, &mut |_| {});
        if n == 0 {
            break;
        }
        woken.extend_from_slice(&out[..n]);
    }
    woken.sort();
    assert_eq!(woken, (100..200).collect::<Vec<_>>());
    for &t in &woken {
        fence_leave(&mut threads, &mut d, t, &mut |_| {});
    }
    assert_eq!(d.target(7), Some(WALKER), "the other donor still lends");
    assert_eq!(d.eff(WALKER), Some(33));
    d.audit().unwrap();
}
