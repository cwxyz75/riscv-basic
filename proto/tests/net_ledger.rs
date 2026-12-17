//! NLIM3: every charge and refund of a listener's connections (the record at the SYN, the buffers at the last ACK, the move to the
//! accepting stream, the release), against the account and the pool, with the pool whole at the end of every history.
use proto::net::Pressure;
use proto::netledger::{admit, release, Charge, Ledger, Starved};
use svc::{Accounts, Always, Limits, ROOT};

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
    (Accounts::new(limits(pool)), Pressure::new(pool))
}

fn used(a: &Accounts) -> u64 {
    a.stream_usage(ROOT).unwrap()
}

#[test]
fn a_record_is_admitted_whatever_the_pressure_and_buffers_are_not() {
    let (mut a, mut p) = world(3_000);
    let acc = a.open(&mut Always, ROOT, client()).unwrap();
    assert!(
        admit(&mut a, &mut p, acc, 2_100, false, true),
        "a record, under the pool"
    );
    assert!(p.is_on(), "the pool is over two thirds");
    assert!(
        admit(&mut a, &mut p, acc, 100, false, true),
        "a record under pressure"
    );
    assert!(
        !admit(&mut a, &mut p, acc, 100, true, true),
        "buffers are not, under pressure"
    );
    assert_eq!(used(&a), 2_200, "and the refusal changed nothing");
    release(&mut a, &mut p, acc, 2_200);
    assert_eq!(used(&a), 0);
    assert!(!p.is_on());
    assert!(
        !admit(&mut a, &mut p, acc, 100, true, false),
        "buffers are not, with no room in the heap"
    );
    assert_eq!(used(&a), 0);
    assert!(admit(&mut a, &mut p, acc, 100, true, true));
    assert!(
        !admit(&mut a, &mut p, acc, 5_000, false, true),
        "nothing beyond the pool"
    );
    assert_eq!(used(&a), 100);
}

#[test]
fn a_connection_is_charged_its_record_then_its_buffers_and_all_goes_back_at_release() {
    let (mut a, mut p) = world(1 << 20);
    let acc = a.open(&mut Always, ROOT, client()).unwrap();
    let mut l = Ledger::new();
    assert!(admit(&mut a, &mut p, acc, 300, false, true));
    l.admitted(7, acc, 300);
    assert_eq!(
        l.get(7),
        Some(&Charge {
            account: acc,
            buffers: 0,
            held_over: 300
        })
    );
    assert!(admit(&mut a, &mut p, acc, 5_000, true, true));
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
    let acc = a.open(&mut Always, ROOT, client()).unwrap();
    let mut l = Ledger::new();
    assert!(admit(&mut a, &mut p, acc, 300, false, true));
    l.admitted(1, acc, 300);
    l.released(&mut a, &mut p, 1);
    assert_eq!(
        used(&a),
        0,
        "a half-open connection that gave up refunds its record"
    );
}

#[test]
fn accepting_refunds_the_record_and_moves_the_buffers_to_the_stream() {
    let (mut a, mut p) = world(1 << 20);
    let (lacc, sacc) = (
        a.open(&mut Always, ROOT, client()).unwrap(),
        a.open(&mut Always, ROOT, client()).unwrap(),
    );
    let mut l = Ledger::new();
    // the stream paid its own record when its accept was posted
    assert!(admit(&mut a, &mut p, sacc, 300, false, true));
    assert!(admit(&mut a, &mut p, lacc, 300, false, true));
    l.admitted(5, lacc, 300);
    assert!(admit(&mut a, &mut p, lacc, 4_000, true, true));
    l.admitted(5, lacc, 4_000);
    assert_eq!(used(&a), 4_600);
    assert!(l.accepted(&mut a, &mut p, 5, sacc, false).is_ok());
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
        "the listener's record went back; the stream's own and the buffers stay"
    );
    // the stream closes while the connection drains: its own record is now held over by the connection (the stream's close does not
    // refund it); the release gives the buffers and that record back, and the pool is whole
    l.get_mut(5).unwrap().held_over = 300;
    assert_eq!(l.released(&mut a, &mut p, 5), Some(sacc));
    assert_eq!(used(&a), 0);
}

#[test]
fn an_accept_whose_stream_account_cannot_take_the_buffers_changes_nothing_and_release_still_refunds(
) {
    let mut a = Accounts::new(limits(1 << 20));
    let mut p = Pressure::new(1 << 20);
    let lacc = a.open(&mut Always, ROOT, client()).unwrap();
    let small = a.open(&mut Always, ROOT, limits(100)).unwrap();
    let mut l = Ledger::new();
    assert!(admit(&mut a, &mut p, lacc, 300, false, true));
    l.admitted(9, lacc, 300);
    assert!(admit(&mut a, &mut p, lacc, 4_000, true, true));
    l.admitted(9, lacc, 4_000);
    assert_eq!(
        l.accepted(&mut a, &mut p, 9, small, false),
        Err(proto::netledger::Refused::Quota),
        "the stream's account is too small: its own limit, which the pool's room does not cure"
    );
    assert_eq!(
        l.get(9),
        Some(&Charge {
            account: lacc,
            buffers: 4_000,
            held_over: 300
        }),
        "nothing moved"
    );
    assert_eq!(used(&a), 4_300);
    l.released(&mut a, &mut p, 9);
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
        let acc = a.open(&mut Always, ROOT, client()).unwrap();
        let stream = a.open(&mut Always, ROOT, client()).unwrap();
        let mut l = Ledger::new();
        let mut alive: Vec<u32> = vec![];
        let mut stream_records = 0u64;
        for step in 0..60u32 {
            match next() % 4 {
                0 => {
                    if admit(&mut a, &mut p, acc, 300, false, true) {
                        l.admitted(step, acc, 300);
                        alive.push(step);
                    }
                }
                1 => {
                    if let Some(&c) = alive.last() {
                        if l.get(c).is_some_and(|x| x.buffers == 0)
                            && admit(&mut a, &mut p, acc, 1_000, true, next() % 5 != 0)
                        {
                            l.admitted(c, acc, 1_000);
                        }
                    }
                }
                2 => {
                    if let Some(c) = alive.pop() {
                        if next() % 2 == 0 && admit(&mut a, &mut p, stream, 300, false, true) {
                            stream_records += 300;
                            assert!(l.accepted(&mut a, &mut p, c, stream, false).is_ok());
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

#[test]
fn a_refused_post_is_told_once_when_memory_is_back_and_not_before() {
    let mut s = Starved::new();
    assert!(!s.ready(1 << 20, 300, true), "nobody is waiting");
    assert!(s.reserve() && s.reserve(), "two listeners keep their room");
    s.push(7);
    s.push(3);
    assert_eq!(s.len(), 2);
    assert!(
        !s.ready(299, 300, true),
        "the pool has no room for the record"
    );
    assert!(
        !s.ready(1 << 20, 300, false),
        "the heap, asked now, has no room"
    );
    assert!(s.ready(300, 300, true));
    assert_eq!(s.pop(), Some(7), "oldest first");
    assert_eq!(s.pop(), Some(3));
    assert!(s.is_empty());
    assert!(
        !s.ready(1 << 20, 300, true),
        "told once: nothing more to say"
    );
    assert_eq!(s.pop(), None);
    s.release();
    s.release();
}

/// `push` allocates nothing: with the room kept by `reserve` it never grows the queue, however often listeners are refused and told.
#[test]
fn recording_a_refusal_allocates_nothing() {
    let mut s = Starved::new();
    for _ in 0..4 {
        assert!(s.reserve());
    }
    let cap = s.capacity();
    for round in 0..50u64 {
        for k in 0..4 {
            s.push(round * 4 + k);
        }
        while s.pop().is_some() {}
    }
    assert_eq!(s.capacity(), cap, "the queue never grew");
}

#[test]
fn a_prepaid_accept_keeps_the_connections_record_as_the_streams_own() {
    // the pool holds exactly the listener's queued record: the stream could not be charged its own at the post
    let (mut a, mut p) = world(300);
    let (lacc, sacc) = (
        a.open(&mut Always, ROOT, client()).unwrap(),
        a.open(&mut Always, ROOT, client()).unwrap(),
    );
    let mut l = Ledger::new();
    assert!(admit(&mut a, &mut p, lacc, 300, false, true));
    l.admitted(4, lacc, 300);
    assert!(
        !admit(&mut a, &mut p, sacc, 300, false, true),
        "the post could not be charged: the pool is full of the queue's records"
    );
    assert!(l.accepted(&mut a, &mut p, 4, sacc, true).is_ok());
    assert_eq!(used(&a), 300, "nothing refunded and nothing more charged");
    assert_eq!(
        l.get(4),
        Some(&Charge {
            account: sacc,
            buffers: 0,
            held_over: 300
        })
    );
    // the stream's channel closing while the connection lives on holds the record over, as ever; release gives it back
    assert_eq!(l.released(&mut a, &mut p, 4), Some(sacc));
    assert_eq!(used(&a), 0);
}

/// The ROOM flow as far as the host reaches it (netd's `listener_request`, `wake_starved` and `refund`, over the ledger's own pieces): a
/// pool full of records refuses a post, the listener's key is starved and not told while the pool is full, one record's release makes the
/// room and tells it exactly once, and the post then succeeds.
#[test]
fn a_full_pool_refuses_a_post_and_tells_the_listener_once_when_room_returns() {
    const CONN: u64 = 300;
    let (mut a, mut p) = world(3 * CONN);
    let acc = a.open(&mut Always, ROOT, client()).unwrap();
    let mut starved = Starved::new();
    let mut l = Ledger::new();
    for c in 0..3u32 {
        assert!(admit(&mut a, &mut p, acc, CONN, false, true));
        l.admitted(c, acc, CONN);
    }
    // a post: charged a stream's record, refused (NO_BUFFERS), the listener starved
    let left = |a: &Accounts| a.stream_left(ROOT);
    assert!(!admit(&mut a, &mut p, acc, CONN, false, true));
    assert!(starved.reserve());
    starved.push(11);
    assert!(
        !starved.ready(left(&a), CONN, true),
        "nothing is told while the pool is full"
    );
    // a connection of that listener is released: the room is back, and the listener is told once
    l.released(&mut a, &mut p, 1);
    assert!(starved.ready(left(&a), CONN, true));
    assert_eq!(starved.pop(), Some(11));
    assert!(!starved.ready(left(&a), CONN, true), "told once");
    // the client posts again and is admitted; the heap's room is asked at the time, not remembered from a refusal
    assert!(admit(&mut a, &mut p, acc, CONN, false, true));
    assert!(!admit(&mut a, &mut p, acc, CONN, false, true), "full again");
    starved.push(11);
    assert!(
        !starved.ready(left(&a), CONN, false),
        "the heap has no room now: not told"
    );
    l.released(&mut a, &mut p, 0);
    assert!(
        starved.ready(left(&a), CONN, true),
        "the heap has room again, from whatever freed it: told"
    );
}

#[test]
fn a_queued_connection_pays_for_its_accept_when_the_pool_or_the_account_is_full_and_only_then() {
    use proto::netledger::queue_prepays;
    assert!(queue_prepays(true, false, 1), "the pool is full of records");
    assert!(
        queue_prepays(false, true, 5),
        "the account is full of its own queue's records"
    );
    assert!(!queue_prepays(true, false, 0), "nothing queued to pay");
    assert!(!queue_prepays(false, true, 0));
    assert!(
        !queue_prepays(false, false, 3),
        "a refusal the record does not cure"
    );
}

/// A stream that cannot take a connection's buffers because the pool has not that much left says so (`Pool`, which `ROOM` cures), and one whose
/// own account is full says `Quota` (which it does not).
#[test]
fn an_accept_refused_for_the_pool_says_pool() {
    use proto::netledger::Refused;
    let (mut a, mut p) = world(1_000);
    let lacc = a.open(&mut Always, ROOT, client()).unwrap();
    let sacc = a.open(&mut Always, ROOT, client()).unwrap();
    let mut l = Ledger::new();
    assert!(admit(&mut a, &mut p, lacc, 300, false, true));
    l.admitted(3, lacc, 300);
    assert!(admit(&mut a, &mut p, lacc, 600, true, true));
    l.admitted(3, lacc, 600);
    assert_eq!(
        l.accepted(&mut a, &mut p, 3, sacc, false),
        Err(Refused::Pool),
        "the pool has 100 left and the buffers are 600"
    );
}
