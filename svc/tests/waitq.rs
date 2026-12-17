//! The queue of requests that wait for a back end (`devd`'s random reads): charged to the account as held bytes, credited exactly once.
use svc::waitq::{entry_bytes, WaitQueue};
use svc::{Accounts, Always, Budget, Limits, Refuse, ROOT};

#[test]
fn a_leaked_charge_would_show_as_held_bytes_and_none_does() {
    let mut acc = Accounts::new(Limits::NONE);
    let per = entry_bytes::<[u8; 40]>() + 64;
    // a client whose account holds exactly 72 waiting entries
    let a = acc
        .open(
            &mut Always,
            ROOT,
            Limits {
                held_bytes: 72 * per,
                ..Limits::NONE
            },
        )
        .unwrap();
    let mut q: WaitQueue<[u8; 40]> = WaitQueue::new();
    for round in 0..3 {
        for _ in 0..72 {
            q.enqueue(&mut acc, &mut Always, a, 64, [0; 40]).unwrap();
        }
        // one more is QUOTA, hands the item back, and changes nothing
        let held = acc.usage(a).unwrap().1;
        assert_eq!(held, 72 * per, "round {round}");
        let Err((item, e)) = q.enqueue(&mut acc, &mut Always, a, 64, [7; 40]) else {
            panic!("a 73rd entry fits");
        };
        assert_eq!((item, e), ([7; 40], Refuse::Quota));
        assert_eq!(acc.usage(a).unwrap().1, held);
        assert_eq!(q.len(), 72);
        // some answered, some dropped (their clients are gone): every pop is credited once by the one who takes it
        while let Some(e) = q.pop() {
            acc.release_held(e.account, e.bytes);
        }
        assert_eq!(acc.usage(a).unwrap().1, 0, "round {round}: back to nothing");
        assert!(q.is_empty());
    }
}

#[test]
fn a_heap_that_cannot_grow_refuses_and_charges_nothing() {
    let mut acc = Accounts::new(Limits::NONE);
    let mut q: WaitQueue<u64> = WaitQueue::new();
    let before = acc.usage(ROOT).unwrap();
    let r = q.enqueue(&mut acc, &mut Budget::new(0), ROOT, 100, 5);
    assert!(matches!(r, Err((5, Refuse::NoMemory))));
    assert_eq!(acc.usage(ROOT).unwrap(), before);
    assert!(q.is_empty());
    // with room it goes in
    q.enqueue(&mut acc, &mut Budget::new(1 << 20), ROOT, 100, 5)
        .unwrap();
    assert_eq!(
        acc.usage(ROOT).unwrap().1,
        before.1 + entry_bytes::<u64>() + 100
    );
}
