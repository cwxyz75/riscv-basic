//! The idle loops' backoff (T321 review 8) names the time an idle hart must be woken at (T382): a hart that finds work and a backoff not over halts with no timer armed
//! (an idle hart arms none), so without the end of the backoff as an event the batch waits for whatever wakes the hart next.

use kcore::reclaim::{IdleBackoff, IDLE_BACKOFF_MAX_NS, IDLE_BACKOFF_MIN_NS};

#[test]
fn a_hart_held_off_by_the_backoff_is_told_when_it_ends() {
    let b = IdleBackoff::new();
    assert_eq!(b.wake_at(1_000), None, "no backoff: a batch may run now");
    assert!(b.due(1_000));
    // a batch that took nothing sets the first backoff: the hart that finds it must wake when it ends, and a batch is due then
    b.done(1_000, 0);
    let t = b
        .wake_at(1_001)
        .expect("the backoff ends at a time the hart can arm");
    assert_eq!(t, 1_000 + IDLE_BACKOFF_MIN_NS);
    assert!(!b.due(t - 1), "held off until then");
    assert!(b.due(t), "due at the time the hart was told");
    assert_eq!(b.wake_at(t), None, "nothing to wait for once it is over");
    // each fruitless batch doubles it, to the limit
    let mut now = t;
    let mut last = IDLE_BACKOFF_MIN_NS;
    for _ in 0..12 {
        b.done(now, 0);
        let end = b.wake_at(now + 1).expect("still backing off");
        let wait = end - now;
        assert!(wait >= last && wait <= IDLE_BACKOFF_MAX_NS);
        last = wait;
        now = end;
    }
    assert_eq!(last, IDLE_BACKOFF_MAX_NS);
    // a batch that took something clears it
    b.done(now, 1);
    assert_eq!(b.wake_at(now + 1), None);
}
