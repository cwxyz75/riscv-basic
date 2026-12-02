//! T326, OD241: the RESIZE right. It is an assigned bit, the full VMO rights and `ALL` carry it, and like every right it only shrinks: a duplicate or a
//! replacement of a handle that lacks it cannot gain it, and a valid rights word may name it.
use abi::rights::Rights;
use abi::status::Status;
use kcore::handle::HandleTable;
use kcore::ipc::{event_create, Kobjs};

#[test]
fn resize_is_bit_18_and_part_of_all_and_of_the_vmo_rights() {
    assert_eq!(Rights::RESIZE.0, 1 << 18);
    assert!(Rights::ALL.contains(Rights::RESIZE));
    assert!(Rights::VMO.contains(Rights::RESIZE));
    assert!(Rights::RESIZE.is_valid());
    assert!(!Rights(1 << 19).is_valid(), "the next bit is not assigned");
    // every other object kind's rights lack it
    for r in [
        Rights::CHANNEL,
        Rights::PROCESS,
        Rights::SOCKET,
        Rights::PORT,
        Rights::PAGER,
        Rights::THREAD,
        Rights::JOB,
        Rights::EVENT,
        Rights::INTERRUPT,
        Rights::IODOMAIN,
    ] {
        assert!(!r.contains(Rights::RESIZE), "{r:?}");
    }
}

#[test]
fn rights_only_shrink_for_resize_too() {
    let mut reg = Kobjs::new();
    let mut t = HandleTable::new(16);
    let ev = event_create(&mut reg, &mut t).unwrap();
    let obj = t.get(ev).unwrap().obj;
    let no_resize = Rights(Rights::VMO.0 & !Rights::RESIZE.0);
    let weak = t.insert(&mut reg, obj, no_resize).unwrap();
    let full = t.insert(&mut reg, obj, Rights::VMO).unwrap();
    // a handle without RESIZE cannot be duplicated or replaced into one with it, and the same-rights word keeps what it had
    assert_eq!(
        t.duplicate(&mut reg, weak, Rights::VMO),
        Err(Status::AccessDenied)
    );
    assert_eq!(
        t.duplicate(&mut reg, weak, Rights::RESIZE),
        Err(Status::AccessDenied)
    );
    assert_eq!(
        t.replace(&mut reg, weak, Rights::VMO),
        Err(Status::AccessDenied)
    );
    let same = t.duplicate(&mut reg, weak, Rights::SAME).unwrap();
    assert_eq!(t.get(same).unwrap().rights, no_resize);
    // the full handle may give it away or keep it
    let kept = t.duplicate(&mut reg, full, Rights::SAME).unwrap();
    assert!(t.get(kept).unwrap().rights.contains(Rights::RESIZE));
    let dropped = t.duplicate(&mut reg, full, no_resize).unwrap();
    assert!(!t.get(dropped).unwrap().rights.contains(Rights::RESIZE));
}
