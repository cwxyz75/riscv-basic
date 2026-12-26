//! OQ2's review (Fable, 2026-12-26): three faults of the kernel half of rights on sockets, each pinned by the case the review found.
//!
//! 1. A write that carries a handle and **meets a full ring** (or a shut write side) after it has claimed the end's reserve page gives the page back, as the queue's write does:
//!    otherwise the end's reserve is lost, and a later write that finds the heap refusing answers SHOULD_WAIT for ever (OD440, CONCURRENCY rule 3).
//! 2. A peek names a record, and a read takes one, **only when the bytes the queue delivers reach the record's first byte**: the queue delivers at most `MAX_PAGES` pages, and a page
//!    that was linked with a dead head holds fewer than a page of live bytes, so the bytes may stop short of a position the ask reaches.
//! 3. A read that would answer QUOTA for a record it does not take (the bytes stop short, or another read holds the claim) answers what a read of no record does.
use abi::status::Status;
use kcore::handle::HandleTable;
use kcore::ipc::*;

#[global_allocator]
static A: failalloc::Failing = failalloc::Failing;

/// A pair made with RIGHTS whose ring holds 64 records, the first write being 300 bytes (a charged page: the end's reserve stays free). Then a carrying write of one byte is made
/// with the heap refusing its first allocation (`fail`), and meets the full ring. Then the tail page is filled exactly and a plain small write is made with the heap refusing
/// its slab: the reserve must take it. Returns that write's answer.
fn after_a_refused_carrying_write(fail: bool) -> Result<usize, Status> {
    let mut reg = KOwned::new();
    let mut t = HandleTable::new(256);
    let mut jobs = kcore::job::Jobs::new();
    let (a, _b) = socket_create_rights(&mut reg.cx(), &mut t).unwrap();
    let e = event_create(&mut reg.cx(), &mut t).unwrap();
    assert_eq!(
        socket_write_rights(&mut reg.cx(), &mut t, a, e, &[7u8; 300]),
        Ok(300)
    );
    for _ in 1..abi::limits::SOCKET_RIGHTS_MAX {
        let e = event_create(&mut reg.cx(), &mut t).unwrap();
        assert_eq!(
            socket_write_rights(&mut reg.cx(), &mut t, a, e, b"z"),
            Ok(1)
        );
    }
    let e = event_create(&mut reg.cx(), &mut t).unwrap();
    if fail {
        failalloc::start(1);
        failalloc::arm();
        let r = socket_write_rights_in(&mut reg.cx(), &mut t, (a, e), (b"z", 0), &mut jobs);
        failalloc::disarm();
        assert_eq!(r, Err(Status::ShouldWait));
    } else {
        assert_eq!(
            socket_write_rights(&mut reg.cx(), &mut t, a, e, b"z"),
            Err(Status::ShouldWait)
        );
    }
    let used = 300 + abi::limits::SOCKET_RIGHTS_MAX - 1;
    let fill = vec![1u8; 4096 - used];
    assert_eq!(socket_write(&mut reg.cx(), &t, a, &fill), Ok(fill.len()));
    failalloc::start(1);
    failalloc::arm();
    let r = socket_write_in(&mut reg.cx(), &t, a, b"q", 0, &mut jobs);
    failalloc::disarm();
    r
}

#[test]
fn a_carrying_write_that_meets_a_full_ring_gives_the_reserve_back() {
    let control = after_a_refused_carrying_write(false);
    assert_eq!(
        control,
        Ok(1),
        "the control: the plain small write is taken"
    );
    let refused = after_a_refused_carrying_write(true);
    assert_eq!(
        control, refused,
        "the end's reserve was lost to a refused carrying write"
    );
}

/// The peek's case. (The refusal of a write whose own side was shut after the call's check is a race a single thread cannot make; it answers through the same `refused_back` as the
/// full ring's.)
#[test]
fn a_peek_reports_no_record_its_bytes_do_not_reach() {
    let mut reg = KOwned::new();
    let mut t = HandleTable::new(256);
    let mut jobs = kcore::job::Jobs::new();
    let (a, b) = socket_create_rights(&mut reg.cx(), &mut t).unwrap();
    socket_set_capacity(&mut reg.cx(), &t, b, 1 << 20, 0).unwrap();
    assert_eq!(
        socket_write_in(&mut reg.cx(), &t, a, b"x", 0, &mut jobs),
        Ok(1)
    );
    let big = vec![5u8; 4097];
    for i in 0..9 {
        // (the head's slab is refused: the write is staged with no head, so its first page is linked with a dead head)
        failalloc::start(1);
        failalloc::arm();
        let r = socket_write_in(&mut reg.cx(), &t, a, &big, 0, &mut jobs);
        failalloc::disarm();
        assert_eq!(r, Ok(4097), "write {i}");
    }
    let e = event_create(&mut reg.cx(), &mut t).unwrap();
    assert_eq!(
        socket_write_rights_in(&mut reg.cx(), &mut t, (a, e), (b"R", 0), &mut jobs),
        Ok(1)
    );
    let pos = 1 + 9 * 4097;
    let mut buf = vec![0u8; 4096];
    let (n, rec) = socket_peek_rights(&mut reg.cx(), &t, b, (65536, None), &mut buf, &mut |_| {
        Ok(())
    })
    .unwrap();
    assert!(
        n <= pos,
        "the case needs a peek that stops short of the record ({n})"
    );
    assert!(
        rec.is_none(),
        "the peek named a record its {n} bytes do not reach"
    );
    // (a read of it: no record taken, whatever the room: no QUOTA)
    let claim = socket_claim_rights(&mut reg.cx(), &t, b, (65536, None), Some(false));
    let mut claim = claim.expect("a read that takes no record is not QUOTA");
    let taken = socket_commit_rights(&mut reg.cx(), &mut claim, &mut jobs).unwrap();
    assert!(
        taken.is_none(),
        "the read took a record its bytes do not reach"
    );
}

/// A second read of a RIGHTS end while another read holds the claim waits (SHOULD_WAIT), whatever the room of its table: it takes nothing, so it is not QUOTA.
#[test]
fn a_read_that_waits_for_the_claim_is_not_quota() {
    let mut reg = KOwned::new();
    let mut t = HandleTable::new(256);
    let mut jobs = kcore::job::Jobs::new();
    let (a, b) = socket_create_rights(&mut reg.cx(), &mut t).unwrap();
    let e = event_create(&mut reg.cx(), &mut t).unwrap();
    assert_eq!(
        socket_write_rights_in(&mut reg.cx(), &mut t, (a, e), (b"R", 0), &mut jobs),
        Ok(1)
    );
    let mut first = socket_claim_rights(&mut reg.cx(), &t, b, (8, None), Some(true)).unwrap();
    let second = socket_claim_rights(&mut reg.cx(), &t, b, (8, None), Some(false));
    assert_eq!(second.err(), Some(Status::ShouldWait));
    // (the first read goes on and takes its record)
    let taken = socket_commit_rights(&mut reg.cx(), &mut first, &mut jobs).unwrap();
    assert!(taken.is_some());
}
