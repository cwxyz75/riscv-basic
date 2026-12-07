//! DC1 with no `OBJ0` (OSP4 part 3): the reader of a `channel_call` request is lent its caller's priority only while that call lasts. The kernel makes the
//! donation under the channel's lock (`donate_for_call`, in one take of `PI` with the check of the call), and the caller's end of the call clears its
//! call and revokes in one take (`call_end`), so a donation made after the end (a read that took the request after the caller timed out, on another
//! hart) is refused, whatever the order the two harts reach `PI` in.
use kcore::donate::Donations;

const CALLER: u64 = 1;
const READER: u64 = 2;
const OTHER: u64 = 3;

fn graph() -> Donations {
    let mut d = Donations::new();
    d.add_thread(CALLER, 20).unwrap();
    d.add_thread(READER, 5).unwrap();
    d.add_thread(OTHER, 5).unwrap();
    d
}

#[test]
fn a_reader_is_lent_the_callers_priority_while_the_call_lasts() {
    let mut d = graph();
    d.call_begin(CALLER, 7);
    d.donate_for_call(CALLER, 7, READER).unwrap();
    assert_eq!(
        d.eff(READER),
        Some(20),
        "the reader runs at its caller's priority"
    );
    d.call_end(CALLER);
    assert_eq!(d.eff(READER), Some(5), "the call's end takes the loan back");
}

#[test]
fn a_donation_for_a_call_that_ended_is_not_made() {
    let mut d = graph();
    d.call_begin(CALLER, 7);
    d.call_end(CALLER); // (the caller timed out first)
    d.donate_for_call(CALLER, 7, READER).unwrap();
    assert_eq!(
        d.eff(READER),
        Some(5),
        "no loan outlives the call it was for"
    );
    // (nor one for an earlier call of the same caller, now in a new one)
    d.call_begin(CALLER, 8);
    d.donate_for_call(CALLER, 7, OTHER).unwrap();
    assert_eq!(d.eff(OTHER), Some(5), "a loan is for its own call only");
    d.donate_for_call(CALLER, 8, OTHER).unwrap();
    assert_eq!(
        d.eff(OTHER),
        Some(20),
        "and the current call's reader is lent"
    );
}
