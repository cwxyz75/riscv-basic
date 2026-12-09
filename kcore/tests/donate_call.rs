//! DC1 with no `OBJ0` (OSP4 part 3): the reader of a `channel_call` request is lent its caller's priority only while that call lasts. The kernel makes the
//! donation under the channel's lock (`donate_for_call`, in one take of `PI` with the check of the call), and the caller's end of the call clears its
//! call and revokes in one take (`call_end`), so a donation made after the end (a read that took the request after the caller timed out, on another
//! hart) is refused, whatever the order the two harts reach `PI` in.
use kcore::donate::{self, host::HostGraph};

const CALLER: u64 = 1;
const READER: u64 = 2;
const OTHER: u64 = 3;

fn graph() -> HostGraph {
    let mut d = HostGraph::new();
    d.add(CALLER, 20);
    d.add(READER, 5);
    d.add(OTHER, 5);
    d
}

fn eff(d: &HostGraph, t: u64) -> Option<u8> {
    donate::eff(d, t)
}

#[test]
fn a_reader_is_lent_the_callers_priority_while_the_call_lasts() {
    let d = graph();
    donate::call_begin(&d, CALLER, 7);
    donate::donate_for_call(&d, (CALLER, 7), READER, &mut |_| {}).unwrap();
    assert_eq!(
        eff(&d, READER),
        Some(20),
        "the reader runs at its caller's priority"
    );
    donate::call_end(&d, CALLER, &mut |_| {});
    assert_eq!(
        eff(&d, READER),
        Some(5),
        "the call's end takes the loan back"
    );
}

#[test]
fn a_donation_for_a_call_that_ended_is_not_made() {
    let d = graph();
    donate::call_begin(&d, CALLER, 7);
    donate::call_end(&d, CALLER, &mut |_| {}); // (the caller timed out first)
    donate::donate_for_call(&d, (CALLER, 7), READER, &mut |_| {}).unwrap();
    assert_eq!(
        eff(&d, READER),
        Some(5),
        "no loan outlives the call it was for"
    );
    // (nor one for an earlier call of the same caller, now in a new one)
    donate::call_begin(&d, CALLER, 8);
    donate::donate_for_call(&d, (CALLER, 7), OTHER, &mut |_| {}).unwrap();
    assert_eq!(eff(&d, OTHER), Some(5), "a loan is for its own call only");
    donate::donate_for_call(&d, (CALLER, 8), OTHER, &mut |_| {}).unwrap();
    assert_eq!(
        eff(&d, OTHER),
        Some(20),
        "and the current call's reader is lent"
    );
}
