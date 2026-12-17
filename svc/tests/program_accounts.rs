//! The account of a program (T293, OD186, R-SPEC section 3): the default limits stop one program inside its own account, a program
//! that starts others mints sub-accounts that are charged to its own, and everything comes back when the connections go.
use svc::{Accounts, Always, Budget, Limits, Refuse, ACCOUNT_BYTES, MAX_ACCOUNT_DEPTH, ROOT};

/// What a profile's quota might give a program: sixteen connections, 64 KiB held and sixteen requests (the figures the account used to
/// default to; the default is none of its own now, `Limits::NONE`).
const DEFAULT_LIMITS: Limits = Limits {
    conns: 16,
    held_bytes: 64 * 1024,
    inflight: 16,
    stream_bytes: u64::MAX,
    file_bytes: u32::MAX,
};

const POOL: Limits = Limits {
    conns: 200,
    held_bytes: 2 * 1024 * 1024,
    inflight: 16,
    stream_bytes: u64::MAX,
    file_bytes: u32::MAX,
};

#[test]
fn a_program_stops_at_its_own_account_and_the_pool_is_left_to_the_rest() {
    let mut a = Accounts::new(POOL);
    let first = a.open(&mut Always, ROOT, DEFAULT_LIMITS).unwrap();
    let second = a.open(&mut Always, ROOT, DEFAULT_LIMITS).unwrap();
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
    let prog = a.open(&mut Always, ROOT, DEFAULT_LIMITS).unwrap();
    // a child may not be looser than its parent
    let loose = Limits {
        conns: DEFAULT_LIMITS.conns + 1,
        ..DEFAULT_LIMITS
    };
    assert_eq!(a.open(&mut Always, prog, loose), Err(Refuse::Invalid));
    let child = a
        .open(
            &mut Always,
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
        &mut Always,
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
    let prog = a.open(&mut Always, ROOT, DEFAULT_LIMITS).unwrap();
    let child = a.open(&mut Always, prog, DEFAULT_LIMITS).unwrap();
    for _ in 0..3 {
        a.charge_conn(child).unwrap();
    }
    a.charge_held(child, 1000).unwrap();
    a.charge_conn(prog).unwrap();
    // (the records of `prog` and `child` are held bytes of the chain above them)
    let rec = ACCOUNT_BYTES;
    assert_eq!(a.usage(ROOT).unwrap(), (4, 1000 + 2 * rec, 0));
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
        (0, 2 * rec, 0),
        "the pool has it all back but the two records"
    );
    // child first, then the program: each is idle, and the slots are reused
    assert_eq!(a.close(child), Ok(()));
    assert_eq!(a.close(prog), Ok(()));
    assert_eq!(a.count(), 1);
    assert_eq!(a.usage(ROOT).unwrap(), (0, 0, 0), "and the records");
    let again = a.open(&mut Always, ROOT, DEFAULT_LIMITS).unwrap();
    assert_eq!(a.usage(again).unwrap(), (0, 0, 0));
}

/// OD197: an account's file bytes follow the same rule as its other limits: a child may not exceed its parent's, none of its own is
/// allowed under any parent (the accounts above hold it), and the room of a child under such an account is the nearest limit above.
#[test]
fn file_bytes_may_not_exceed_the_parents_and_none_of_its_own_is_allowed() {
    let mut a = Accounts::new(POOL);
    let prog = a
        .open(
            &mut Always,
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
    assert_eq!(a.open(&mut Always, prog, over), Err(Refuse::Invalid));
    let ok = a
        .open(
            &mut Always,
            prog,
            Limits {
                file_bytes: 1000,
                ..DEFAULT_LIMITS
            },
        )
        .unwrap();
    assert_eq!(a.file_room(ok), 1000);
    // none of its own: allowed, and held by the accounts above
    let none = a.open(&mut Always, prog, DEFAULT_LIMITS).unwrap();
    assert_eq!(a.file_room(none), 1000);
    // a child of an account with none of its own is held by the nearest limit above
    assert_eq!(
        a.open(
            &mut Always,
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
            &mut Always,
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
    let prog = a.open(&mut Always, ROOT, DEFAULT_LIMITS).unwrap();
    let child = a
        .open(
            &mut Always,
            prog,
            Limits {
                conns: 2,
                ..DEFAULT_LIMITS
            },
        )
        .unwrap();
    let other = a.open(&mut Always, ROOT, DEFAULT_LIMITS).unwrap();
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

// ---- QDEF2: accounts without counts (R-SPEC section 3, OD409, OD414) ----

/// A root with no limit of its own in any field: only the heap and the depth bound what a client can make it keep.
fn unlimited() -> Accounts {
    Accounts::new(Limits::NONE)
}

#[test]
fn ten_thousand_accounts_open_under_an_unlimited_root() {
    let mut a = unlimited();
    for i in 0..10_000 {
        a.open(&mut Always, ROOT, Limits::NONE)
            .unwrap_or_else(|e| panic!("open {i}: {e:?}"));
    }
    assert_eq!(a.count(), 10_001);
}

#[test]
fn a_none_account_nests_under_a_tight_parent_and_the_parent_binds() {
    let mut a = unlimited();
    let tight = a
        .open(
            &mut Always,
            ROOT,
            Limits {
                conns: 4,
                ..Limits::NONE
            },
        )
        .unwrap();
    // (T297: a launcher's NONE account under a forwarded tight one nests; it is no longer `Invalid`)
    let child = a.open(&mut Always, tight, Limits::NONE).unwrap();
    for _ in 0..4 {
        a.charge_conn(child).unwrap();
    }
    assert_eq!(a.charge_conn(child), Err(Refuse::Quota), "the parent binds");
    assert_eq!(a.usage(tight).unwrap().0, 4);
}

#[test]
fn a_finite_child_above_its_parent_is_invalid() {
    let mut a = unlimited();
    let tight = a
        .open(
            &mut Always,
            ROOT,
            Limits {
                conns: 4,
                held_bytes: 1 << 20,
                ..Limits::NONE
            },
        )
        .unwrap();
    let none = a.open(&mut Always, tight, Limits::NONE).unwrap();
    for under in [tight, none] {
        for bad in [
            Limits {
                conns: 5,
                ..Limits::NONE
            },
            Limits {
                held_bytes: (1 << 20) + 1,
                ..Limits::NONE
            },
        ] {
            assert_eq!(a.open(&mut Always, under, bad), Err(Refuse::Invalid));
        }
    }
    // (a field that equals the least above it is stored as none of its own: it could never bind)
    let same = a
        .open(
            &mut Always,
            none,
            Limits {
                conns: 4,
                ..Limits::NONE
            },
        )
        .unwrap();
    assert_eq!(a.limits(same), Ok(Limits::NONE));
}

#[test]
fn stream_bytes_are_a_64_bit_count() {
    assert_eq!(Limits::NONE.stream_bytes, u64::MAX);
    let mut a = Accounts::new(Limits {
        stream_bytes: 6 << 30,
        ..Limits::NONE
    });
    let c = a.open(&mut Always, ROOT, Limits::NONE).unwrap();
    a.charge_stream(c, 5 << 30).unwrap();
    assert_eq!(a.stream_left(c), 1 << 30);
    a.charge_stream(c, 1 << 30).unwrap();
    assert_eq!(a.charge_stream(c, 1), Err(Refuse::Quota));
    assert_eq!(a.stream_usage(c), Ok(6 << 30));
    assert_eq!(a.stream_usage(ROOT), Ok(6 << 30));
    assert_eq!(a.stream_left(c), 0);
    a.release_stream(c, 6 << 30);
    assert_eq!(a.stream_usage(ROOT), Ok(0));
    // none anywhere: no room is counted
    let free = unlimited();
    assert_eq!(free.stream_left(ROOT), u64::MAX);
}

#[test]
fn a_chain_of_accounts_costs_its_root_held_bytes() {
    let mut a = Accounts::new(Limits {
        held_bytes: 8192,
        ..Limits::NONE
    });
    let fits = 8192 / ACCOUNT_BYTES;
    for _ in 0..fits {
        a.open(&mut Always, ROOT, Limits::NONE).unwrap();
    }
    let before = (a.usage(ROOT).unwrap(), a.count());
    assert_eq!(
        a.open(&mut Always, ROOT, Limits::NONE),
        Err(Refuse::Quota),
        "the {}th",
        fits + 1
    );
    assert_eq!(
        (a.usage(ROOT).unwrap(), a.count()),
        before,
        "changes nothing"
    );
    assert_eq!(a.usage(ROOT).unwrap().1, fits * ACCOUNT_BYTES);
}

#[test]
fn accounts_nest_sixteen_deep_and_no_deeper() {
    assert_eq!(MAX_ACCOUNT_DEPTH, 16);
    let mut a = unlimited();
    let mut at = ROOT;
    for _ in 0..15 {
        at = a.open(&mut Always, at, Limits::NONE).unwrap();
    }
    assert_eq!(a.depth(at), Ok(16));
    let before = (a.usage(at).unwrap(), a.usage(ROOT).unwrap(), a.count());
    assert_eq!(a.open(&mut Always, at, Limits::NONE), Err(Refuse::Quota));
    assert_eq!(
        (a.usage(at).unwrap(), a.usage(ROOT).unwrap(), a.count()),
        before
    );
}

#[test]
fn the_charge_walk_visits_only_limiting_ancestors() {
    // fourteen accounts with no limit of their own between the root and the deepest
    let mut a = unlimited();
    let mut at = ROOT;
    for _ in 0..15 {
        at = a.open(&mut Always, at, Limits::NONE).unwrap();
    }
    let s0 = a.steps();
    a.charge_inflight(at).unwrap();
    // (the check and the charge each walk: the account itself and the root, two accounts)
    assert_eq!(a.steps() - s0, 2 * 2);
    a.release_inflight(at);
    // the same chain with every level finite (each below the one above): the walk is the whole chain
    let mut a = Accounts::new(Limits {
        inflight: 1000,
        ..Limits::NONE
    });
    let mut at = ROOT;
    for i in 0..15 {
        at = a
            .open(
                &mut Always,
                at,
                Limits {
                    inflight: 900 - i,
                    ..Limits::NONE
                },
            )
            .unwrap();
    }
    let s0 = a.steps();
    a.charge_inflight(at).unwrap();
    assert_eq!(a.steps() - s0, 2 * 16);
    // and a long run of calls costs the same each time: no chain grows with them
    let s1 = a.steps();
    a.charge_inflight(at).unwrap();
    assert_eq!(a.steps() - s1, 2 * 16);
}

#[test]
fn a_none_account_counts_only_its_own_usage() {
    let mut a = unlimited();
    let parent = a
        .open(
            &mut Always,
            ROOT,
            Limits {
                conns: 4,
                ..Limits::NONE
            },
        )
        .unwrap();
    let child = a.open(&mut Always, parent, Limits::NONE).unwrap();
    let grand = a.open(&mut Always, child, Limits::NONE).unwrap();
    a.charge_conn(grand).unwrap();
    a.charge_conn(grand).unwrap();
    assert_eq!(a.usage(parent).unwrap().0, 2);
    assert_eq!(a.usage(child).unwrap().0, 0);
    assert_eq!(a.usage(grand).unwrap().0, 2);
    assert_eq!(
        a.close(child),
        Err(Refuse::Invalid),
        "a grandchild is below"
    );
    a.release_conn(grand);
    a.release_conn(grand);
    assert_eq!(a.close(grand), Ok(()));
    assert_eq!(a.close(child), Ok(()));
    assert_eq!(a.usage(parent).unwrap(), (0, 0, 0));
}

#[test]
fn count_is_kept_not_counted() {
    let mut a = unlimited();
    let ids: Vec<_> = (0..10_000)
        .map(|_| a.open(&mut Always, ROOT, Limits::NONE).unwrap())
        .collect();
    for id in ids.iter().take(5_000) {
        a.close(*id).unwrap();
    }
    let s = a.steps();
    assert_eq!(a.count(), 5_001);
    assert_eq!(a.count(), 5_001);
    assert_eq!(a.steps(), s, "count() walks nothing");
    // (the closed records are reused: no more than the 10,000 ever stand)
    for _ in 0..5_000 {
        a.open(&mut Always, ROOT, Limits::NONE).unwrap();
    }
    assert_eq!(a.count(), 10_001);
}

#[test]
fn a_refused_admission_changes_nothing() {
    let mut a = unlimited();
    let before = (a.usage(ROOT).unwrap(), a.count());
    let mut none = Budget::new(0);
    assert_eq!(a.open(&mut none, ROOT, Limits::NONE), Err(Refuse::NoMemory));
    assert_eq!((a.usage(ROOT).unwrap(), a.count()), before);
    let mut some = Budget::new(1 << 20);
    a.open(&mut some, ROOT, Limits::NONE).unwrap();
    assert!(some.left() < 1 << 20, "the heap was asked");
    let _ = Always;
}

/// A finite stream limit equal to the room above it is no limit of its own (normalised to none): the account then counts only what is charged to
/// it directly, and a charge to an account below it passes it by. (A limit above the room is `Invalid`: another test.)
#[test]
fn a_stream_limit_equal_to_the_room_above_is_none_of_its_own() {
    let mut acc = Accounts::new(Limits::NONE);
    let p = acc
        .open(
            &mut svc::Always,
            ROOT,
            Limits {
                stream_bytes: 100,
                ..Limits::NONE
            },
        )
        .unwrap();
    let c = acc
        .open(
            &mut svc::Always,
            p,
            Limits {
                stream_bytes: 100,
                ..Limits::NONE
            },
        )
        .unwrap();
    let g = acc
        .open(
            &mut svc::Always,
            c,
            Limits {
                stream_bytes: 50,
                ..Limits::NONE
            },
        )
        .unwrap();
    acc.charge_stream(g, 50).unwrap();
    assert_eq!(acc.stream_usage(g), Ok(50));
    assert_eq!(
        acc.stream_usage(p),
        Ok(50),
        "the parent that limits counts it"
    );
    assert_eq!(
        acc.stream_usage(c),
        Ok(0),
        "the middle one is none of its own: it counts only its own charges"
    );
}
