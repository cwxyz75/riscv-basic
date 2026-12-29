//! NLIM3: every charge and refund of a listener's connections (the record at the SYN, the buffers at the last ACK, the move to the
//! accepting stream, the release), against the account and the pool, with the pool whole at the end of every history.
use proto::net::Pressure;
use proto::netledger::{release, Charge, Ledger, Refused};
use svc::{Accounts, Limits, ROOT};

fn limits(pool_bytes: u64) -> Limits {
    Limits {
        conns: u32::MAX,
        held_bytes: 64 * 1024,
        inflight: 16,
        stream_bytes: pool_bytes,
        file_bytes: u32::MAX,
    }
}

fn client() -> Limits {
    limits(u64::MAX)
}

fn world(pool: u64) -> (Accounts, Pressure) {
    (Accounts::new(limits(pool)).unwrap(), Pressure::new(pool))
}

fn used(a: &Accounts) -> u64 {
    a.stream_usage(ROOT).unwrap()
}

#[test]
fn a_record_is_admitted_whatever_the_pressure_and_buffers_are_not() {
    let mut l = Ledger::new();
    let (mut a, mut p) = world(3_000);
    let acc = a.open(ROOT, client()).unwrap();
    assert!(
        l.admit(&mut a, &mut p, acc, 2_100, false, true),
        "a record, under the pool"
    );
    assert!(p.is_on(), "the pool is over two thirds");
    assert!(
        l.admit(&mut a, &mut p, acc, 100, false, true),
        "a record under pressure"
    );
    assert!(
        !l.admit(&mut a, &mut p, acc, 100, true, true),
        "buffers are not, under pressure"
    );
    assert_eq!(used(&a), 2_200, "and the refusal changed nothing");
    release(&mut a, &mut p, acc, 2_200);
    assert_eq!(used(&a), 0);
    assert!(!p.is_on());
    assert!(
        !l.admit(&mut a, &mut p, acc, 100, true, false),
        "buffers are not, with no room in the heap"
    );
    assert_eq!(used(&a), 0);
    assert!(l.admit(&mut a, &mut p, acc, 100, true, true));
    assert!(
        !l.admit(&mut a, &mut p, acc, 5_000, false, true),
        "nothing beyond the pool"
    );
    assert_eq!(used(&a), 100);
}

#[test]
fn a_connection_is_charged_its_record_then_its_buffers_and_all_goes_back_at_release() {
    let (mut a, mut p) = world(1 << 20);
    let acc = a.open(ROOT, client()).unwrap();
    let mut l = Ledger::new();
    assert!(l.admit(&mut a, &mut p, acc, 300, false, true));
    l.admitted(7, acc, 300);
    assert_eq!(
        l.get(7),
        Some(&Charge {
            account: acc,
            buffers: 0,
            held_over: 300
        })
    );
    assert!(l.admit(&mut a, &mut p, acc, 5_000, true, true));
    l.admitted(7, acc, 5_000);
    assert_eq!(
        l.get(7),
        Some(&Charge {
            account: acc,
            buffers: 5_000,
            held_over: 300
        })
    );
    assert_eq!(used(&a), 5_300);
    assert_eq!(l.released(&mut a, &mut p, 7), Some(acc));
    assert_eq!(used(&a), 0, "the pool is whole");
    assert!(l.is_empty());
    assert_eq!(
        l.released(&mut a, &mut p, 7),
        None,
        "a second release is nothing"
    );
}

#[test]
fn a_connection_that_was_never_accepted_goes_back_whole_from_the_record_alone() {
    let (mut a, mut p) = world(1 << 20);
    let acc = a.open(ROOT, client()).unwrap();
    let mut l = Ledger::new();
    assert!(l.admit(&mut a, &mut p, acc, 300, false, true));
    l.admitted(1, acc, 300);
    l.released(&mut a, &mut p, 1);
    assert_eq!(
        used(&a),
        0,
        "a half-open connection that gave up refunds its record"
    );
}

#[test]
fn accepting_charges_the_caller_and_ends_the_listeners_charge_at_the_match() {
    let (mut a, mut p) = world(1 << 20);
    let (lacc, sacc) = (
        a.open(ROOT, client()).unwrap(),
        a.open(ROOT, client()).unwrap(),
    );
    let mut l = Ledger::new();
    assert!(l.admit(&mut a, &mut p, lacc, 300, false, true));
    l.admitted(5, lacc, 300);
    assert!(l.admit(&mut a, &mut p, lacc, 4_000, true, true));
    l.admitted(5, lacc, 4_000);
    assert_eq!(used(&a), 4_300, "while it queues the listener pays for it");
    let moved = l.accepted(&mut a, &mut p, 5, sacc, 300).unwrap();
    assert_eq!(
        (moved.from, moved.buffers, moved.record),
        (lacc, 4_000, 300)
    );
    assert_eq!(
        l.get(5),
        Some(&Charge {
            account: sacc,
            buffers: 4_000,
            held_over: 0
        })
    );
    assert_eq!(
        used(&a),
        4_300,
        "the listener's record and buffers went back; the caller's stream record and the buffers are charged"
    );
    // the stream closes while the connection drains: its own record is now held over by the connection (the stream's close does not
    // refund it); the release gives the buffers and that record back, and the pool is whole
    l.get_mut(5).unwrap().held_over = 300;
    assert_eq!(l.released(&mut a, &mut p, 5), Some(sacc));
    assert_eq!(used(&a), 0);
}

#[test]
fn an_accept_whose_caller_cannot_be_charged_changes_nothing_and_release_still_refunds() {
    let mut a = Accounts::new(limits(1 << 20)).unwrap();
    let mut p = Pressure::new(1 << 20);
    let lacc = a.open(ROOT, client()).unwrap();
    let small = a.open(ROOT, limits(100)).unwrap();
    let mut l = Ledger::new();
    assert!(l.admit(&mut a, &mut p, lacc, 300, false, true));
    l.admitted(9, lacc, 300);
    assert!(l.admit(&mut a, &mut p, lacc, 4_000, true, true));
    l.admitted(9, lacc, 4_000);
    assert_eq!(
        l.accepted(&mut a, &mut p, 9, small, 300),
        Err(Refused::Quota),
        "the caller's account is too small: its own limit, which the pool's room does not cure"
    );
    assert_eq!(
        l.get(9),
        Some(&Charge {
            account: lacc,
            buffers: 4_000,
            held_over: 300
        }),
        "nothing moved: the connection is still the listener's, at the head of its queue"
    );
    assert_eq!(used(&a), 4_300);
    l.released(&mut a, &mut p, 9);
    assert_eq!(used(&a), 0);
}

/// OD442 (1): the listener's charge ends at the match, so a pool that is full of the queue's own records still has the room for the stream that
/// takes one: the accept loop of a full queue is never kept out.
#[test]
fn a_pool_full_of_queued_connections_still_accepts_one() {
    let (mut a, mut p) = world(900);
    let (lacc, sacc) = (
        a.open(ROOT, client()).unwrap(),
        a.open(ROOT, client()).unwrap(),
    );
    let mut l = Ledger::new();
    for c in 0..3u32 {
        assert!(l.admit(&mut a, &mut p, lacc, 300, false, true));
        l.admitted(c, lacc, 300);
    }
    assert!(!l.admit(&mut a, &mut p, sacc, 300, false, true), "full");
    assert!(l.accepted(&mut a, &mut p, 0, sacc, 300).is_ok());
    assert_eq!(used(&a), 900, "the queue's record became the stream's");
    assert_eq!(l.get(1).unwrap().account, lacc, "the others still queue");
}

/// A caller that has gone after the match (OD442 (5)): the connection is the listener's again, exactly as it was, and the pool is whole.
#[test]
fn an_accept_whose_caller_has_gone_puts_the_connection_back_as_it_was() {
    let (mut a, mut p) = world(1 << 20);
    let (lacc, sacc) = (
        a.open(ROOT, client()).unwrap(),
        a.open(ROOT, client()).unwrap(),
    );
    let mut l = Ledger::new();
    assert!(l.admit(&mut a, &mut p, lacc, 300, false, true));
    l.admitted(2, lacc, 300);
    assert!(l.admit(&mut a, &mut p, lacc, 2_000, true, true));
    l.admitted(2, lacc, 2_000);
    let before = Charge {
        account: lacc,
        buffers: 2_000,
        held_over: 300,
    };
    let moved = l.accepted(&mut a, &mut p, 2, sacc, 300).unwrap();
    // (netd closes the stream, which gives back its record, and then puts the connection back)
    release(&mut a, &mut p, sacc, 300);
    l.unaccepted(&mut a, &mut p, 2, moved);
    assert_eq!(l.get(2), Some(&before));
    assert_eq!(used(&a), 2_300);
    l.released(&mut a, &mut p, 2);
    assert_eq!(used(&a), 0);
}

#[test]
fn random_histories_leave_the_pool_whole() {
    let mut rng = 0x2545_F491_4F6C_DD1Du64;
    let mut next = || {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        rng
    };
    for _ in 0..200 {
        let (mut a, mut p) = world(20_000);
        let acc = a.open(ROOT, client()).unwrap();
        let stream = a.open(ROOT, client()).unwrap();
        let mut l = Ledger::new();
        let mut alive: Vec<u32> = vec![];
        let mut stream_records = 0u64;
        for step in 0..60u32 {
            match next() % 4 {
                0 => {
                    if l.admit(&mut a, &mut p, acc, 300, false, true) {
                        l.admitted(step, acc, 300);
                        alive.push(step);
                    }
                }
                1 => {
                    if let Some(&c) = alive.last() {
                        if l.get(c).is_some_and(|x| x.buffers == 0)
                            && l.admit(&mut a, &mut p, acc, 1_000, true, next() % 5 != 0)
                        {
                            l.admitted(c, acc, 1_000);
                        }
                    }
                }
                2 => {
                    if let Some(c) = alive.pop() {
                        match next() % 3 {
                            0 => {
                                if l.accepted(&mut a, &mut p, c, stream, 300).is_ok() {
                                    stream_records += 300;
                                }
                            }
                            1 => {
                                // (the caller went after the match: everything goes back)
                                if let Ok(m) = l.accepted(&mut a, &mut p, c, stream, 300) {
                                    release(&mut a, &mut p, stream, 300);
                                    l.unaccepted(&mut a, &mut p, c, m);
                                }
                            }
                            _ => {}
                        }
                        l.released(&mut a, &mut p, c);
                    }
                }
                _ => {
                    if stream_records > 0 {
                        release(&mut a, &mut p, stream, 300);
                        stream_records -= 300;
                    }
                }
            }
            let held: u64 = alive
                .iter()
                .filter_map(|&c| l.get(c))
                .map(|c| c.buffers + c.held_over)
                .sum();
            assert_eq!(
                used(&a),
                held + stream_records,
                "the pool is what is held, exactly"
            );
        }
        while let Some(c) = alive.pop() {
            l.released(&mut a, &mut p, c);
        }
        release(&mut a, &mut p, stream, stream_records);
        assert_eq!(used(&a), 0);
    }
}

/// A caller whose charge the pool cannot take says `Pool` (`ENOBUFS`), and one whose own account is full says `Quota`.
#[test]
fn an_accept_refused_for_the_pool_says_pool() {
    let (mut a, mut p) = world(1_000);
    let lacc = a.open(ROOT, client()).unwrap();
    let sacc = a.open(ROOT, client()).unwrap();
    let mut l = Ledger::new();
    assert!(l.admit(&mut a, &mut p, lacc, 300, false, true));
    l.admitted(3, lacc, 300);
    // (another account holds most of what is left)
    assert!(l.admit(&mut a, &mut p, sacc, 600, false, true));
    assert_eq!(
        l.accepted(&mut a, &mut p, 3, sacc, 900),
        Err(Refused::Pool),
        "the pool has 700 once the listener's record is back, and the stream wants 900"
    );
    assert_eq!(used(&a), 900, "nothing changed");
}
