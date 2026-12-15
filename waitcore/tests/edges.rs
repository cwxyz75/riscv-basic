//! What an edge-triggered binding is told of an `eventfd` and a `signalfd` (EPL3), as Linux's `EPOLLET`.

use waitcore::evcount::{raises, Wake};
use waitcore::sigfd::publication;

#[test]
fn a_write_wakes_readers_and_a_read_writers_and_neither_the_other() {
    // (both levels up before and after)
    let up = (true, true);
    assert_eq!(raises(up, up, Wake::Readers), (true, false));
    assert_eq!(raises(up, up, Wake::Writers), (false, true));
    assert_eq!(raises(up, up, Wake::None), (false, false));
}

#[test]
fn a_level_that_comes_up_is_raised_whoever_publishes() {
    for wake in [Wake::None, Wake::Readers, Wake::Writers] {
        assert_eq!(raises((true, true), (false, false), wake), (true, true));
    }
    // and one that is not wanted never is
    assert_eq!(
        raises((false, false), (true, true), Wake::Readers),
        (false, false)
    );
}

#[test]
fn each_signal_that_becomes_pending_is_told_once() {
    assert_eq!(publication(0, 0b01), Some(true));
    assert_eq!(publication(0b01, 0b01), None); // (pending already: a standard signal coalesces)
    assert_eq!(publication(0b01, 0b11), Some(true)); // another, though never drained
    assert_eq!(publication(0b11, 0b10), None); // one taken: nothing new
    assert_eq!(publication(0b10, 0), Some(false));
    assert_eq!(publication(0, 0), None);
}
