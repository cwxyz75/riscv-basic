//! The report of the page cache's size to `memd`: one that could not be built was not said, and is sent at the next interval.

use fileserver::memd::Report;

#[global_allocator]
static A: failalloc::Failing = failalloc::Failing;

#[test]
fn a_report_that_could_not_be_built_is_sent_again() {
    let mut r = Report::new(3, 0);
    failalloc::start(1);
    failalloc::arm();
    let refused = r.request(40, 100, 100, false);
    assert!(failalloc::disarm() >= 1);
    assert!(refused.is_none(), "there was no memory for it");
    assert_eq!(
        r.due(40, 100),
        Some(200),
        "the figure is not said yet, and is tried at the next interval"
    );
    assert!(r.request(40, 150, 100, false).is_none(), "not before");
    assert!(
        r.request(40, 200, 100, false).is_some(),
        "the same figure, sent"
    );
    assert_eq!(r.due(40, 100), None, "said");
    assert!(r.request(40, 400, 100, false).is_none());
}
