//! T394, S4: which pager requests are asked for an answer. A GRANT whose fifth word is `UNUSED` is the contentless "look again" notice: a pager that answers grants (fsd, memfsd, the suite's pagers) answers only the others.
use abi::pager::{asks_for_grant, BY_FAULT, GRANT, READ, REVOKE_IDLE, UNUSED, WRITEBACK};

#[test]
fn the_look_again_notice_is_no_request_for_a_grant() {
    assert!(asks_for_grant(GRANT, 0), "a call's request");
    assert!(asks_for_grant(GRANT, BY_FAULT), "a fault's request");
    assert!(!asks_for_grant(GRANT, UNUSED), "the notice");
    assert!(!asks_for_grant(READ, 0));
    assert!(!asks_for_grant(WRITEBACK, UNUSED));
    // (the fifth words are distinct, and the revoke's flag is one bit)
    const { assert!(UNUSED != 0 && UNUSED != BY_FAULT && REVOKE_IDLE == 1) };
}
