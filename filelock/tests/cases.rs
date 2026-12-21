//! STR13: the lock table's promises one by one: the order of grants, deadlocks, the work a release does, the limit, and the memory.

use filelock::{Kind, Locks, Range, Refused, Reply, Sink, END};
use Kind::{Exclusive as X, Shared as S};

#[derive(Default)]
struct Rec {
    granted: Vec<u64>,
    dropped: Vec<u64>,
}
impl Sink for Rec {
    fn granted(&mut self, tag: u64) -> bool {
        // (the test's own record is not the code under test)
        failalloc::EXEMPT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.granted.push(tag);
        failalloc::EXEMPT.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
        true
    }
    fn dropped(&mut self, tag: u64) {
        failalloc::EXEMPT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.dropped.push(tag);
        failalloc::EXEMPT.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
}

fn r(s: u64, e: u64) -> Range {
    Range { start: s, end: e }
}

fn table(owners: u64, detect: bool) -> Locks {
    let mut l = Locks::new(256, detect);
    for o in 0..owners {
        // (one process each, one file)
        l.open_owner(o, 7, 1000 + o, 50 + o).unwrap();
    }
    l
}

#[test]
fn queued_requests_are_granted_in_the_order_they_were_made() {
    let mut l = table(5, false);
    let mut k = Rec::default();
    assert_eq!(l.request(0, X, r(0, END), None, &mut k), Ok(Reply::Granted));
    // three owners queue for overlapping exclusive ranges, in the order 3, 1, 2
    for (o, tag) in [(3, 30), (1, 10), (2, 20)] {
        assert!(matches!(
            l.request(o, X, r(5, 10), Some(tag), &mut k),
            Ok(Reply::Queued(_))
        ));
    }
    l.unlock(0, r(0, END), &mut k).unwrap();
    assert_eq!(
        k.granted,
        vec![30],
        "the first to ask gets it, the others still wait"
    );
    l.drop_owner(3, &mut k);
    assert_eq!(k.granted, vec![30, 10]);
    l.unlock(1, r(0, END), &mut k).unwrap();
    assert_eq!(k.granted, vec![30, 10, 20]);
}

#[test]
fn requests_that_do_not_meet_are_told_in_the_order_they_were_made() {
    let mut l = table(5, false);
    let mut k = Rec::default();
    assert_eq!(l.request(0, X, r(0, 100), None, &mut k), Ok(Reply::Granted));
    for (o, tag, s) in [(3, 30, 50), (1, 10, 10), (2, 20, 30)] {
        assert!(matches!(
            l.request(o, X, r(s, s + 10), Some(tag), &mut k),
            Ok(Reply::Queued(_))
        ));
    }
    l.unlock(0, r(0, 100), &mut k).unwrap();
    assert_eq!(k.granted, vec![30, 10, 20]);
}

#[test]
fn a_reader_does_not_pass_an_earlier_writer_that_waits_for_the_same_bytes() {
    let mut l = table(4, false);
    let mut k = Rec::default();
    assert_eq!(l.request(0, S, r(0, 10), None, &mut k), Ok(Reply::Granted));
    // 1 wants to write and waits for 0's read lock
    assert!(matches!(
        l.request(1, X, r(0, 10), Some(1), &mut k),
        Ok(Reply::Queued(_))
    ));
    // 3 asks to read bytes 5..25, a range that 2 holds for writing: it queues behind 2 and, in the order of asking, behind 1's write on 5..10
    assert_eq!(l.request(2, X, r(20, 30), None, &mut k), Ok(Reply::Granted));
    assert!(matches!(
        l.request(3, S, r(5, 25), Some(3), &mut k),
        Ok(Reply::Queued(_))
    ));
    // 2 lets go: 3 meets no held range that conflicts (0's is a read), but 1 asked first for bytes of it
    l.unlock(2, r(20, 30), &mut k).unwrap();
    assert!(k.granted.is_empty(), "granted {:?}", k.granted);
    l.unlock(0, r(0, 10), &mut k).unwrap();
    assert_eq!(k.granted, vec![1]);
    l.unlock(1, r(0, 10), &mut k).unwrap();
    assert_eq!(k.granted, vec![1, 3]);
}

#[test]
fn a_cycle_of_three_is_refused_and_a_chain_is_not() {
    let mut l = table(3, true);
    let mut k = Rec::default();
    // each holds a byte of its own
    for o in 0..3 {
        assert_eq!(
            l.request(o, X, r(o, o + 1), None, &mut k),
            Ok(Reply::Granted)
        );
    }
    // 0 waits for 1's byte, 1 waits for 2's: a chain
    assert!(matches!(
        l.request(0, X, r(1, 2), Some(1), &mut k),
        Ok(Reply::Queued(_))
    ));
    assert!(matches!(
        l.request(1, X, r(2, 3), Some(2), &mut k),
        Ok(Reply::Queued(_))
    ));
    // 2 waiting for 0's byte would close the circle 2 -> 0 -> 1 -> 2
    assert_eq!(
        l.request(2, X, r(0, 1), Some(3), &mut k),
        Ok(Reply::Deadlock)
    );
    assert_eq!(l.waiting(), 2, "a refused request is not queued");
    // without waiting it is only busy
    assert_eq!(l.request(2, X, r(0, 1), None, &mut k), Ok(Reply::Busy));
    // 1 gives up (its process ends): the chain is a chain again, and 2 may wait
    l.drop_owner(1, &mut k);
    assert!(matches!(
        l.request(2, X, r(0, 1), Some(4), &mut k),
        Ok(Reply::Queued(_))
    ));
}

#[test]
fn two_owners_of_one_process_in_two_files_are_one_waiter_for_the_circle() {
    // process A holds file 1 byte 0 through owner a1 and waits for file 2 byte 0 through owner a2; process B holds file 2 byte 0 through b2 and asks for file 1 byte 0
    let mut l = Locks::new(64, true);
    let mut k = Rec::default();
    let (a1, a2, b1, b2) = (1, 2, 3, 4);
    l.open_owner(a1, 1, 100, 1).unwrap();
    l.open_owner(a2, 2, 100, 1).unwrap();
    l.open_owner(b1, 1, 200, 2).unwrap();
    l.open_owner(b2, 2, 200, 2).unwrap();
    assert_eq!(l.request(a1, X, r(0, 1), None, &mut k), Ok(Reply::Granted));
    assert_eq!(l.request(b2, X, r(0, 1), None, &mut k), Ok(Reply::Granted));
    assert!(matches!(
        l.request(a2, X, r(0, 1), Some(1), &mut k),
        Ok(Reply::Queued(_))
    ));
    assert_eq!(
        l.request(b1, X, r(0, 1), Some(2), &mut k),
        Ok(Reply::Deadlock)
    );
}

#[test]
fn a_table_that_does_not_detect_queues_the_circle() {
    let mut l = table(2, false);
    let mut k = Rec::default();
    assert_eq!(l.request(0, X, r(0, 1), None, &mut k), Ok(Reply::Granted));
    assert_eq!(l.request(1, X, r(1, 2), None, &mut k), Ok(Reply::Granted));
    assert!(matches!(
        l.request(0, X, r(1, 2), Some(1), &mut k),
        Ok(Reply::Queued(_))
    ));
    assert!(matches!(
        l.request(1, X, r(0, 1), Some(2), &mut k),
        Ok(Reply::Queued(_))
    ));
}

#[test]
fn an_unlock_looks_at_no_waiter_on_other_ranges() {
    let mut l = Locks::new(1 << 20, false);
    let mut k = Rec::default();
    // owner 0 holds the first million bytes; 10,000 owners each wait for one byte of it
    l.open_owner(0, 1, 1, 1).unwrap();
    assert_eq!(
        l.request(0, X, r(0, 1_000_000), None, &mut k),
        Ok(Reply::Granted)
    );
    assert_eq!(
        l.request(0, X, r(5_000_000, 5_000_100), None, &mut k),
        Ok(Reply::Granted)
    );
    for i in 1..=10_000u64 {
        l.open_owner(i, 1, 1 + i, 1).unwrap();
        assert!(matches!(
            l.request(i, X, r(i * 10, i * 10 + 1), Some(i), &mut k),
            Ok(Reply::Queued(_))
        ));
    }
    assert_eq!(l.waiting(), 10_000);
    let before = l.examined();
    // releasing bytes no one waits for: not one waiter is looked at
    l.unlock(0, r(5_000_000, 5_000_100), &mut k).unwrap();
    assert_eq!(
        l.examined(),
        before,
        "the release looked at waiters that do not overlap it"
    );
    assert!(k.granted.is_empty());
    // releasing one waiter's byte looks at that waiter and no other
    l.unlock(0, r(70, 71), &mut k).unwrap();
    assert_eq!(l.examined(), before + 1);
    assert_eq!(k.granted, vec![7]);
    // a dropped owner with a million-byte range looks at each waiter it frees, once
    let before = l.examined();
    l.drop_owner(0, &mut k);
    assert_eq!(k.granted.len(), 10_000);
    assert!(l.examined() <= before + 2 * 10_000);
    assert_eq!(k.granted[0], 7);
    assert_eq!(l.waiting(), 0);
}

#[test]
fn an_owner_may_hold_only_so_many_records() {
    let mut l = Locks::new(8, false);
    let mut k = Rec::default();
    l.open_owner(1, 1, 1, 1).unwrap();
    l.open_owner(2, 1, 2, 2).unwrap();
    for i in 0..8u64 {
        assert_eq!(
            l.request(1, X, r(i * 10, i * 10 + 1), None, &mut k),
            Ok(Reply::Granted)
        );
    }
    assert_eq!(
        l.request(1, X, r(100, 101), None, &mut k),
        Err(Refused::Limit)
    );
    // a request that joins records does not add one
    assert_eq!(l.request(1, X, r(1, 10), None, &mut k), Ok(Reply::Granted));
    // a record the owner is refused it may have again when another goes
    l.unlock(1, r(0, 11), &mut k).unwrap();
    assert_eq!(
        l.request(1, X, r(100, 101), None, &mut k),
        Ok(Reply::Granted)
    );
    // a queued request counts as three (its grant may split): the owner holds 7 now, so it may not queue
    assert_eq!(l.request(2, X, r(100, 101), None, &mut k), Ok(Reply::Busy));
    assert_eq!(
        l.request(2, X, r(100, 101), Some(1), &mut k),
        Ok(Reply::Queued(1)),
        "owner 2 holds nothing: three records of its own"
    );
    assert_eq!(
        l.request(2, X, r(100, 101), Some(2), &mut k),
        Ok(Reply::Queued(2))
    );
    assert_eq!(
        l.request(2, X, r(100, 101), Some(3), &mut k),
        Err(Refused::Limit)
    );
}

/// The records of three owners and the queue: what a refused request must leave as it was.
fn state(l: &Locks) -> (Vec<(u64, u64, u64, bool)>, usize) {
    let mut v = Vec::new();
    for o in 0..3 {
        l.held(o, &mut |r, k| v.push((o, r.start, r.end, k == X)));
    }
    (v, l.waiting())
}

#[test]
fn a_release_allocates_nothing() {
    use failalloc::{arm, disarm, start};
    // a held range, and queued requests that its release grants
    let mut l = table(3, true);
    let mut k = Rec::default();
    assert_eq!(l.request(0, X, r(0, 100), None, &mut k), Ok(Reply::Granted));
    assert!(matches!(
        l.request(1, S, r(10, 20), Some(1), &mut k),
        Ok(Reply::Queued(_))
    ));
    assert!(matches!(
        l.request(2, S, r(30, 40), Some(2), &mut k),
        Ok(Reply::Queued(_))
    ));
    start(0);
    arm();
    l.unlock(0, r(0, END), &mut k).unwrap();
    let made = disarm();
    assert_eq!(
        made, 0,
        "a release that grants waiters allocated {made} times"
    );
    assert_eq!(k.granted, vec![1, 2]);

    // owner 2 holds [0,100) shared and queues for an exclusive range in the middle of it: its grant cuts the range in two
    let mut l = table(3, true);
    let mut k = Rec::default();
    assert_eq!(l.request(2, S, r(0, 100), None, &mut k), Ok(Reply::Granted));
    assert_eq!(l.request(1, S, r(40, 50), None, &mut k), Ok(Reply::Granted));
    assert!(matches!(
        l.request(2, X, r(40, 50), Some(5), &mut k),
        Ok(Reply::Queued(_))
    ));
    start(0);
    arm();
    l.unlock(1, r(0, END), &mut k).unwrap();
    assert_eq!(disarm(), 0, "the grant that cut a range in two allocated");
    assert_eq!(k.granted, vec![5]);
    assert_eq!(
        state(&l).0,
        vec![(2, 0, 40, false), (2, 40, 50, true), (2, 50, 100, false)]
    );

    // the same through a cancel and a dropped owner
    let mut l = table(3, true);
    let mut k = Rec::default();
    assert_eq!(l.request(0, X, r(0, 100), None, &mut k), Ok(Reply::Granted));
    let Ok(Reply::Queued(t)) = l.request(1, S, r(10, 20), Some(1), &mut k) else {
        panic!()
    };
    assert!(matches!(
        l.request(2, S, r(15, 40), Some(2), &mut k),
        Ok(Reply::Queued(_))
    ));
    start(0);
    arm();
    assert!(l.cancel(1, t, &mut k));
    l.drop_owner(0, &mut k);
    assert_eq!(disarm(), 0);
    assert_eq!(k.granted, vec![2]);

    // an owner at its limit, with waiters of its own, is dropped and cancelled without allocating
    let mut l = Locks::new(12, true);
    let mut k = Rec::default();
    l.open_owner(0, 7, 1, 1).unwrap();
    l.open_owner(1, 7, 2, 2).unwrap();
    assert_eq!(
        l.request(1, X, r(1000, 2000), None, &mut k),
        Ok(Reply::Granted)
    );
    for i in 0..12u64 {
        match l.request(0, X, r(i * 10, i * 10 + 5), None, &mut k) {
            Ok(Reply::Granted) => {}
            Err(Refused::Limit) => break,
            e => panic!("{e:?}"),
        }
    }
    assert!(matches!(
        l.request(0, X, r(1500, 1600), Some(9), &mut k),
        Ok(Reply::Queued(_)) | Err(Refused::Limit)
    ));
    start(0);
    arm();
    l.cancel_all(0, &mut k);
    l.drop_owner(0, &mut k);
    assert_eq!(disarm(), 0, "dropping an owner at its limit allocated");
}

#[test]
fn a_refused_request_changes_nothing() {
    use failalloc::sweep_eq;
    // queueing a request
    let stats = sweep_eq(
        || {
            let mut l = table(3, true);
            let mut k = Rec::default();
            assert_eq!(l.request(0, X, r(0, 100), None, &mut k), Ok(Reply::Granted));
            assert!(matches!(
                l.request(1, X, r(50, 60), Some(1), &mut k),
                Ok(Reply::Queued(_))
            ));
            l
        },
        |l| {
            let mut k = Rec::default();
            l.request(2, X, r(10, 70), Some(9), &mut k)
        },
        state,
    );
    assert!(stats.refusals > 0, "the sweep never refused: {stats:?}");
    // a grant, and an unlock, that cut the owner's range in two, where the owner holds k other ranges (so that the maps' chunks are full at some k)
    let mut refusals = 0;
    for k in 0..40u64 {
        let world = || {
            let mut l = table(3, true);
            let mut sink = Rec::default();
            for i in 0..k {
                assert_eq!(
                    l.request(2, S, r(i * 10, i * 10 + 5), None, &mut sink),
                    Ok(Reply::Granted)
                );
            }
            assert_eq!(
                l.request(2, S, r(10_000, 20_000), None, &mut sink),
                Ok(Reply::Granted)
            );
            l
        };
        refusals += sweep_eq(
            world,
            |l| {
                let mut sink = Rec::default();
                l.request(2, X, r(15_000, 15_010), None, &mut sink)
            },
            state,
        )
        .refusals;
        refusals += sweep_eq(
            world,
            |l| {
                let mut sink = Rec::default();
                l.unlock(2, r(15_000, 15_010), &mut sink)
            },
            state,
        )
        .refusals;
    }
    assert!(refusals > 0, "no sweep refused anything");
}

#[global_allocator]
static A: failalloc::Failing = failalloc::Failing;

#[test]
fn a_reader_arriving_fresh_does_not_pass_a_queued_writer() {
    let mut l = table(4, false);
    let mut k = Rec::default();
    assert_eq!(l.request(0, S, r(0, 10), None, &mut k), Ok(Reply::Granted));
    assert!(matches!(
        l.request(1, X, r(0, 10), Some(10), &mut k),
        Ok(Reply::Queued(_))
    ));
    // a reader that meets no held conflict is still behind the writer that asked first: queued, or busy when it does not wait
    assert_eq!(l.request(2, S, r(0, 10), None, &mut k), Ok(Reply::Busy));
    assert!(matches!(
        l.request(2, S, r(0, 10), Some(20), &mut k),
        Ok(Reply::Queued(_))
    ));
    // (bytes the writer does not ask for are not behind it)
    assert_eq!(l.request(3, S, r(10, 20), None, &mut k), Ok(Reply::Granted));
    l.unlock(0, r(0, 10), &mut k).unwrap();
    assert_eq!(k.granted, vec![10], "the writer first");
    l.unlock(1, r(0, 10), &mut k).unwrap();
    assert_eq!(k.granted, vec![10, 20]);
}

#[test]
fn an_owners_own_requests_never_hold_each_other_up() {
    // two threads of one process share an owner: a shared request behind its own queued exclusive one is not queued behind it, and an exclusive one is not
    // held up by its own exclusive one
    let mut l = table(2, true);
    let mut k = Rec::default();
    assert_eq!(l.request(1, X, r(0, 10), None, &mut k), Ok(Reply::Granted));
    assert!(matches!(
        l.request(0, X, r(0, 10), Some(1), &mut k),
        Ok(Reply::Queued(_))
    ));
    assert!(matches!(
        l.request(0, X, r(0, 10), Some(2), &mut k),
        Ok(Reply::Queued(_))
    ));
    l.unlock(1, r(0, 10), &mut k).unwrap();
    assert_eq!(k.granted, vec![1, 2]);
}

#[test]
fn a_deadlock_through_a_queued_request_is_found() {
    // P1 holds 0..10, P4 holds 20..30, P2 holds 100..101. P3 queues for 0..20 (behind P1), P2 for 10..30 (behind P4); P4 lets go, so P2 waits for P3's earlier
    // request alone. P1 asking for P2's byte closes the circle P1 -> P2 -> P3 -> P1.
    let mut l = table(4, true);
    let mut k = Rec::default();
    assert_eq!(l.request(0, X, r(0, 10), None, &mut k), Ok(Reply::Granted));
    assert_eq!(l.request(3, X, r(20, 30), None, &mut k), Ok(Reply::Granted));
    assert_eq!(
        l.request(1, X, r(100, 101), None, &mut k),
        Ok(Reply::Granted)
    );
    assert!(matches!(
        l.request(2, X, r(0, 20), Some(3), &mut k),
        Ok(Reply::Queued(_))
    ));
    assert!(matches!(
        l.request(1, X, r(10, 30), Some(2), &mut k),
        Ok(Reply::Queued(_))
    ));
    l.unlock(3, r(20, 30), &mut k).unwrap();
    assert!(k.granted.is_empty(), "P2 stays behind P3's request");
    assert_eq!(
        l.request(0, X, r(100, 101), Some(1), &mut k),
        Ok(Reply::Deadlock)
    );
    // and a request that closes no circle waits
    assert!(matches!(
        l.request(3, X, r(100, 101), Some(4), &mut k),
        Ok(Reply::Queued(_))
    ));
}

#[test]
fn an_unlock_may_not_split_a_range_past_the_owners_limit() {
    let mut l = Locks::new(8, false);
    let mut k = Rec::default();
    l.open_owner(0, 1, 1, 1).unwrap();
    assert_eq!(
        l.request(0, X, r(0, 100_000), None, &mut k),
        Ok(Reply::Granted)
    );
    let mut refused = false;
    for i in 0..1000u64 {
        match l.unlock(0, r(2 * i + 1, 2 * i + 2), &mut k) {
            Ok(()) => {}
            Err(e) => {
                assert_eq!(e, Refused::Limit);
                refused = true;
                break;
            }
        }
    }
    assert!(refused, "unlock splits are held to the limit");
    let mut n = 0;
    l.held(0, &mut |_, _| n += 1);
    assert!(n <= 8, "the owner holds {n} records");
    // the refusal changed nothing, and an unlock that does not split still goes through
    let mut again = 0;
    l.held(0, &mut |_, _| again += 1);
    assert_eq!(n, again);
    l.unlock(0, r(0, END), &mut k).unwrap();
    let mut left = 0;
    l.held(0, &mut |_, _| left += 1);
    assert_eq!(left, 0);
}

#[test]
fn an_unlock_of_the_whole_file_looks_only_at_waiters_that_overlap_what_the_owner_held() {
    let mut l = Locks::new(1 << 20, false);
    let mut k = Rec::default();
    l.open_owner(0, 1, 1, 1).unwrap();
    l.open_owner(1, 1, 2, 1).unwrap();
    assert_eq!(
        l.request(1, X, r(0, 1_000_000), None, &mut k),
        Ok(Reply::Granted)
    );
    assert_eq!(
        l.request(0, X, r(5_000_000, 5_000_001), None, &mut k),
        Ok(Reply::Granted)
    );
    for i in 2..2002u64 {
        l.open_owner(i, 1, 1 + i, 1).unwrap();
        assert!(matches!(
            l.request(i, X, r(i * 10, i * 10 + 1), Some(i), &mut k),
            Ok(Reply::Queued(_))
        ));
    }
    let before = l.examined();
    // owner 0 holds one byte no one waits for: its `0..END` unlock (what `close` and `flock(LOCK_UN)` send) looks at nobody
    l.unlock(0, r(0, END), &mut k).unwrap();
    assert_eq!(l.examined(), before);
    // a new reader on a file with 2,000 queued writers elsewhere looks at none of them either
    assert_eq!(
        l.request(0, S, r(9_000_000, 9_000_010), None, &mut k),
        Ok(Reply::Granted)
    );
    assert_eq!(l.examined(), before);
}

#[test]
fn many_shared_waiters_for_one_range_are_granted_with_work_that_follows_their_number() {
    let mut l = Locks::new(1 << 20, false);
    let mut k = Rec::default();
    l.open_owner(0, 1, 1, 1).unwrap();
    assert_eq!(l.request(0, X, r(0, 10), None, &mut k), Ok(Reply::Granted));
    for i in 1..=500u64 {
        l.open_owner(i, 1, 1 + i, 1).unwrap();
        assert!(matches!(
            l.request(i, S, r(0, 10), Some(i), &mut k),
            Ok(Reply::Queued(_))
        ));
    }
    let before = l.examined();
    l.unlock(0, r(0, 10), &mut k).unwrap();
    assert_eq!(k.granted.len(), 500);
    assert!(l.examined() - before <= 2 * 500 + 10);
}

#[test]
fn cancelling_all_of_an_owners_requests_ends_the_waits_and_goes_on_with_what_they_held_back() {
    let mut l = table(3, false);
    let mut k = Rec::default();
    assert_eq!(l.request(0, X, r(0, 10), None, &mut k), Ok(Reply::Granted));
    assert!(matches!(
        l.request(1, X, r(0, 10), Some(1), &mut k),
        Ok(Reply::Queued(_))
    ));
    assert!(matches!(
        l.request(1, X, r(20, 30), Some(2), &mut k),
        Ok(Reply::Granted | Reply::Queued(_))
    ));
    assert!(matches!(
        l.request(2, S, r(0, 10), Some(3), &mut k),
        Ok(Reply::Queued(_))
    ));
    l.cancel_all(1, &mut k);
    assert_eq!(k.dropped, vec![1]);
    assert_eq!(l.waiting(), 1);
    // (owner 2 was behind owner 1's request, not held up by anything that is still held but owner 0's range)
    l.unlock(0, r(0, 10), &mut k).unwrap();
    assert_eq!(k.granted, vec![3]);
    // an owner with nothing queued, or unknown, is nothing
    l.cancel_all(1, &mut k);
    l.cancel_all(77, &mut k);
}

#[test]
fn a_request_is_not_held_up_by_a_queued_one_that_waits_for_the_asker() {
    // A holds EX 0..10 and B queues for it: A's downgrade, and A's lock again, are granted (B waits for A, not the other way round)
    let mut l = table(3, true);
    let mut k = Rec::default();
    assert_eq!(l.request(0, X, r(0, 10), None, &mut k), Ok(Reply::Granted));
    assert!(matches!(
        l.request(1, X, r(0, 10), Some(1), &mut k),
        Ok(Reply::Queued(_))
    ));
    assert_eq!(l.request(0, X, r(0, 10), None, &mut k), Ok(Reply::Granted));
    assert_eq!(
        l.request(0, S, r(0, 10), Some(2), &mut k),
        Ok(Reply::Granted)
    );
    assert!(
        k.granted.is_empty(),
        "B still waits for the shared lock to go"
    );
    // A and C hold SH, B queues for EX: A's upgrade waits (for C only), and is granted when C lets go, with no deadlock found and no hang
    let mut l = table(3, false);
    let mut k = Rec::default();
    assert_eq!(l.request(0, S, r(0, 10), None, &mut k), Ok(Reply::Granted));
    assert_eq!(l.request(2, S, r(0, 10), None, &mut k), Ok(Reply::Granted));
    assert!(matches!(
        l.request(1, X, r(0, 10), Some(1), &mut k),
        Ok(Reply::Queued(_))
    ));
    assert!(matches!(
        l.request(0, X, r(0, 10), Some(2), &mut k),
        Ok(Reply::Queued(_))
    ));
    l.unlock(2, r(0, 10), &mut k).unwrap();
    assert_eq!(k.granted, vec![2], "the upgrade, not a hang");
    let mut l = table(3, true);
    let mut k = Rec::default();
    assert_eq!(l.request(0, S, r(0, 10), None, &mut k), Ok(Reply::Granted));
    assert_eq!(l.request(2, S, r(0, 10), None, &mut k), Ok(Reply::Granted));
    assert!(matches!(
        l.request(1, X, r(0, 10), Some(1), &mut k),
        Ok(Reply::Queued(_))
    ));
    assert!(matches!(
        l.request(0, X, r(0, 10), Some(2), &mut k),
        Ok(Reply::Queued(_))
    ));
}

#[test]
fn a_deadlock_check_has_a_budget_and_a_request_past_it_is_refused_plainly() {
    let mut l = Locks::new(256, true);
    let mut k = Rec::default();
    l.open_owner(0, 1, 1, 1).unwrap();
    assert_eq!(l.request(0, X, r(0, 10), None, &mut k), Ok(Reply::Granted));
    for i in 1..=400u64 {
        l.open_owner(i, 1, 1 + i, 1).unwrap();
        // (some of these are refused once the walks pass the budget: that is the point)
        let _ = l.request(i, X, r(0, 10), Some(i), &mut k);
    }
    l.open_owner(1000, 1, 5000, 1).unwrap();
    assert!(matches!(
        l.request(1000, X, r(0, 10), Some(9), &mut k),
        Err(Refused::Limit)
    ));
}
