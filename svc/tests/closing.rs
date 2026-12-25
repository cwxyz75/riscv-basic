//! STR12: what a refusal looks at is the closed connections' objects, never the live ones.
use svc::Closing;

#[test]
fn a_refusal_looks_only_at_what_was_closed_whatever_is_alive() {
    for alive in [1u64, 1000] {
        let mut c = Closing::new();
        // `alive` objects are held by open connections: nothing is noted for them. One connection closed.
        c.note(alive + 1);
        let before = c.visits();
        let got = c.take_unheld(|id| id == alive + 1);
        assert_eq!(got.as_slice(), &[alive + 1]);
        assert_eq!(c.visits() - before, 1, "one look, with {alive} alive");
        assert!(c.is_empty());
    }
}

#[test]
fn an_object_still_held_stays_noted_and_is_looked_at_once_per_refusal() {
    let mut c = Closing::new();
    c.note(1);
    c.note(2);
    let got = c.take_unheld(|id| id == 1);
    assert_eq!(got.as_slice(), &[1]);
    assert_eq!(c.len(), 1);
    assert!(c.take_unheld(|_| false).is_empty());
    assert_eq!(c.visits(), 3);
    c.forget(2);
    assert!(c.is_empty());
}
