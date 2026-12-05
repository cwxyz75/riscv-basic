//! `PrioQueues::top_where_in`: a pull looks only at the levels the pulling hart would run, so a long queue of equal threads behind a busy hart is not
//! walked thread by thread with the queue's lock held (the 4 GiB Kernel test's 33,000 threads queued on one hart, four harts, never finished a boot).
use core::cell::Cell;
use kcore::sched2::PrioQueues;

#[test]
fn a_level_not_named_is_not_asked_about_at_all() {
    let mut q = PrioQueues::new();
    for t in 1..=5000u64 {
        q.push_back(10, t);
    }
    q.push_back(20, 9000);
    let asked = Cell::new(0u32);
    let ok = |t: u64| {
        asked.set(asked.get() + 1);
        t == 9000
    };
    // only level 20 named: found on the first ask, the 5000 of level 10 never asked
    assert_eq!(q.top_where_in(1 << 20, &ok), Some((9000, 20)));
    assert_eq!(asked.get(), 1);
    // neither level named: nothing, and nothing asked
    asked.set(0);
    assert_eq!(q.top_where_in(1 << 5, &ok), None);
    assert_eq!(asked.get(), 0);
    // level 10 alone, with `ok` refusing every thread of it: all of them are asked (the cost the levels spare the caller)
    asked.set(0);
    assert_eq!(q.top_where_in(1 << 10, &ok), None);
    assert_eq!(asked.get(), 5000);
    // all levels: the same answer as `top_where`
    assert_eq!(q.top_where_in(!0, &ok), q.top_where(&ok));
}
