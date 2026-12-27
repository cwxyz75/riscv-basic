//! OQ2 (OD464, OD466, the one-queue plan 2.2) on the host, through the syscall layer: a socket pair made with RIGHTS carries handles in its stream. `socket_create`'s flags,
//! `socket_writev` with a handle (its fourth argument) and the order of its errors, `socket_readv` with RIGHTS (the third result, the bound of one record for each read, the
//! room in the caller's table made first, the handle moving at the commit), a read without RIGHTS closing the handle, PEEK with RIGHTS (a duplicate, nothing moves), and
//! `channel_read` with PEEK and DUP. The fake machine's user memory is one window of 64 KiB at `BASE`.
use abi::rights::Rights;
use abi::socket_read_flags as rf;
use abi::status::Status;
use abi::syscall as nr;

mod common;
use common::*;

const REC: u64 = BASE + 0x4F00;
const IOV: u64 = BASE + 0x4F40;

/// The record and the vector of one buffer, and the call's arguments with `rights` as the fourth.
fn args(w: &mut World, h: u64, flags: u64, buf: (u64, u64), rights: u64) -> [u64; 6] {
    let mut r = Vec::new();
    for x in [1u64, IOV, 1, flags] {
        r.extend_from_slice(&x.to_le_bytes());
    }
    w.poke(REC, &r);
    let mut v = Vec::new();
    v.extend_from_slice(&buf.0.to_le_bytes());
    v.extend_from_slice(&buf.1.to_le_bytes());
    w.poke(IOV, &v);
    [h, REC, 32, rights, 0, 0]
}

fn socket_info(w: &mut World, h: u64) -> abi::info::SocketInfo {
    abi::info::SocketInfo::from_bytes(&w.info(h, abi::info::SOCKET).unwrap())
}

/// A pair made with RIGHTS.
fn rights_pair(w: &mut World) -> (u64, u64) {
    let (x, y) = w.ok(
        nr::SOCKET_CREATE,
        [0, abi::socket_create_flags::RIGHTS, 0, 0, 0, 0],
    );
    (x.unwrap(), y.unwrap())
}

/// `socket_writev` of `bytes` from `h` carrying `rights` (0: none).
fn send(w: &mut World, h: u64, bytes: &[u8], flags: u64, rights: u64) -> Result<u64, Status> {
    w.poke(BASE + 0x100, bytes);
    let a = args(w, h, flags, (BASE + 0x100, bytes.len() as u64), rights);
    w.call(nr::SOCKET_WRITEV, a)
        .expect("handled")
        .map(|r| r.0.unwrap())
        .map_err(|e| e.0)
}

/// `socket_readv` of up to `max` bytes (into `BASE + 0x2000`) with `flags`: the bytes, and the third result.
fn recv(w: &mut World, h: u64, max: u64, flags: u64) -> Result<(Vec<u8>, u64), Status> {
    let a = args(w, h, flags, (BASE + 0x2000, max), 0);
    let r = w.call(nr::SOCKET_READV, a).expect("handled");
    match r {
        Ok((n, third)) => {
            let n = n.unwrap() as usize;
            let bytes = w.peek(BASE + 0x2000, n);
            Ok((bytes, third.unwrap_or(0)))
        }
        Err(e) => Err(e.0),
    }
}

fn event(w: &mut World) -> u64 {
    w.ok(nr::EVENT_CREATE, [0; 6]).0.unwrap()
}

fn in_table(w: &mut World, h: u64) -> bool {
    w.handles.get(abi::Handle(h)).is_ok()
}

#[test]
fn socket_create_takes_the_rights_flag_and_no_other() {
    for defer in [false, true] {
        let mut w = world();
        w.defer_reads = defer;
        assert_eq!(
            w.err(nr::SOCKET_CREATE, [0, 2, 0, 0, 0, 0]),
            Status::InvalidArgs
        );
        assert_eq!(
            w.err(nr::SOCKET_CREATE, [0, 1 | 2, 0, 0, 0, 0]),
            Status::InvalidArgs
        );
        let (x, _) = rights_pair(&mut w);
        let i = socket_info(&mut w, x);
        assert_eq!(i.shutdown & abi::info::socket_shutdown::RIGHTS, 4);
        assert_eq!(i.rights, 0);
        let (p, _) = w.pair(nr::SOCKET_CREATE);
        assert_eq!(socket_info(&mut w, p).shutdown & 4, 0, "a plain pair");
    }
}

#[test]
fn a_write_with_a_handle_answers_in_the_documented_order() {
    let mut w = world();
    let (x, y) = rights_pair(&mut w);
    let e = event(&mut w);
    let (p, _) = w.pair(nr::SOCKET_CREATE);
    // the socket first: BAD_HANDLE, WRONG_TYPE, ACCESS_DENIED
    assert_eq!(send(&mut w, 0xDEAD, b"a", 0, e), Err(Status::BadHandle));
    assert_eq!(send(&mut w, e, b"a", 0, e), Err(Status::WrongType));
    let ro = w.narrow(x, Rights::READ);
    assert_eq!(send(&mut w, ro, b"a", 0, e), Err(Status::AccessDenied));
    // then the record and the flags (INVALID_ARGS), the length (an empty write has no first byte to place a handle at)
    w.poke(REC, &[0u8; 8]);
    assert_eq!(
        w.call(nr::SOCKET_WRITEV, [x, REC, 8, e, 0, 0])
            .unwrap()
            .unwrap_err()
            .0,
        Status::InvalidArgs
    );
    assert_eq!(send(&mut w, x, b"", 0, e), Err(Status::InvalidArgs));
    assert_eq!(send(&mut w, x, b"a", 1 << 9, e), Err(Status::InvalidArgs));
    // then the carried handle: BAD_HANDLE, ACCESS_DENIED (no TRANSFER)
    assert_eq!(send(&mut w, x, b"a", 0, 0xBEEF), Err(Status::BadHandle));
    let no_transfer = w.narrow(e, Rights(Rights::EVENT.0 & !Rights::TRANSFER.0));
    assert_eq!(
        send(&mut w, x, b"a", 0, no_transfer),
        Err(Status::AccessDenied)
    );
    // then NOT_SUPPORTED: the pair was not made with RIGHTS
    assert_eq!(send(&mut w, p, b"a", 0, e), Err(Status::NotSupported));
    // nothing moved, and every handle is still the caller's
    for h in [e, no_transfer, x, y] {
        assert!(in_table(&mut w, h));
    }
    let i = socket_info(&mut w, y);
    assert_eq!((i.written, i.rights), (0, 0));
    // the write that goes: one byte and one record
    assert_eq!(send(&mut w, x, b"ab", 0, e), Ok(2));
    assert!(
        !in_table(&mut w, e),
        "the handle left the table with the write"
    );
    let i = socket_info(&mut w, y);
    assert_eq!((i.written, i.queued, i.rights), (2, 2, 1));
    // BAD_STATE (this end shut), then PEER_CLOSED
    let e2 = event(&mut w);
    w.ok(nr::SOCKET_SHUTDOWN, [x, 0, 0, 0, 0, 0]);
    assert_eq!(send(&mut w, x, b"a", 0, e2), Err(Status::BadState));
    assert!(in_table(&mut w, e2));
    let (x2, y2) = rights_pair(&mut w);
    w.ok(nr::HANDLE_CLOSE, [y2, 0, 0, 0, 0, 0]);
    assert_eq!(send(&mut w, x2, b"a", 0, e2), Err(Status::PeerClosed));
    assert!(
        in_table(&mut w, e2),
        "a refused write leaves the handle in the table"
    );
}

#[test]
fn a_full_ring_refuses_and_the_handle_stays() {
    let mut w = world();
    let (x, y) = rights_pair(&mut w);
    let max = abi::limits::SOCKET_RIGHTS_MAX as u64;
    for i in 0..max {
        let e = event(&mut w);
        assert_eq!(send(&mut w, x, b"z", 0, e), Ok(1), "record {i}");
    }
    assert_eq!(socket_info(&mut w, y).rights, max);
    let e = event(&mut w);
    assert_eq!(send(&mut w, x, b"z", 0, e), Err(Status::ShouldWait));
    assert!(
        in_table(&mut w, e),
        "the refused handle is still the caller's"
    );
    assert_eq!(socket_info(&mut w, y).written, max, "no byte went with it");
    // a plain write is not refused by the ring, and the writer's WRITABLE is low while the refused rights write is held
    let sig = w.ok(nr::OBJECT_SIGNALS, [x, 0, 0, 0, 0, 0]).0.unwrap() as u32;
    assert_eq!(
        sig & abi::signals::WRITABLE,
        0,
        "the refused writer waits for a record to leave"
    );
    assert_eq!(send(&mut w, x, b"p", 0, 0), Ok(1));
    // a read takes one record: the ring has room, WRITABLE rises, the write goes
    let (b, h) = recv(&mut w, y, 1, rf::RIGHTS).unwrap();
    assert_eq!(b.len(), 1);
    assert_ne!(h, 0);
    let sig = w.ok(nr::OBJECT_SIGNALS, [x, 0, 0, 0, 0, 0]).0.unwrap() as u32;
    assert_ne!(sig & abi::signals::WRITABLE, 0);
    assert_eq!(send(&mut w, x, b"z", 0, e), Ok(1));
}

#[test]
fn a_read_with_rights_takes_one_record_and_ends_at_its_span() {
    for defer in [false, true] {
        let mut w = world();
        w.defer_reads = defer;
        let (x, y) = rights_pair(&mut w);
        let (e1, e2) = (event(&mut w), event(&mut w));
        assert_eq!(send(&mut w, x, b"12", 0, 0), Ok(2));
        assert_eq!(send(&mut w, x, b"345", 0, e1), Ok(3));
        assert_eq!(send(&mut w, x, b"67", 0, e2), Ok(2));
        // the read begins with earlier bytes, takes the record whose first byte it reaches, and ends where that record's bytes end
        let (bytes, h1) = recv(&mut w, y, 64, rf::RIGHTS).unwrap();
        assert_eq!(bytes, b"12345");
        assert_ne!(h1, 0);
        assert!(in_table(&mut w, h1));
        // a read that takes no record's first byte has a 0
        let i = socket_info(&mut w, y);
        assert_eq!((i.queued, i.rights), (2, 1));
        let (bytes, h2) = recv(&mut w, y, 64, rf::RIGHTS).unwrap();
        assert_eq!(bytes, b"67");
        assert_ne!(h2, 0);
        assert_ne!(h1, h2);
        assert_eq!(send(&mut w, x, b"89", 0, 0), Ok(2));
        let (bytes, none) = recv(&mut w, y, 64, rf::RIGHTS).unwrap();
        assert_eq!((bytes.as_slice(), none), (&b"89"[..], 0));
        // the handle is the sender's event: it is usable, with the rights it was sent with
        assert!(w
            .call(nr::OBJECT_SIGNALS, [h1, 0, 0, 0, 0, 0])
            .unwrap()
            .is_ok());
    }
}

#[test]
fn every_read_of_a_rights_end_is_bounded_and_a_short_buffer_takes_the_record_with_its_first_byte() {
    let mut w = world();
    let (x, y) = rights_pair(&mut w);
    let e = event(&mut w);
    assert_eq!(send(&mut w, x, b"ab", 0, 0), Ok(2));
    assert_eq!(send(&mut w, x, b"cdef", 0, e), Ok(4));
    assert_eq!(send(&mut w, x, b"gh", 0, 0), Ok(2));
    // a read that stops before the record's first byte takes none
    let (bytes, h) = recv(&mut w, y, 2, rf::RIGHTS).unwrap();
    assert_eq!((bytes.as_slice(), h), (&b"ab"[..], 0));
    // a read of one byte reaches it: the handle comes with that byte, and the rest of the span follows as plain bytes
    let (bytes, h) = recv(&mut w, y, 1, rf::RIGHTS).unwrap();
    assert_eq!(bytes, b"c");
    assert_ne!(h, 0);
    let (bytes, h) = recv(&mut w, y, 64, rf::RIGHTS).unwrap();
    assert_eq!((bytes.as_slice(), h), (&b"defgh"[..], 0));
}

#[test]
fn a_failed_copy_leaves_the_record_and_the_bytes() {
    for defer in [false, true] {
        let mut w = world();
        w.defer_reads = defer;
        let (x, y) = rights_pair(&mut w);
        let e = event(&mut w);
        assert_eq!(send(&mut w, x, b"hello", 0, e), Ok(5));
        // memory that is not writable: nothing is taken
        let a = args(&mut w, y, rf::RIGHTS, (RO, 5), 0);
        assert_eq!(w.err(nr::SOCKET_READV, a), Status::InvalidArgs);
        let i = socket_info(&mut w, y);
        assert_eq!((i.read, i.queued, i.rights), (0, 5, 1));
        let live = w.handles.len();
        let (bytes, h) = recv(&mut w, y, 5, rf::RIGHTS).unwrap();
        assert_eq!(bytes, b"hello");
        assert_ne!(h, 0);
        assert_eq!(w.handles.len(), live + 1);
    }
}

#[test]
fn a_full_table_takes_nothing() {
    for defer in [false, true] {
        let mut w = world_with(8);
        w.defer_reads = defer;
        let (x, y) = rights_pair(&mut w);
        let e = event(&mut w);
        assert_eq!(send(&mut w, x, b"hello", 0, e), Ok(5));
        // fill the table
        let mut fill = Vec::new();
        while w.handles.room() > 0 {
            fill.push(event(&mut w));
        }
        assert_eq!(
            recv(&mut w, y, 5, rf::RIGHTS).unwrap_err(),
            Status::Quota,
            "no room for the handle"
        );
        let i = socket_info(&mut w, y);
        assert_eq!((i.read, i.queued, i.rights), (0, 5, 1), "nothing was taken");
        // a read that takes no record needs no room
        assert_eq!(send(&mut w, x, b"zz", 0, 0), Ok(2));
        // (the record is the front: this read reaches it too, so it needs room as well)
        assert_eq!(recv(&mut w, y, 7, rf::RIGHTS).unwrap_err(), Status::Quota);
        // a room made: it goes
        w.ok(nr::HANDLE_CLOSE, [fill.pop().unwrap(), 0, 0, 0, 0, 0]);
        let (bytes, h) = recv(&mut w, y, 5, rf::RIGHTS).unwrap();
        assert_eq!(bytes, b"hello");
        assert_ne!(h, 0);
        // the end holds no record now: a full table is no reason to refuse a read that takes none
        w.ok(nr::HANDLE_CLOSE, [h, 0, 0, 0, 0, 0]);
        let more = event(&mut w);
        let _ = more;
        let (bytes, h) = recv(&mut w, y, 2, rf::RIGHTS).unwrap();
        assert_eq!((bytes.as_slice(), h), (&b"zz"[..], 0));
    }
}

#[test]
fn a_read_without_rights_closes_the_handle_with_the_bytes() {
    for defer in [false, true] {
        let mut w = world();
        w.defer_reads = defer;
        let (x, y) = rights_pair(&mut w);
        // a channel whose other end the test keeps: its end sent through the socket and never received is alive while queued, closed when a plain read drops it
        let (c0, c1) = w.pair(nr::CHANNEL_CREATE);
        assert_eq!(send(&mut w, x, b"hi", 0, c1), Ok(2));
        w.poke(BASE, b"x");
        assert_eq!(
            w.ok(nr::CHANNEL_WRITE, [c0, BASE, 1, 0, 0, 0]).0,
            None,
            "the sent end is alive in the queue"
        );
        // a plain read (a socket_read or a socket_readv with no RIGHTS) takes the bytes and drops the record
        let (bytes, third) = recv(&mut w, y, 2, 0).unwrap();
        assert_eq!(bytes, b"hi");
        assert_eq!(third, 0);
        assert_eq!(socket_info(&mut w, y).rights, 0);
        cleanup_keep(&mut w);
        assert_eq!(
            w.err(nr::CHANNEL_WRITE, [c0, BASE, 1, 0, 0, 0]),
            Status::PeerClosed,
            "the peer sees the end closed"
        );
        // the plain call
        let (c0, c1) = w.pair(nr::CHANNEL_CREATE);
        assert_eq!(send(&mut w, x, b"yo", 0, c1), Ok(2));
        w.ok(nr::SOCKET_READ, [y, BASE + 0x2000, 2, 0, 0, 0]);
        cleanup_keep(&mut w);
        assert_eq!(
            w.err(nr::CHANNEL_WRITE, [c0, BASE, 1, 0, 0, 0]),
            Status::PeerClosed
        );
    }
}

#[test]
fn a_peek_with_rights_duplicates_the_handle_and_moves_nothing() {
    let mut w = world();
    let (x, y) = rights_pair(&mut w);
    let e = event(&mut w);
    assert_eq!(send(&mut w, x, b"abcd", 0, e), Ok(4));
    let before = socket_info(&mut w, y);
    let live = w.handles.len();
    let (bytes, dup) = recv(&mut w, y, 64, rf::PEEK | rf::RIGHTS).unwrap();
    assert_eq!(bytes, b"abcd");
    assert!(dup != 0 && dup != rf::PEEK_REFUSED);
    assert_eq!(w.handles.len(), live + 1, "one handle more");
    assert_eq!(socket_info(&mut w, y), before, "nothing moved");
    // a second peek makes another duplicate of the same record (the record is still queued: a peek moves nothing)
    let (bytes, dup2) = recv(&mut w, y, 64, rf::PEEK | rf::RIGHTS).unwrap();
    assert_eq!(bytes, b"abcd");
    assert!(dup2 != 0 && dup2 != rf::PEEK_REFUSED && dup2 != dup);
    assert_eq!(w.handles.len(), live + 2);
    // the read takes the original
    let (_, h) = recv(&mut w, y, 64, rf::RIGHTS).unwrap();
    assert!(h != 0 && h != dup && h != dup2);
    // a peek without RIGHTS makes no handle and answers no handle word; it leaves the record for the read that follows
    let e3 = event(&mut w);
    assert_eq!(send(&mut w, x, b"ef", 0, e3), Ok(2));
    let live = w.handles.len();
    let (bytes, none) = recv(&mut w, y, 64, rf::PEEK).unwrap();
    assert_eq!((bytes.as_slice(), none), (&b"ef"[..], 0));
    assert_eq!(w.handles.len(), live);
    let (_, third) = recv(&mut w, y, 64, rf::RIGHTS).unwrap();
    assert_ne!(third, 0, "the plain peek left the record");
    // a peek that stops before the record's first byte has no handle to give (and is not refused): "xx" with no record, then "gh" with one at its first byte
    assert_eq!(send(&mut w, x, b"xx", 0, 0), Ok(2));
    let e4 = event(&mut w);
    assert_eq!(send(&mut w, x, b"gh", 0, e4), Ok(2));
    let live = w.handles.len();
    let (bytes, none) = recv(&mut w, y, 2, rf::PEEK | rf::RIGHTS).unwrap();
    assert_eq!((bytes.as_slice(), none), (&b"xx"[..], 0));
    assert_eq!(
        w.handles.len(),
        live,
        "no duplicate of a record the bytes do not reach"
    );
    // (a read of the same two bytes takes none either)
    let (bytes, none) = recv(&mut w, y, 2, rf::RIGHTS).unwrap();
    assert_eq!((bytes.as_slice(), none), (&b"xx"[..], 0));
    // and one that reaches it names it
    let (bytes, dup4) = recv(&mut w, y, 64, rf::PEEK | rf::RIGHTS).unwrap();
    assert_eq!(bytes, b"gh");
    assert!(dup4 != 0 && dup4 != rf::PEEK_REFUSED);
    let (_, taken) = recv(&mut w, y, 64, rf::RIGHTS).unwrap();
    assert_ne!(taken, 0);
}

#[test]
fn a_peek_reports_a_handle_it_may_not_duplicate_and_is_bounded() {
    let mut w = world();
    let (x, y) = rights_pair(&mut w);
    let e = event(&mut w);
    let no_dup = w.narrow(e, Rights(Rights::EVENT.0 & !Rights::DUPLICATE.0));
    assert_eq!(send(&mut w, x, b"12", 0, 0), Ok(2));
    assert_eq!(send(&mut w, x, b"345", 0, no_dup), Ok(3));
    assert_eq!(send(&mut w, x, b"67", 0, 0), Ok(2));
    // a peek that stops before the record's first byte reports none
    let (bytes, third) = recv(&mut w, y, 2, rf::PEEK | rf::RIGHTS).unwrap();
    assert_eq!((bytes.as_slice(), third), (&b"12"[..], 0));
    // the peek is bounded as a read is: it ends at the record's span, and says a handle was refused
    let live = w.handles.len();
    let (bytes, third) = recv(&mut w, y, 64, rf::PEEK | rf::RIGHTS).unwrap();
    assert_eq!(bytes, b"12345");
    assert_eq!(third, rf::PEEK_REFUSED);
    assert_eq!(w.handles.len(), live, "no duplicate was made");
    // the read still gets the handle itself
    let (bytes, h) = recv(&mut w, y, 64, rf::RIGHTS).unwrap();
    assert_eq!(bytes, b"12345");
    assert_ne!(h, 0);
}

#[test]
fn a_peek_with_a_full_table_takes_nothing_and_says_quota() {
    let mut w = world_with(8);
    let (x, y) = rights_pair(&mut w);
    let e = event(&mut w);
    assert_eq!(send(&mut w, x, b"ab", 0, e), Ok(2));
    while w.handles.room() > 0 {
        event(&mut w);
    }
    assert_eq!(
        recv(&mut w, y, 8, rf::PEEK | rf::RIGHTS).unwrap_err(),
        Status::Quota
    );
    assert_eq!(socket_info(&mut w, y).rights, 1);
}

#[test]
fn channel_read_peek_dup_duplicates_each_handle_and_leaves_the_message() {
    let mut w = world();
    let (x, y) = w.pair(nr::CHANNEL_CREATE);
    let e = event(&mut w);
    let no_dup = w.narrow(e, Rights(Rights::EVENT.0 & !Rights::DUPLICATE.0));
    w.poke(BASE, b"hello");
    w.poke(BASE + 0x100, &e.to_le_bytes());
    w.poke(BASE + 0x108, &no_dup.to_le_bytes());
    w.ok(nr::CHANNEL_WRITE, [x, BASE, 5, BASE + 0x100, 2, 0]);
    let peek_dup = abi::channel_read_flags::PEEK | abi::channel_read_flags::DUP;
    // DUP without PEEK is INVALID_ARGS
    assert_eq!(
        w.err(
            nr::CHANNEL_READ,
            [
                y,
                BASE + 0x200,
                64,
                BASE + 0x300,
                4,
                abi::channel_read_flags::DUP
            ]
        ),
        Status::InvalidArgs
    );
    // too few handle slots: BUFFER_TOO_SMALL with the sizes, nothing duplicated
    let live = w.handles.len();
    let r = w
        .call(
            nr::CHANNEL_READ,
            [y, BASE + 0x200, 64, BASE + 0x300, 1, peek_dup],
        )
        .unwrap()
        .unwrap_err();
    assert_eq!((r.0, r.1, r.2), (Status::BufferTooSmall, Some(5), Some(2)));
    assert_eq!(w.handles.len(), live);
    // the duplicates: one word for each handle of the message, 0 for the one that has no DUPLICATE
    let (nb, nh) = w.ok(
        nr::CHANNEL_READ,
        [y, BASE + 0x200, 64, BASE + 0x300, 4, peek_dup],
    );
    assert_eq!((nb, nh), (Some(5), Some(2)));
    assert_eq!(w.peek(BASE + 0x200, 5), b"hello");
    let words = w.peek(BASE + 0x300, 16);
    let d0 = u64::from_le_bytes(words[..8].try_into().unwrap());
    let d1 = u64::from_le_bytes(words[8..].try_into().unwrap());
    assert!(d0 != 0 && d0 != e);
    assert_eq!(d1, 0, "skipped: MSG_CTRUNC");
    assert_eq!(w.handles.len(), live + 1);
    // the message is still queued with its own handles
    let (nb, nh) = w.ok(nr::CHANNEL_READ, [y, BASE + 0x400, 64, BASE + 0x500, 4, 0]);
    assert_eq!((nb, nh), (Some(5), Some(2)));
    let words = w.peek(BASE + 0x500, 16);
    let o0 = u64::from_le_bytes(words[..8].try_into().unwrap());
    assert!(o0 != 0 && o0 != d0);
    // a full table: QUOTA, nothing taken
    let mut w2 = world_with(6);
    let (x2, y2) = w2.pair(nr::CHANNEL_CREATE);
    let e2 = w2.ok(nr::EVENT_CREATE, [0; 6]).0.unwrap();
    w2.poke(BASE, b"q");
    w2.poke(BASE + 0x100, &e2.to_le_bytes());
    w2.ok(nr::CHANNEL_WRITE, [x2, BASE, 1, BASE + 0x100, 1, 0]);
    while w2.handles.room() > 0 {
        w2.ok(nr::EVENT_CREATE, [0; 6]);
    }
    assert_eq!(
        w2.err(
            nr::CHANNEL_READ,
            [y2, BASE + 0x200, 64, BASE + 0x300, 4, peek_dup]
        ),
        Status::Quota
    );
}

/// OQ2 review: a read of 6,000 bytes with RIGHTS is left to the caller to copy (OD161: claim, copy, commit); the handle table fills between the claim and the commit (another thread
/// of the process makes handles): the commit says QUOTA, **nothing is taken** (the bytes and the record are queued as they were), and the same read made again with room gets both.
#[test]
fn a_deferred_read_whose_table_filled_meanwhile_is_quota_and_takes_nothing() {
    let mut w = world_with(16);
    let (x, y) = rights_pair(&mut w);
    let e = event(&mut w);
    let data = vec![9u8; 5000];
    assert_eq!(send(&mut w, x, &data, 0, e), Ok(5000));
    let a = args(&mut w, y, rf::RIGHTS, (BASE + 0x2000, 6000), 0);
    let (r, d) = w.call_split(nr::SOCKET_READV, a, None, true);
    r.expect("handled").expect("claimed");
    let d = d.expect("a big read is left for the caller");
    w.copy_out(&d).unwrap();
    let mut filler = Vec::new();
    while w.handles.room() > 0 {
        filler.push(event(&mut w));
    }
    let r = w.commit(d).expect("a commit answers");
    assert_eq!(r.unwrap_err().0, Status::Quota);
    let info = socket_info(&mut w, y);
    assert_eq!((info.queued, info.rights), (5000, 1), "nothing was taken");
    // (room again: the same read takes the bytes and the handle)
    w.ok(nr::HANDLE_CLOSE, [filler[0], 0, 0, 0, 0, 0]);
    let (bytes, h) = recv(&mut w, y, 8000, rf::RIGHTS).unwrap();
    assert_eq!(bytes, data);
    assert_ne!(h, 0);
}

/// OQ4 (OD466 (2)): `channel_read` with PEEK, DUP and FROM looks at **the first message no read holds whose serial is at least `from`** (a bundle's queue belongs to the bundle, and a
/// `MSG_PEEK` of its descriptors must see them all, once each): its bytes, its handle count and its duplicates (of **that** message's objects, the words of a handle without
/// DUPLICATE written as 0 over a buffer that held something else), the queue untouched, and its serial in `a2` beside the count, for the caller's next `from`. A held message is passed
/// over; when the read that held it puts it back, a cursor that has gone past it does not see it again and never sees another message twice. Nothing at or above `from` is
/// SHOULD_WAIT even when the peer is gone; FROM needs PEEK and DUP.
#[test]
fn channel_read_peek_dup_from_walks_the_queue_with_a_rising_cursor() {
    use abi::channel_read_flags as cf;
    let mut w = world();
    let (x, y) = w.pair(nr::CHANNEL_CREATE);
    let evs: Vec<u64> = (0..3).map(|_| event(&mut w)).collect();
    let no_dup = w.narrow(evs[2], Rights(Rights::EVENT.0 & !Rights::DUPLICATE.0));
    // (the writes move the handles away: the objects they name are kept to compare the duplicates with)
    let objs: Vec<_> = evs
        .iter()
        .map(|&e| w.handles.get(abi::Handle(e)).unwrap().obj)
        .collect();
    // (message 0 is big, so that a read of it is left to its caller to copy and holds it)
    for (i, e) in evs.iter().enumerate() {
        let len = if i == 0 { 2000 } else { 3 };
        w.poke(BASE, &vec![b'a' + i as u8; len]);
        w.poke(BASE + 0x1000, &e.to_le_bytes());
        w.poke(BASE + 0x1008, &no_dup.to_le_bytes());
        let n = if i == 2 { 2 } else { 1 };
        w.ok(
            nr::CHANNEL_WRITE,
            [x, BASE, len as u64, BASE + 0x1000, n, 0],
        );
    }
    let from = |n: u64| cf::PEEK | cf::DUP | cf::FROM | (n << cf::SERIAL_SHIFT);
    let same_object =
        |w: &mut World, d: u64, o| w.handles.get(abi::Handle(d)).is_ok_and(|e| e.obj == o);
    let words = |w: &mut World| -> Vec<u64> {
        w.peek(BASE + 0x300, 16)
            .chunks(8)
            .map(|c| u64::from_le_bytes(c.try_into().unwrap()))
            .collect()
    };
    let peek_from = |w: &mut World, n: u64| {
        // (a buffer that holds something else: a word that is "0" was written)
        w.poke(BASE + 0x300, &[0xAAu8; 16]);
        w.call(
            nr::CHANNEL_READ,
            [y, BASE + 0x2000, 4096, BASE + 0x300, 4, from(n)],
        )
        .expect("handled")
    };
    let live = w.handles.len();
    // (the walk: each message once, its own objects, its serial for the next from)
    let mut next = 0;
    for n in 0..3u64 {
        let (nb, a2) = peek_from(&mut w, next).unwrap();
        assert_eq!(nb, Some(if n == 0 { 2000 } else { 3 }));
        let a2 = a2.unwrap();
        assert_eq!(a2 >> cf::SERIAL_SHIFT, n, "the serial of message {n}");
        assert_eq!(a2 & 0xff, if n == 2 { 2 } else { 1 }, "its handle count");
        assert_eq!(
            w.peek(BASE + 0x2000, 3),
            vec![b'a' + n as u8; 3],
            "message {n}"
        );
        let ws = words(&mut w);
        assert!(
            same_object(&mut w, ws[0], objs[n as usize]),
            "message {n}'s own object"
        );
        if n == 2 {
            assert_eq!(ws[1], 0, "the handle without DUPLICATE is written as 0");
        } else {
            assert_eq!(
                ws[1], 0xAAAA_AAAA_AAAA_AAAA,
                "only the message's words are written"
            );
        }
        next = (a2 >> cf::SERIAL_SHIFT) + 1;
    }
    assert_eq!(
        w.handles.len(),
        live + 3,
        "one duplicate for each message that has one"
    );
    // (nothing at or above: the end of the walk, also when the peer is gone)
    assert_eq!(peek_from(&mut w, next).unwrap_err().0, Status::ShouldWait);
    w.ok(nr::HANDLE_CLOSE, [x, 0, 0, 0, 0, 0]);
    assert_eq!(peek_from(&mut w, next).unwrap_err().0, Status::ShouldWait);
    // (the flags' rules)
    for f in [
        cf::PEEK | cf::FROM,
        cf::FROM | cf::DUP,
        // (bit 1 was PARTIAL: retired, refused)
        cf::PEEK | cf::DUP | cf::FROM | 2,
        cf::PEEK | 2,
        cf::PEEK | cf::DUP | (1 << cf::SERIAL_SHIFT),
    ] {
        assert_eq!(
            w.err(nr::CHANNEL_READ, [y, BASE + 0x2000, 64, BASE + 0x300, 4, f]),
            Status::InvalidArgs,
            "flags {f:#x}"
        );
    }
    // (a read that holds message 0: the walk from 0 passes over it, to message 1)
    let (r, held) = w.call_split(
        nr::CHANNEL_READ,
        [y, BASE + 0x3000, 4096, BASE + 0x500, 4, 0],
        None,
        true,
    );
    r.expect("handled").expect("claimed");
    let held = held.expect("a big message is left for the caller to copy");
    let (_, a2) = peek_from(&mut w, 0).unwrap();
    assert_eq!(
        a2.unwrap() >> cf::SERIAL_SHIFT,
        1,
        "the held message is passed over"
    );
    // (the read ends with nothing taken: message 0 is back. A cursor that went past it does not see it again, and does not see message 1 twice)
    w.abort(held);
    let (_, a2) = peek_from(&mut w, 2).unwrap();
    assert_eq!(
        a2.unwrap() >> cf::SERIAL_SHIFT,
        2,
        "from the serial above message 1: message 2, not message 1 again"
    );
    let (_, a2) = peek_from(&mut w, 0).unwrap();
    assert_eq!(
        a2.unwrap() >> cf::SERIAL_SHIFT,
        0,
        "from 0 it is the front again, as a plain peek's"
    );
    // a full table: QUOTA, nothing duplicated
    while w.handles.room() > 0 {
        w.ok(nr::EVENT_CREATE, [0; 6]);
    }
    let live = w.handles.len();
    assert_eq!(peek_from(&mut w, 1).unwrap_err().0, Status::Quota);
    assert_eq!(w.handles.len(), live);
}

/// OQ4 review: a big `socket_writev` is staged (its bytes gathered before the call's locks, T215) and **keeps the handle it carries**: the staged write is the ledger's
/// `socket_write` of the joined bytes with the handle word in `Staged::handles`, and it queues the record with the bytes, as the unstaged one does. The handle leaves the sender's table
/// only when the write succeeds (a refusal leaves it), and a plain staged `socket_write` carries nothing whatever the registers hold.
#[test]
fn a_staged_write_carries_its_handle() {
    let mut w = world();
    let (x, y) = rights_pair(&mut w);
    let e = event(&mut w);
    let bytes = vec![5u8; 3000];
    let staged = |carried: Option<u64>| ksys::Staged {
        data: bytes.clone(),
        handles: carried
            .map(|c| c.to_le_bytes().to_vec())
            .unwrap_or_default(),
    };
    // (the kernel's mapping of a staged `socket_writev`: `socket_write` with the joined length, and the flags in a3)
    let a = [x, 0, 3000, 0, 0, 0];
    let (r, d) = w.call_split(nr::SOCKET_WRITE, a, Some(staged(Some(e))), false);
    assert_eq!(r.expect("handled").unwrap().0, Some(3000));
    assert!(d.is_none());
    assert!(
        !in_table(&mut w, e),
        "the handle left the table with the write"
    );
    assert_eq!(
        socket_info(&mut w, y).rights,
        1,
        "a record is queued with the bytes"
    );
    let (got, third) = recv(&mut w, y, 4000, rf::RIGHTS).unwrap();
    assert_eq!(got, bytes);
    assert!(
        third != 0 && in_table(&mut w, third),
        "and the read has the handle"
    );
    // (a refusal after the handle was taken out leaves it: the peer's ring of records is full, SHOULD_WAIT, so the handle is put back and no byte goes)
    let (x3, y3) = rights_pair(&mut w);
    for i in 0..abi::limits::SOCKET_RIGHTS_MAX as u64 {
        let f = event(&mut w);
        assert_eq!(send(&mut w, x3, b"z", 0, f), Ok(1), "record {i}");
    }
    let e2 = event(&mut w);
    let written = socket_info(&mut w, y3).written;
    let (r, _) = w.call_split(
        nr::SOCKET_WRITE,
        [x3, 0, 3000, 0, 0, 0],
        Some(staged(Some(e2))),
        false,
    );
    assert_eq!(r.expect("handled").unwrap_err().0, Status::ShouldWait);
    assert!(
        in_table(&mut w, e2),
        "a refused write leaves the handle with the sender"
    );
    assert_eq!(socket_info(&mut w, y3).written, written, "no byte went");
    // (a plain staged write carries nothing, whatever a4 holds)
    let (x2, y2) = rights_pair(&mut w);
    let e3 = event(&mut w);
    let (r, _) = w.call_split(
        nr::SOCKET_WRITE,
        [x2, 0, 3000, 0, e3, 0],
        Some(staged(None)),
        false,
    );
    assert_eq!(r.expect("handled").unwrap().0, Some(3000));
    assert!(in_table(&mut w, e3));
    assert_eq!(socket_info(&mut w, y2).rights, 0);
}
