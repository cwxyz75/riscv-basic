//! The account of a program (T293, OD186, R-SPEC section 3): the default limits stop one program inside its own account, a program
//! that starts others mints sub-accounts that are charged to its own, and everything comes back when the connections go.
use svc::{Accounts, Limits, Refuse, DEFAULT_LIMITS, ROOT};

const POOL: Limits = Limits {
    conns: 200,
    held_bytes: 2 * 1024 * 1024,
    inflight: 16,
    stream_bytes: 0,
    file_bytes: u32::MAX,
};

#[test]
fn a_program_stops_at_its_own_account_and_the_pool_is_left_to_the_rest() {
    let mut a = Accounts::new(POOL);
    let first = a.open(ROOT, DEFAULT_LIMITS).unwrap();
    let second = a.open(ROOT, DEFAULT_LIMITS).unwrap();
    for _ in 0..DEFAULT_LIMITS.conns {
        a.charge_conn(first).unwrap();
    }
    assert_eq!(a.charge_conn(first), Err(Refuse::Quota));
    assert!(!a.would_admit_conn(first));
    // the second program and the root are untouched; the root is charged for the first program's sixteen
    assert!(a.would_admit_conn(second));
    assert!(a.charge_conn(second).is_ok());
    assert_eq!(a.usage(ROOT).unwrap().0, DEFAULT_LIMITS.conns + 1);
}

#[test]
fn a_sub_account_is_charged_to_its_parent_and_cannot_exceed_it() {
    let mut a = Accounts::new(POOL);
    let prog = a.open(ROOT, DEFAULT_LIMITS).unwrap();
    // a child may not be looser than its parent
    let loose = Limits {
        conns: DEFAULT_LIMITS.conns + 1,
        ..DEFAULT_LIMITS
    };
    assert_eq!(a.open(prog, loose), Err(Refuse::Invalid));
    let child = a
        .open(
            prog,
            Limits {
                conns: 4,
                ..DEFAULT_LIMITS
            },
        )
        .unwrap();
    for _ in 0..4 {
        a.charge_conn(child).unwrap();
    }
    assert_eq!(a.charge_conn(child), Err(Refuse::Quota));
    assert_eq!(
        a.usage(prog).unwrap().0,
        4,
        "the child's four are the parent's"
    );
    // the parent's own room is what is left of its sixteen
    for _ in 0..DEFAULT_LIMITS.conns - 4 {
        a.charge_conn(prog).unwrap();
    }
    assert_eq!(a.charge_conn(prog), Err(Refuse::Quota));
    // and a parent that is full refuses its child's next connection too, though the child has room
    let roomy = a.open(
        prog,
        Limits {
            conns: 1,
            ..DEFAULT_LIMITS
        },
    );
    assert!(roomy.is_ok());
    assert_eq!(a.charge_conn(roomy.unwrap()), Err(Refuse::Quota));
}

#[test]
fn everything_comes_back_when_the_program_ends() {
    let mut a = Accounts::new(POOL);
    let prog = a.open(ROOT, DEFAULT_LIMITS).unwrap();
    let child = a.open(prog, DEFAULT_LIMITS).unwrap();
    for _ in 0..3 {
        a.charge_conn(child).unwrap();
    }
    a.charge_held(child, 1000).unwrap();
    a.charge_conn(prog).unwrap();
    assert_eq!(a.usage(ROOT).unwrap(), (4, 1000, 0));
    // an account with connections or children cannot go
    assert_eq!(a.close(prog), Err(Refuse::Invalid));
    assert_eq!(a.close(child), Err(Refuse::Invalid));
    for _ in 0..3 {
        a.release_conn(child);
    }
    a.release_held(child, 1000);
    a.release_conn(prog);
    assert_eq!(
        a.usage(ROOT).unwrap(),
        (0, 0, 0),
        "the pool has it all back"
    );
    // child first, then the program: each is idle, and the slots are reused
    assert_eq!(a.close(child), Ok(()));
    assert_eq!(a.close(prog), Ok(()));
    assert_eq!(a.count(), 1);
    let again = a.open(ROOT, DEFAULT_LIMITS).unwrap();
    assert_eq!(a.usage(again).unwrap(), (0, 0, 0));
}

/// OD197: an account's file bytes follow the same rule as its other limits: a child may not exceed its parent's, none of its own is
/// allowed under any parent (the accounts above hold it), and the room of a child under such an account is the nearest limit above.
#[test]
fn file_bytes_may_not_exceed_the_parents_and_none_of_its_own_is_allowed() {
    let mut a = Accounts::new(POOL);
    let prog = a
        .open(
            ROOT,
            Limits {
                file_bytes: 1000,
                ..DEFAULT_LIMITS
            },
        )
        .unwrap();
    let over = Limits {
        file_bytes: 1001,
        ..DEFAULT_LIMITS
    };
    assert_eq!(a.open(prog, over), Err(Refuse::Invalid));
    let ok = a
        .open(
            prog,
            Limits {
                file_bytes: 1000,
                ..DEFAULT_LIMITS
            },
        )
        .unwrap();
    assert_eq!(a.file_room(ok), 1000);
    // none of its own: allowed, and held by the accounts above
    let none = a.open(prog, DEFAULT_LIMITS).unwrap();
    assert_eq!(a.file_room(none), 1000);
    // a child of an account with none of its own is held by the nearest limit above
    assert_eq!(
        a.open(
            none,
            Limits {
                file_bytes: 1001,
                ..DEFAULT_LIMITS
            }
        ),
        Err(Refuse::Invalid)
    );
    assert!(a
        .open(
            none,
            Limits {
                file_bytes: 400,
                ..DEFAULT_LIMITS
            }
        )
        .is_ok());
}

#[test]
fn file_bytes_on_the_wire_zero_is_none_and_nothing_larger_than_an_account_holds() {
    assert_eq!(Limits::file_bytes_from_wire(0), Some(u32::MAX));
    assert_eq!(Limits::file_bytes_from_wire(4096), Some(4096));
    assert_eq!(Limits::file_bytes_from_wire(u64::from(u32::MAX)), None);
    assert_eq!(Limits::file_bytes_from_wire(1 << 40), None);
    assert_eq!(DEFAULT_LIMITS.file_bytes_wire(), 0);
    let l = Limits {
        file_bytes: 4096,
        ..DEFAULT_LIMITS
    };
    assert_eq!(l.file_bytes_wire(), 4096);
}

/// A server reaps closed connections only where they stand in the way: under the highest full account of the chain.
#[test]
fn the_highest_full_account_is_the_one_in_the_way() {
    let mut a = Accounts::new(POOL);
    let prog = a.open(ROOT, DEFAULT_LIMITS).unwrap();
    let child = a
        .open(
            prog,
            Limits {
                conns: 2,
                ..DEFAULT_LIMITS
            },
        )
        .unwrap();
    let other = a.open(ROOT, DEFAULT_LIMITS).unwrap();
    assert_eq!(a.full_for_conn(child), None);
    a.charge_conn(child).unwrap();
    a.charge_conn(child).unwrap();
    assert_eq!(a.full_for_conn(child), Some(child));
    assert_eq!(a.full_for_conn(prog), None);
    for _ in 0..DEFAULT_LIMITS.conns - 2 {
        a.charge_conn(prog).unwrap();
    }
    assert_eq!(a.full_for_conn(child), Some(prog));
    assert!(a.is_within(child, prog) && a.is_within(prog, prog) && a.is_within(child, ROOT));
    assert!(!a.is_within(prog, child) && !a.is_within(other, prog));
}
