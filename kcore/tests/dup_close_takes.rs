//! OD322: the instruction count of `handle_dup_close` (`make os-count`) rose with OSP4 part 1, which put every object under its own lock: a duplicate
//! looked the object up twice (its kind for the rights, then the reference) and a close four times (its kind, its list of observers, its count of
//! bindings, then the reference). Each look is a take of the object's lock, which on the kernel is a lock with its checker and its counters. A duplicate
//! that keeps the rights (`SAME`) takes the object's lock once, and a close of anything but a port takes it twice (the observers and the bindings in one
//! take, then the reference); a port's waiters are under its second lock, one more. OSP5: the hot close (`ipc::hot::close`, no `OBJ0`) of one handle of
//! several takes the object's lock as often (the handle's removal told, then the count), and the last close of an event three times (then the
//! destruction's drain of its observers).

use abi::rights::Rights;
use kcore::handle::HandleTable;
use kcore::ipc::*;
use kcore::order::slot_takes;

/// The slot-lock takes `f` makes on this thread.
fn takes<R>(f: impl FnOnce() -> R) -> (R, u64) {
    let before = slot_takes();
    let r = f();
    (r, slot_takes() - before)
}

#[test]
fn a_duplicate_and_a_close_look_at_the_object_once_each() {
    let mut own_reg = kcore::ipc::KOwned::new();
    let mut reg = own_reg.cx();
    reg.obs_enable().unwrap();
    let mut t = HandleTable::new(4096);
    let ev = event_create(&mut reg, &mut t).unwrap();
    // (the counter is live on this build: the create took slot locks)
    assert!(slot_takes() > 0, "the host build counts no slot takes");
    let (d, n) = takes(|| t.duplicate(&mut reg, ev, Rights::SAME).unwrap());
    assert_eq!(
        n, 1,
        "a duplicate with the same rights: the reference alone"
    );
    let (r, n) = takes(|| t.close_bounded(&mut reg, d));
    r.unwrap();
    assert_eq!(
        n, 2,
        "a close: the observers and bindings in one take, then the reference"
    );
    // a narrowing asks the object's kind (one more take)
    let narrower = Rights(t.get(ev).unwrap().rights.0 & !Rights::TRANSFER.0);
    let (d, n) = takes(|| t.duplicate(&mut reg, ev, narrower).unwrap());
    assert_eq!(n, 2, "a narrowing duplicate: the kind, then the reference");
    t.close_bounded(&mut reg, d).unwrap();
    // a port's waiters are under its second lock
    let port = port_create(&mut reg, &mut t).unwrap();
    let pd = t.duplicate(&mut reg, port, Rights::SAME).unwrap();
    let (r, n) = takes(|| t.close_bounded(&mut reg, pd));
    r.unwrap();
    assert_eq!(
        n, 3,
        "a port's close: the slot, its waiters' list, the reference"
    );
    // the last handle's close still destroys the object
    t.close_bounded(&mut reg, ev).unwrap();
    assert!(t.get(ev).is_err());
}

#[test]
fn a_hot_close_looks_at_the_object_as_often_as_the_full_one() {
    let mut own_reg = kcore::ipc::KOwned::new();
    let mut reg = own_reg.cx();
    let mut t = HandleTable::new(4096);
    let ev = event_create(&mut reg, &mut t).unwrap();
    let d = t.duplicate(&mut reg, ev, Rights::SAME).unwrap();
    let mut ans = kcore::observe::Answer::new();
    ans.fit(reg.shared()).unwrap();
    let mut v = kcore::observe::View::new(reg.shared(), &reg.timers, &mut ans);
    let (r, n) = takes(|| {
        let mut c = hot::Closed::default();
        hot::close(&mut v, &mut t, d, &mut c).map(|()| c)
    });
    assert!(!r.unwrap().destroyed());
    assert_eq!(
        n, 2,
        "a hot close of one handle of two: the observers and bindings in one take, then the reference"
    );
    let (r, n) = takes(|| {
        let mut c = hot::Closed::default();
        hot::close(&mut v, &mut t, ev, &mut c).map(|()| c)
    });
    assert!(r.unwrap().destroyed());
    assert_eq!(
        n, 3,
        "the last: the observers and bindings, the reference and the object taken out, its observers drained"
    );
}
