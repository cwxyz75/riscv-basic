//! STR6 re-review: the decisions of a writer's wait that the kernel makes between its sleeps (`kcore::dirty`), as functions the host can run. The kernel's `DirtyWait::sleep` and
//! `pager_wait_writeback` call exactly these.
//!
//! Mutation checks: let `settle` return `Woken` for a `Stopped` (F3), let `none_found` ignore `woken`, or let `window_before_pick` answer false
//! (F6): the test of that name fails.
use abi::status::Status;
use kcore::dirty::{none_found, settle, window_before_pick, Level, NoPick, VecDQueue, WbEnd};
use std::sync::atomic::Ordering;

/// F3: a wake that came before another end took effect is the wake, except a stop: the interrupt is the stop's call's to take, so a stop is never turned into a wake.
#[test]
fn a_stop_is_never_turned_into_a_wake_and_every_other_end_is() {
    assert_eq!(settle(WbEnd::Stopped, true), WbEnd::Stopped);
    assert_eq!(settle(WbEnd::Stopped, false), WbEnd::Stopped);
    for r in [
        WbEnd::Nothing,
        WbEnd::Again,
        WbEnd::Pager(Status::PeerClosed),
        WbEnd::Pager(Status::BadState),
    ] {
        assert_eq!(settle(r, true), WbEnd::Woken, "{r:?} with a wake came");
        assert_eq!(settle(r, false), r, "{r:?} with none");
    }
    assert_eq!(settle(WbEnd::Woken, false), WbEnd::Woken);
}

/// STR6 fifth re-review: a writer whose search finds none sleeps **only on an event that is provably certain** (its level's count reads 0, or the entry of a VMO that ended is still held), else it looks at
/// the charge once and then fails QUOTA; a wake that has come is always taken. In particular nothing sleeps on "a credit is surely coming" with no such evidence.
///
/// Mutation checks: sleep when `looked` or with no evidence (the stranding), ignore `woken`, or retry without end.
#[test]
fn a_search_that_finds_none_sleeps_only_on_a_certain_event() {
    for zero in [false, true] {
        for held in [false, true] {
            for looked in [false, true] {
                assert_eq!(none_found(true, (zero, held), looked), NoPick::Woken);
                let want = if zero || held {
                    NoPick::Sleep
                } else if !looked {
                    NoPick::Retry
                } else {
                    NoPick::Quota
                };
                assert_eq!(
                    none_found(false, (zero, held), looked),
                    want,
                    "{zero} {held} {looked}"
                );
            }
        }
    }
    // (nothing known: one more look, then QUOTA, never a sleep)
    assert_eq!(none_found(false, (false, false), false), NoPick::Retry);
    assert_eq!(none_found(false, (false, false), true), NoPick::Quota);
}

/// F6: the interrupts get their turn between two searches of one wait and not before the first.
#[test]
fn the_interrupts_get_a_turn_between_two_searches() {
    assert!(!window_before_pick(0));
    for n in 1..9 {
        assert!(window_before_pick(n));
    }
}

/// STR6 third re-review F1 (the wake storm): twelve writers wait at a level whose count stays above 0; **one** VMO ends (one credit that owes everyone a wake). The worker wakes eight at a time with the
/// lock let go between batches, and each woken writer finds no room and links again. Every writer is woken **once**, the wakes are no more than the writers linked at the credit, and the four
/// writers behind the first eight are woken in the second batch (a woken writer linked again goes to the back, not the front).
///
/// Mutation checks: add a huge owed again in `credited` (the old `EVERYONE`: the storm, the loop's bound is hit), or make `arrive` link at the front (the same eight are woken again).
#[test]
fn one_ending_credit_wakes_each_of_twelve_writers_once_though_each_links_again() {
    let l = Level::new();
    l.paid.store(5, Ordering::SeqCst);
    let mut q = VecDQueue::default();
    for id in 0..12usize {
        q.name(id, id as u64 + 1);
        assert!(l.arrive(&mut q, id));
    }
    assert!(l.credited(1, true), "writers are linked");
    let mut wakes = vec![0u32; 12];
    for round in 0..100 {
        let mut out = [0u64; 8];
        let (n, more) = l.wake(&mut q, &mut out);
        let woken: Vec<usize> = (0..12).filter(|i| q.is_woken(*i)).collect();
        assert_eq!(woken.len(), n, "the nodes marked are the wakes made");
        for id in woken {
            wakes[id] += 1;
            // (the writer charges again, finds the room taken, and links again)
            q.rearm(id);
            assert!(l.arrive(&mut q, id));
        }
        if n == 0 && !more {
            break;
        }
        assert!(round < 50, "the wake does not end: a storm");
    }
    assert_eq!(
        wakes.iter().sum::<u32>(),
        12,
        "no more wakes than writers linked at the credit: {wakes:?}"
    );
    assert!(
        wakes.iter().all(|&w| w == 1),
        "each writer woken once: {wakes:?}"
    );
}
