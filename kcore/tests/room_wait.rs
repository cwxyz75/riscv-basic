//! A creating call's wait for the collector (KSC6): the wait of a call that has not waited yet, however it is made, waits for a pass when garbage was made
//! since the last one. The kernel makes a call's wait with `Default` (`CallCx`), which was once the derived one: "covered by events 0", not "not waited",
//! so the call was judged as one whose covering pass had ended, and was answered at once whenever the last pass had freed nothing.

use kcore::object::{RoomStep, RoomWait};

#[test]
fn a_default_wait_is_a_call_that_has_not_waited() {
    assert_eq!(RoomWait::default(), RoomWait::new());
    let owned = kcore::ipc::KOwned::new();
    let shared = owned.reg.shared();
    // (a pass that freed nothing, then garbage made)
    shared.note_event();
    shared.pass_begins();
    shared.pass_ended(0);
    shared.note_event();
    let mut w = RoomWait::default();
    assert_eq!(shared.room_step(&mut w, true), RoomStep::Wait);
}
