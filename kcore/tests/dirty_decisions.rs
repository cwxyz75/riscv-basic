//! STR6 re-review: the decisions of a writer's wait that the kernel makes between its sleeps (`kcore::dirty`), as functions the host can run. The kernel's `DirtyWait::sleep` and
//! `pager_wait_writeback` call exactly these.
//!
//! Mutation checks: let `settle` return `Woken` for a `Stopped` (F3), let `none_found` ignore `woken` (F4), let it answer `Quota` with nothing tried (F5), or let `window_before_pick` answer false
//! (F6): the test of that name fails.
use abi::status::Status;
use kcore::dirty::{none_found, settle, window_before_pick, NoPick, WbEnd};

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

/// F4 and F5: with no VMO left to ask, a wake that has come is taken (never QUOTA); with VMOs set aside the writer fails QUOTA; with none tried it sleeps on its node alone (the credit that
/// follows is certain), and never polls.
#[test]
fn a_search_that_finds_none_takes_a_wake_that_came_then_fails_or_sleeps() {
    for tried in 0..9 {
        for ended in [false, true] {
            assert_eq!(
                none_found(true, tried, ended),
                NoPick::Woken,
                "{tried} tried"
            );
        }
    }
    assert_eq!(none_found(false, 1, false), NoPick::Quota);
    assert_eq!(none_found(false, 8, false), NoPick::Quota);
    assert_eq!(none_found(false, 0, false), NoPick::Sleep);
    // (a VMO that ended has pages the drain will credit, and wake the writer for: QUOTA now would fail for room that is coming)
    assert_eq!(none_found(false, 1, true), NoPick::Sleep);
    assert_eq!(none_found(false, 8, true), NoPick::Sleep);
}

/// F6: the interrupts get their turn between two searches of one wait and not before the first.
#[test]
fn the_interrupts_get_a_turn_between_two_searches() {
    assert!(!window_before_pick(0));
    for n in 1..9 {
        assert!(window_before_pick(n));
    }
}
