//! T394, S4: which pager requests are asked for an answer. A GRANT whose fifth word is `UNUSED` is a notice: a pager that answers grants (fsd, memfsd, the suite's pagers) answers only the others.
use abi::pager::{asks_for_grant, BY_FAULT, GRANT, READ, UNUSED, UNUSED_FAULT, WRITEBACK};

#[test]
fn the_notice_of_an_unused_grant_is_no_request_for_one() {
    assert!(asks_for_grant(GRANT, 0), "a call's request");
    assert!(asks_for_grant(GRANT, BY_FAULT), "a fault's request");
    assert!(!asks_for_grant(GRANT, UNUSED), "the notice");
    assert!(
        !asks_for_grant(GRANT, UNUSED_FAULT),
        "the notice of an abandoned wait"
    );
    assert!(!asks_for_grant(READ, 0));
    assert!(!asks_for_grant(WRITEBACK, UNUSED));
    // (the three fifth words are distinct, and the notice is not a fault's)
    const {
        assert!(
            UNUSED != 0
                && UNUSED != BY_FAULT
                && UNUSED_FAULT != UNUSED
                && UNUSED_FAULT != 0
                && UNUSED_FAULT != BY_FAULT
        )
    };
}
